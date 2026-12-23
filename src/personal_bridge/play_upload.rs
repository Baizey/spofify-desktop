//! A single ordered drain per online grant. Reconnect starts with the entire
//! outstanding set; changing mode, grant, or account retires the old drain.
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
    time::Instant,
};

use super::{PUBLICATION_GATE, PersonalAccess, PersonalHub, State};
use crate::{
    api::{Api, Session},
    api_transport::Cooldown,
    desk::Access,
    personal_cache::{
        Cache, Scope,
        receipts::{Pending, Receipt},
    },
};

#[derive(Default)]
pub(super) struct Outbox {
    pending: BTreeMap<(u64, String), Receipt>,
    upload: Option<Upload>,
}

struct Upload {
    wake: Arc<Notify>,
    session: Session,
    mode: u64,
    task: JoinHandle<()>,
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Outbox {
    pub(super) fn load(scope: &Scope, cache: &mut Cache) -> Self {
        let mut outbox = Self::default();
        for play in scope.pending() {
            outbox.add(play, cache);
        }
        outbox
    }

    fn add(&mut self, play: Pending, cache: &mut Cache) {
        let (receipt, entry) = play.split();
        cache.record_pending(entry);
        self.pending
            .insert((receipt.occurred_at_ms, receipt.event_id.clone()), receipt);
        if let Some(upload) = &self.upload {
            upload.wake.notify_one();
        }
    }

    pub(super) fn disconnect(&mut self) {
        self.upload = None;
    }

    pub(super) fn bind(&mut self, access: &Access, hub: &PersonalAccess) {
        let mode = *access.session.network_changes().borrow();
        if access.offline || mode & 1 != 0 || access.session.is_expired() {
            self.disconnect();
            return;
        }
        if let Some(upload) = &self.upload
            && upload.session.same_grant(&access.session)
            && upload.mode == mode
            && !upload.task.is_finished()
        {
            upload.wake.notify_one();
            return;
        }
        self.disconnect();
        let wake = Arc::new(Notify::new());
        if !self.pending.is_empty() {
            wake.notify_one();
        }
        let worker = Worker {
            state: Arc::downgrade(&hub.state),
            changed: hub.changed.clone(),
            wake: wake.clone(),
            epoch: access.epoch,
            api: access.api.clone(),
            session: access.session.clone(),
            mode,
        };
        self.upload = Some(Upload {
            wake,
            session: access.session.clone(),
            mode,
            task: tokio::spawn(worker.run()),
        });
    }
}

impl PersonalHub {
    /// Called by the engine actor, never the PCM callback. Stage and sync the
    /// evidence without holding a reducer/UI lock and before offering it to HTTP.
    pub(crate) fn record_play(&self, epoch: u64, mut play: Pending) {
        let scope = {
            let state = self.0.state.lock().expect("personal state");
            let Some(binding) = state.cache_binding.as_ref() else {
                return;
            };
            if state.status.epoch != epoch || !binding.local(epoch) {
                return;
            }
            // Prefer complete catalog metadata where a saved projection has it.
            if let Some(row) = state
                .cache
                .details
                .values()
                .flat_map(|d| d.playlist.rows.iter())
                .find(|row| row.track.id == play.track.id)
            {
                play.track = row.track.clone();
            }
            binding.scope.clone()
        };
        let live = |state: &State| {
            state.status.epoch == epoch
                && state
                    .cache_binding
                    .as_ref()
                    .is_some_and(|binding| binding.scope == scope && binding.local(epoch))
        };
        if let Err(error) = scope.enqueue(&play, || {
            live(&self.0.state.lock().expect("personal state"))
        }) {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                eprintln!("Unable to persist a play: {error}");
            }
            return;
        }
        let _publication = PUBLICATION_GATE.lock().unwrap();
        let mut state = self.0.state.lock().expect("personal state");
        if !live(&state) {
            return;
        }
        let State {
            cache,
            cache_binding,
            ..
        } = &mut *state;
        cache_binding.as_mut().unwrap().plays.add(play, cache);
        state.history_revision = state.history_revision.wrapping_add(1);
        self.0.signal();
    }
}

#[derive(Clone)]
struct Worker {
    // Do not keep the account binding (and hence our own task) alive.
    state: Weak<Mutex<State>>,
    changed: watch::Sender<u64>,
    wake: Arc<Notify>,
    epoch: u64,
    api: Arc<Api>,
    session: Session,
    mode: u64,
}

impl Worker {
    fn current(&self, state: &State, receipt: &Receipt) -> bool {
        state.status.epoch == self.epoch
            && !self.session.is_expired()
            && *self.session.network_changes().borrow() == self.mode
            && state.cache_binding.as_ref().is_some_and(|binding| {
                binding.local(self.epoch)
                    && binding.session.same_grant(&self.session)
                    && binding
                        .plays
                        .upload
                        .as_ref()
                        .is_some_and(|upload| Arc::ptr_eq(&upload.wake, &self.wake))
                    && binding
                        .plays
                        .pending
                        .get(&(receipt.occurred_at_ms, receipt.event_id.clone()))
                        == Some(receipt)
            })
    }

    fn next(&self, declined: &HashSet<String>) -> Option<Receipt> {
        let state = self.state.upgrade()?;
        let state = state.lock().expect("personal state");
        state
            .cache_binding
            .as_ref()?
            .plays
            .pending
            .values()
            .find(|receipt| !declined.contains(&receipt.event_id))
            .cloned()
    }

    async fn run(mut self) {
        let cooldown = Cooldown::default();
        let mut declined = HashSet::new();
        self.session.observe_backpressure(cooldown.clone());
        'wake: loop {
            // Bounded retry exhaustion parks until a new local play or a
            // reconnect. No timer or navigation can restart a failed burst.
            self.wake.notified().await;
            while let Some(receipt) = self.next(&declined) {
                let mut retries = [1, 2, 4].into_iter();
                loop {
                    let wait = cooldown.remaining(Instant::now());
                    if wait > Duration::from_secs(60) {
                        continue 'wake;
                    }
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    if !self
                        .state
                        .upgrade()
                        .is_some_and(|state| self.current(&state.lock().unwrap(), &receipt))
                    {
                        return;
                    }
                    match self.api.post_play_receipt(&self.session, &receipt).await {
                        Ok(()) => {
                            let worker = self.clone();
                            if !tokio::task::spawn_blocking(move || worker.acknowledge(receipt))
                                .await
                                .unwrap_or(false)
                            {
                                return;
                            }
                            break;
                        }
                        // A bad event must neither be rewritten nor block other plays.
                        Err(error) if matches!(error.status, 400 | 409 | 413 | 422) => {
                            eprintln!("The server declined a pending play ({})", error.status);
                            declined.insert(receipt.event_id);
                            break;
                        }
                        Err(error) if error.can_retry_restore() || error.status == 429 => {
                            let Some(seconds) = retries.next() else {
                                continue 'wake;
                            };
                            cooldown.extend(Instant::now(), Duration::from_secs(seconds));
                        }
                        // Authentication, incompatible ACKs and permanent endpoint
                        // errors stop this drain; the files remain for a fresh grant.
                        Err(_) => return,
                    }
                }
            }
        }
    }

    fn acknowledge(&self, receipt: Receipt) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let root = Scope::play_directory();
        let removed = {
            let _publication = PUBLICATION_GATE.lock().unwrap();
            let mut state = state.lock().expect("personal state");
            if !self.current(&state, &receipt) {
                return false;
            }
            let binding = state.cache_binding.as_mut().unwrap();
            let removed = root
                .as_ref()
                .is_ok_and(|root| binding.scope.unlink_play(root, &receipt).is_ok());
            binding
                .plays
                .pending
                .remove(&(receipt.occurred_at_ms, receipt.event_id.clone()));
            state.cache.acknowledge(&receipt);
            // A duplicate or old event may produce no visible socket delta.
            state.history_revision = state.history_revision.wrapping_add(1);
            self.changed.send_modify(|n| *n = n.wrapping_add(1));
            removed
        };
        if !removed || rustix::fs::fsync(root.unwrap()).is_err() {
            // A surviving file is safe to retry: the server ledger is idempotent.
            eprintln!("Unable to retire an acknowledged play from disk");
        }
        true
    }
}
