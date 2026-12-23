//! A single ordered drain per online grant. Reconnect starts with the entire
//! outstanding set; changing mode, grant, or account retires the old drain.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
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
    unconfirmed: HashMap<String, &'static str>,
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
        let confirmed = play.confirmed;
        let (receipt, entry) = play.split();
        if !confirmed {
            self.unconfirmed
                .insert(receipt.event_id.clone(), receipt.key().0);
            cache.record_pending(entry);
        }
        self.pending
            .insert((receipt.occurred_at_ms, receipt.event_id.clone()), receipt);
        if let Some(upload) = &self.upload {
            upload.wake.notify_one();
        }
    }

    pub(super) fn offline(&self) -> bool {
        self.upload.is_none()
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

impl State {
    /// Persist exact server matches independently of both the rolling Recent
    /// cache and HTTP ACKs, including pending repeats outside the display cap.
    pub(super) fn confirm_plays(&mut self) {
        let Some(binding) = &mut self.cache_binding else {
            return;
        };
        let unseen = &mut binding.plays.unconfirmed;
        if unseen.is_empty() {
            return;
        }
        let events: HashSet<_> = self
            .cache
            .snapshot
            .iter()
            .flat_map(|s| &s.recent)
            .chain(
                self.cache
                    .history_recent
                    .items
                    .iter()
                    .flat_map(|items| items.iter()),
            )
            .filter_map(|entry| {
                let (origin, id) = crate::history_recent::event_key(entry);
                (unseen.get(id) == Some(&origin)).then_some(id)
            })
            .collect();
        if events.is_empty() {
            return;
        }
        if let Err(error) = binding.scope.confirm_plays(events.iter().copied()) {
            eprintln!("Unable to persist play confirmations: {error}");
            return;
        }
        for id in events {
            unseen.remove(id);
        }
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
        // Hold the original qualification even across EOF or a track change.
        let hub = PersonalHub(self.access());
        persist_with_retry(move || hub.persist_play(epoch, &scope, &play));
    }

    fn persist_play(&self, epoch: u64, scope: &Scope, play: &Pending) -> io::Result<()> {
        let live = |state: &State| {
            state.status.epoch == epoch
                && state
                    .cache_binding
                    .as_ref()
                    .is_some_and(|binding| &binding.scope == scope && binding.local(epoch))
        };
        if !live(&self.0.state.lock().expect("personal state")) {
            return Ok(());
        }
        scope.enqueue(play, || live(&self.0.state.lock().expect("personal state")))?;
        let _publication = PUBLICATION_GATE.lock().unwrap();
        let mut state = self.0.state.lock().expect("personal state");
        if !live(&state) {
            return Ok(());
        }
        let State {
            cache,
            cache_binding,
            ..
        } = &mut *state;
        cache_binding
            .as_mut()
            .unwrap()
            .plays
            .add(play.clone(), cache);
        state.confirm_plays();
        state.history_revision = state.history_revision.wrapping_add(1);
        self.0.signal();
        Ok(())
    }
}

fn persist_with_retry(write: impl Fn() -> io::Result<()> + Send + Sync + 'static) {
    let Err(error) = write() else { return };
    if !retry_write(error) {
        return;
    }
    let write = Arc::new(write);
    tokio::spawn(async move {
        for delay in [250, 1_000, 4_000] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let write = write.clone();
            let Ok(Err(error)) = tokio::task::spawn_blocking(move || write()).await else {
                return;
            };
            if !retry_write(error) {
                return;
            }
        }
    });
}

fn retry_write(error: io::Error) -> bool {
    use io::ErrorKind::*;
    if error.kind() == AlreadyExists {
        return false;
    }
    eprintln!("Unable to persist a play: {error}");
    !matches!(
        error.kind(),
        PermissionDenied
            | InvalidInput
            | InvalidData
            | Unsupported
            | ReadOnlyFilesystem
            | NotADirectory
            | IsADirectory
    )
}

#[cfg(test)]
#[tokio::test]
async fn interrupted_write_retries_the_original_evidence_without_another_sample() {
    use crate::personal_cache::receipts::{Origin, Qualification};
    use std::sync::atomic::{AtomicBool, Ordering};
    let wire = crate::api::tests::Wire::new(vec![]);
    let api = Arc::new(wire.api());
    let hub = PersonalHub::default();
    let session = api.test_session();
    session.set_offline(true);
    let access = Access {
        api,
        session,
        epoch: 1,
        offline: true,
        personal: hub.access(),
    };
    hub.bind_cache(Some(&access), &Arc::new(1.into()));
    let scope = Scope::new(&access).unwrap();
    let track = serde_json::from_value::<crate::api::library::WireHistory>(serde_json::json!({
        "id":"source", "playedAt":"2026-06-10T10:00:00Z",
        "track":{"kind":"track","id":"song","name":"Song","hasAudio":true,
        "coverage":{"tracks":1,"inLibrary":1,"albums":0}},
    }))
    .unwrap()
    .project()
    .unwrap()
    .track;
    let play = Pending::new(
        "event".into(),
        Origin::Offline,
        Qualification {
            occurred_at_ms: 1_776_000_000_000,
            progressed_ms: 31_250,
        },
        track,
    );
    let receipt = play.receipt.clone();
    let destination = scope.clone();
    let first = AtomicBool::new(true);
    persist_with_retry(move || {
        if first.swap(false, Ordering::SeqCst) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        hub.persist_play(1, &destination, &play)
    });
    assert!(scope.pending().is_empty());
    tokio::time::timeout(Duration::from_secs(3), async {
        while access
            .personal
            .cached_page(1, &crate::pages::Route::History)
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let pending = scope.pending();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].receipt == receipt);
    assert_eq!(wire.request_count(), 0);
    scope
        .unlink_play(&Scope::play_directory().unwrap(), &receipt)
        .unwrap();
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
    fn active<'a>(&self, state: &'a State) -> Option<&'a Outbox> {
        let binding = state.cache_binding.as_ref()?;
        let upload = binding.plays.upload.as_ref()?;
        (state.status.epoch == self.epoch
            && binding.local(self.epoch)
            && binding.session.same_grant(&self.session)
            && !self.session.is_expired()
            && *self.session.network_changes().borrow() == self.mode
            && Arc::ptr_eq(&upload.wake, &self.wake))
        .then_some(&binding.plays)
    }

    fn current(&self, state: &State, receipt: &Receipt) -> bool {
        self.active(state).and_then(|plays| {
            plays
                .pending
                .get(&(receipt.occurred_at_ms, receipt.event_id.clone()))
        }) == Some(receipt)
    }

    fn next(&self, declined: &HashSet<String>) -> Option<Receipt> {
        let state = self.state.upgrade()?;
        let state = state.lock().expect("personal state");
        self.active(&state)?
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
            binding.plays.unconfirmed.remove(&receipt.event_id);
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
