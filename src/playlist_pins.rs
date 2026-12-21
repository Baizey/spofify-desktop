//! Durable offline pins and their account-scoped background worker. The store
//! owns intent tokens and committed membership; this actor only schedules work
//! and projects lightweight status for the desk.

use std::{
    collections::BTreeMap,
    future::pending,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use futures_util::future::BoxFuture;
use tokio::{
    sync::{Mutex, mpsc, oneshot, watch},
    time::{Instant, sleep_until},
};

use crate::{
    api::ApiError,
    collections::{self, Kind, PinFailure},
    desk::Access,
    personal_bridge::Link,
    playlist_pin_store::{CHANGED, Change, Record, Store, Target, fingerprint},
};

const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);
const MAX_PIN_ATTEMPTS: u8 = 3;
const FIRST_RECONCILE: Duration = Duration::from_secs(60);
const MAX_RECONCILE: Duration = Duration::from_secs(15 * 60);
const STALE: ApiError = error("The account or connection changed.");
const OFFLINE: ApiError = error("Saving offline requires a connection.");
const DETAIL_CHANGED: ApiError = error("This playlist is still updating.");
const UNAVAILABLE: ApiError = error("Saved collections are unavailable.");

const fn error(message: &'static str) -> ApiError {
    ApiError {
        message,
        expired: false,
        status: 0,
    }
}

type AccessRx = watch::Receiver<Option<Access>>;

#[derive(Clone, Default)]
pub(crate) struct View {
    pub(crate) epoch: Option<u64>,
    pub(crate) revision: u64,
    pub(crate) records: BTreeMap<String, Status>,
}

#[derive(Clone)]
pub(crate) struct Status {
    pub(crate) target: Target,
    pub(crate) key: String,
    pub(crate) wanted: bool,
    pub(crate) undo_token: Option<String>,
    pub(crate) has_committed: bool,
    pub(crate) phase: Phase,
    token: String,
    committed: Option<Fingerprint>,
    hint: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Pending,
    Downloading { verified: usize, total: usize },
    Saved,
    Retry,
}

impl Status {
    pub(crate) fn label(&self) -> String {
        match (self.phase, self.has_committed) {
            (_, _) if self.undo_token.is_some() => "Removal pending".into(),
            (_, _) if !self.wanted => "Not saved on this device".into(),
            (Phase::Saved, _) => "Saved on this device".into(),
            (Phase::Pending, true) => "Saved · Refresh pending".into(),
            (Phase::Retry, true) => format!("Saved · {}", self.detail_feedback()),
            (Phase::Downloading { total: 0, .. }, true) => "Saved · Refreshing".into(),
            (Phase::Downloading { verified, total }, true) => {
                format!("Saved · Refreshing {verified} of {total}")
            }
            (Phase::Pending, false) => "Waiting to download".into(),
            (Phase::Retry, false) => self.detail_feedback(),
            (Phase::Downloading { total: 0, .. }, false) => "Downloading".into(),
            (Phase::Downloading { verified, total }, false) => {
                format!("Downloading · {verified} of {total}")
            }
        }
    }

    /// Detail represents committed audio on the control itself. Keep only
    /// actionable state information beside it.
    pub(crate) fn detail_feedback(&self) -> String {
        match (self.phase, self.has_committed) {
            (_, _) if !self.wanted => String::new(),
            (Phase::Saved, _) => String::new(),
            (Phase::Pending, true) => "Refresh pending".into(),
            (Phase::Pending, false) => "Waiting to download".into(),
            (Phase::Retry, committed) => {
                let state = if committed {
                    "Refresh interrupted"
                } else {
                    "Download interrupted"
                };
                match self.hint {
                    Some(reason) => format!("{state} · {reason}"),
                    None => state.into(),
                }
            }
            (Phase::Downloading { verified, total }, committed) => {
                let verb = if committed {
                    "Refreshing"
                } else {
                    "Downloading"
                };
                if total == 0 {
                    verb.into()
                } else {
                    format!("{verb} {verified} of {total}")
                }
            }
        }
    }

    fn same_row(&self, other: &Self) -> bool {
        self.target == other.target
            && self.key == other.key
            && self.wanted == other.wanted
            && self.undo_token == other.undo_token
            && self.committed == other.committed
    }

    #[cfg(test)]
    pub(crate) fn fixture(phase: Phase, has_committed: bool, hint: Option<&'static str>) -> Self {
        Self {
            target: Target {
                id: "mix".into(),
                title: "Mix".into(),
                kind: Kind::Manual,
            },
            key: "mix".into(),
            wanted: true,
            undo_token: None,
            token: "fixture".into(),
            has_committed,
            phase,
            committed: None,
            hint,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Controller {
    access: AccessRx,
    epoch: Arc<AtomicU64>,
    requests: mpsc::Sender<Command>,
    view: watch::Receiver<View>,
}

impl Controller {
    pub(crate) fn set(
        &self,
        access: &Access,
        target: Target,
        wanted: bool,
    ) -> impl Future<Output = Result<(), ApiError>> + Send + 'static {
        let change = if wanted {
            Change::Save
        } else {
            // Capture the observed pin before handing the future to a task. A
            // delayed removal must not cancel an intervening undo or re-admission.
            let token = collections::pin_key(access, target.kind, &target.id)
                .ok()
                .and_then(|key| {
                    self.view
                        .borrow()
                        .records
                        .get(&key)
                        .map(|s| s.token.clone())
                });
            Change::Remove(token)
        };
        self.change(access, target, change)
    }

    pub(crate) fn undo(
        &self,
        access: &Access,
        target: Target,
        token: String,
    ) -> impl Future<Output = Result<(), ApiError>> + Send + 'static {
        self.change(access, target, Change::Undo(token))
    }

    fn change(
        &self,
        access: &Access,
        target: Target,
        change: Change,
    ) -> impl Future<Output = Result<(), ApiError>> + Send + 'static {
        let scope = Scope::capture(access, &self.epoch);
        let controller = self.clone();
        async move {
            let scope = scope?;
            scope.check_set(&controller.access, matches!(change, Change::Save))?;
            let (reply, result) = oneshot::channel();
            controller
                .requests
                .send(Command {
                    scope,
                    target,
                    change,
                    reply,
                })
                .await
                .map_err(|_| UNAVAILABLE)?;
            result.await.map_err(|_| UNAVAILABLE)?
        }
    }
}

pub(crate) fn start(
    access: AccessRx,
    epoch: Arc<AtomicU64>,
) -> (Controller, watch::Receiver<View>) {
    start_with(
        access,
        epoch,
        Arc::new(Store::open_default),
        Arc::new(transfer),
    )
}

type Open = Arc<dyn Fn(&Access) -> Result<Store, ApiError> + Send + Sync>;
type Live = Arc<dyn Fn() -> Result<(), ApiError> + Send + Sync>;
type Progress = (usize, usize);
type Transfer = Arc<
    dyn Fn(
            Access,
            Target,
            watch::Sender<Progress>,
            Live,
        ) -> BoxFuture<'static, Result<collections::PinSave, ApiError>>
        + Send
        + Sync,
>;

fn transfer(
    access: Access,
    target: Target,
    report: watch::Sender<Progress>,
    live: Live,
) -> BoxFuture<'static, Result<collections::PinSave, ApiError>> {
    Box::pin(async move {
        collections::complete_pin(
            &access,
            &target,
            |verified, total| {
                report.send_replace((verified, total));
            },
            || live(),
        )
        .await
    })
}

fn start_with(
    access: AccessRx,
    epoch: Arc<AtomicU64>,
    open: Open,
    transfer: Transfer,
) -> (Controller, watch::Receiver<View>) {
    let (requests, incoming) = mpsc::channel(8);
    let (view, updates) = watch::channel(View::default());
    tokio::spawn(run(
        access.clone(),
        epoch.clone(),
        incoming,
        view,
        Disk::new(open),
        transfer,
    ));
    (
        Controller {
            access,
            epoch,
            requests,
            view: updates.clone(),
        },
        updates,
    )
}

/// Non-authorizing identity for retaining in-memory retry state. Never use
/// this in place of `Scope` for a transfer, store read, or publication.
#[derive(PartialEq, Eq)]
struct SchedulerOwner {
    epoch: u64,
    origin: String,
    account: String,
}

impl SchedulerOwner {
    fn capture(access: &Access, epoch: &AtomicU64) -> Option<Self> {
        if access.epoch != epoch.load(Ordering::SeqCst) || access.session.is_revoked() {
            return None;
        }
        let (origin, account) = access.api.bound_account(&access.session).ok()?;
        Some(Self {
            epoch: access.epoch,
            origin: origin.into(),
            account: account.into(),
        })
    }
}

#[derive(Clone)]
struct Scope {
    access: Access,
    epoch: Arc<AtomicU64>,
    network: watch::Receiver<u64>,
    generation: u64,
}

impl Scope {
    fn capture(access: &Access, epoch: &Arc<AtomicU64>) -> Result<Self, ApiError> {
        if epoch.load(Ordering::SeqCst) != access.epoch {
            return Err(STALE);
        }
        access.api.authenticated_account(&access.session)?;
        let network = access.session.network_changes();
        let generation = *network.borrow();
        Ok(Self {
            access: access.clone(),
            epoch: epoch.clone(),
            network,
            generation,
        })
    }

    fn same_account(&self, other: &Self) -> bool {
        self.access.epoch == other.access.epoch
            && Arc::ptr_eq(&self.access.api, &other.access.api)
            && self.network.same_channel(&other.network)
    }

    fn same(&self, other: &Self) -> bool {
        self.same_account(other)
            && self.generation == other.generation
            && self.access.offline == other.access.offline
    }

    fn offline(&self) -> bool {
        self.access.offline || self.generation & 1 != 0
    }

    fn current_account(&self, rx: &AccessRx) -> Result<Self, ApiError> {
        // Logout advances the shared epoch before the engine republishes Access.
        if self.epoch.load(Ordering::SeqCst) != self.access.epoch || rx.has_changed().is_err() {
            return Err(STALE);
        }
        let current = rx.borrow();
        let other = Self::capture(current.as_ref().ok_or(STALE)?, &self.epoch)?;
        if !self.same_account(&other) || self.epoch.load(Ordering::SeqCst) != self.access.epoch {
            return Err(STALE);
        }
        Ok(other)
    }

    fn check(&self, rx: &AccessRx) -> Result<(), ApiError> {
        self.same(&self.current_account(rx)?)
            .then_some(())
            .ok_or(STALE)
    }

    fn check_set(&self, rx: &AccessRx, wanted: bool) -> Result<(), ApiError> {
        if wanted {
            self.check(rx)?;
            if self.offline() {
                return Err(OFFLINE);
            }
        } else {
            // Removal, undo and expiry are local, valid through a mode transition.
            self.current_account(rx)?;
        }
        Ok(())
    }
}

struct Command {
    scope: Scope,
    target: Target,
    change: Change,
    reply: oneshot::Sender<Result<(), ApiError>>,
}

#[derive(Clone)]
struct Disk {
    gate: Arc<Mutex<()>>,
    open: Open,
}

impl Disk {
    fn new(open: Open) -> Self {
        Self {
            gate: Arc::default(),
            open,
        }
    }

    async fn run<T: Send + 'static>(
        self,
        f: impl FnOnce(&dyn Fn(&Access) -> Result<Store, ApiError>) -> Result<T, ApiError>
        + Send
        + 'static,
    ) -> Result<T, ApiError> {
        let gate = self.gate.lock_owned().await;
        tokio::task::spawn_blocking(move || {
            // A detached blocking syscall may finish after cancellation. Hold
            // the gate in this closure, not the dropped async waiter.
            let _gate = gate;
            f(&*self.open)
        })
        .await
        .map_err(|_| UNAVAILABLE)?
    }
}

#[derive(Default)]
struct Backoff {
    failures: u8,
    due: Option<Instant>,
}

impl Backoff {
    fn fail(&mut self, now: Instant) {
        let delay = (2 << self.failures.min(8)).min(300);
        self.failures = self.failures.saturating_add(1);
        self.due = Some(now + Duration::from_secs(delay));
    }

    fn ready(&self, now: Instant) -> bool {
        self.due.is_none_or(|due| due <= now)
    }
}

type Fingerprint = [u8; 32];

// Discard full memberships on the blocking worker before updating the actor.
struct Stored {
    intent: Record,
    committed: Option<Fingerprint>,
    revision: Option<u64>,
}

impl From<Record> for Stored {
    fn from(mut intent: Record) -> Self {
        let snapshot = intent.committed.take();
        let revision = snapshot
            .as_ref()
            .and_then(|m| m.provenance.as_ref())
            .map(|p| p.revision);
        Self {
            intent,
            committed: snapshot.as_ref().map(fingerprint),
            revision,
        }
    }
}

#[derive(Clone, Copy)]
struct Source {
    revision: u64,
    ready: bool,
    available: Option<u64>,
}

#[derive(PartialEq, Eq)]
enum Schedule {
    Active,
    Cooldown { since: Instant, delay: Duration },
    AwaitSource,
    Stopped,
}

struct Entry {
    status: Status,
    intent: Arc<Record>,
    backoff: Backoff,
    schedule: Schedule,
    bursts: u8,
    source: Option<Source>,
    // Only a pin first discovered by scanning may be removed by a request
    // submitted before the controller had a token for it.
    discovered: bool,
    turn: u64,
}

impl Entry {
    fn scheduled(&self) -> bool {
        self.status.wanted
            && matches!(self.schedule, Schedule::Active | Schedule::Cooldown { .. })
            && self.status.phase != Phase::Saved
    }

    fn deadline(&self, now: Instant) -> Option<Instant> {
        if let Schedule::Cooldown { since, delay } = self.schedule {
            // Avoid overflowing Instant on an untrusted, arbitrarily long header.
            // Recheck the clock, not the server, for exceptional delays.
            let remaining = delay.saturating_sub(now.saturating_duration_since(since));
            Some(now + remaining.min(Duration::from_secs(86_400)))
        } else {
            self.backoff.due
        }
    }

    fn failed(&mut self, now: Instant, error: ApiError, retry_after: Option<Duration>) {
        self.status.phase = Phase::Retry;
        self.status.hint = match collections::pin_failure(error) {
            PinFailure::Transient
                if retry_after.is_none() && self.backoff.failures < MAX_PIN_ATTEMPTS - 1 =>
            {
                self.backoff.fail(now);
                Some("Will resume automatically")
            }
            PinFailure::Transient | PinFailure::Backpressure => {
                // A burst is finite, but its exhaustion doesn't discard the subscription.
                let delay = (FIRST_RECONCILE * (1 << self.bursts.min(4))).min(MAX_RECONCILE);
                self.bursts = self.bursts.saturating_add(1);
                self.backoff = Backoff::default();
                if error.status == 429 || retry_after.is_some() {
                    // The individual GET has already spent its busy budget.
                    self.schedule = Schedule::Cooldown {
                        since: now,
                        delay: delay.max(retry_after.unwrap_or_default()),
                    };
                    Some("Server busy · Will resume automatically")
                } else {
                    self.backoff.due = Some(now + delay);
                    Some("Will resume automatically")
                }
            }
            PinFailure::Source(reason) => {
                self.schedule = Schedule::AwaitSource;
                Some(reason)
            }
            PinFailure::Stopped(reason) => {
                self.schedule = Schedule::Stopped;
                reason
            }
        };
    }

    fn resume_reconciliation(&mut self) {
        // A real offline → online transition may wake an idle subscription,
        // never reset an in-progress burst or a request-level cooldown.
        if self.scheduled() && self.bursts > 0 && self.backoff.failures == 0 {
            self.backoff.due = None;
        }
    }

    fn observe(&mut self, source: Source) {
        if !self.status.wanted || self.schedule == Schedule::Stopped {
            return;
        }
        // Leave the attempt's basis intact. Recheck after it settles so an
        // edit arriving during a transfer cannot be swallowed by publication.
        if let Some(old) = self.source {
            if matches!(self.status.phase, Phase::Downloading { .. })
                || source.revision < old.revision
            {
                return;
            }
            let changed = source.revision > old.revision
                || !old.ready
                || old.available.is_some() && source.available != old.available;
            if source.ready && changed {
                if self.schedule == Schedule::AwaitSource || self.status.phase == Phase::Saved {
                    self.schedule = Schedule::Active;
                    self.status.phase = Phase::Pending;
                    self.status.hint = None;
                    self.backoff = Backoff::default();
                    self.bursts = 0;
                } else {
                    self.resume_reconciliation();
                }
            }
        }
        self.source = Some(source);
    }
}

#[derive(Default)]
struct Rows {
    entries: BTreeMap<String, Entry>,
    turns: u64,
}

impl Rows {
    fn requeue(&mut self, key: &str) {
        self.turns += 1;
        self.entries.get_mut(key).unwrap().turn = self.turns;
    }

    fn ready(&self, now: Instant) -> Option<String> {
        self.entries
            .iter()
            .filter(|(_, e)| e.scheduled() && e.deadline(now).is_none_or(|due| due <= now))
            .min_by_key(|(_, e)| e.turn)
            .map(|(key, _)| key.clone())
    }

    fn due(&self) -> Option<Instant> {
        self.entries
            .values()
            .filter(|e| e.scheduled())
            .filter_map(|e| e.deadline(Instant::now()))
            .min()
    }

    /// Wall time survives restarts; Tokio's monotonic clock only schedules the
    /// next check. Reconcile with live storage before retiring a Saved detail:
    /// another process may already have undone this removal.
    fn expiry(&self, now: Instant) -> Option<(Instant, Arc<Record>)> {
        let elapsed = UNIX_EPOCH.elapsed().ok()?;
        self.entries
            .values()
            .filter(|entry| entry.schedule != Schedule::Stopped)
            .filter_map(|entry| {
                let until = entry.intent.undo_until?;
                let due = now + Duration::from_millis(until).saturating_sub(elapsed);
                Some((entry.backoff.due.unwrap_or(now).max(due), entry))
            })
            .min_by_key(|(due, _)| *due)
            .map(|(due, entry)| (due, entry.intent.clone()))
    }

    fn interrupt(&mut self) {
        for entry in self.entries.values_mut() {
            if matches!(entry.status.phase, Phase::Downloading { .. }) {
                entry.status.phase = Phase::Pending;
            }
        }
    }

    fn refresh_saved(&mut self) {
        for entry in self.entries.values_mut() {
            if entry.status.wanted && entry.status.phase == Phase::Saved {
                entry.status.phase = Phase::Pending;
            }
        }
    }

    fn replace(&mut self, records: Vec<Stored>) {
        let mut old = std::mem::take(&mut self.entries);
        for record in records {
            let key = &record.intent.key;
            if let Some(previous) = old.remove(key) {
                self.entries.insert(key.clone(), previous);
            }
            self.update(record, true);
        }
    }

    fn put(&mut self, record: Stored) {
        self.update(record, false);
    }

    fn update(
        &mut self,
        Stored {
            intent,
            committed,
            revision,
        }: Stored,
        discovered: bool,
    ) {
        let has_committed = committed.is_some();
        let key = intent.key.clone();
        let status = Status {
            target: intent.target.clone(),
            key: key.clone(),
            wanted: intent.wanted,
            undo_token: intent.undoable().then(|| intent.token.clone()),
            token: intent.token.clone(),
            has_committed,
            phase: if has_committed {
                Phase::Saved
            } else {
                Phase::Pending
            },
            committed,
            hint: None,
        };
        if let Some(old) = self.entries.get_mut(&key)
            && *old.intent == intent
            && old.status.committed == committed
        {
            // Idempotent Set and local reloads do not restart the same job.
            old.status = Status {
                phase: old.status.phase,
                hint: old.status.hint,
                ..status
            };
            return;
        }
        self.entries.insert(
            key.clone(),
            Entry {
                status,
                intent: Arc::new(intent),
                backoff: Backoff::default(),
                schedule: Schedule::Active,
                bursts: 0,
                source: revision.map(|revision| Source {
                    revision,
                    ready: true,
                    available: None,
                }),
                discovered,
                turn: 0,
            },
        );
        self.requeue(&key);
    }

    fn project(&self, epoch: Option<u64>, tx: &watch::Sender<View>) {
        tx.send_if_modified(|view| {
            let mut durable = view.epoch != epoch || view.records.len() != self.entries.len();
            let mut phase = false;
            view.epoch = epoch;
            view.records.retain(|key, _| self.entries.contains_key(key));
            for (key, entry) in &self.entries {
                let same_row = view
                    .records
                    .get(key)
                    .is_some_and(|s| s.same_row(&entry.status));
                if !same_row {
                    durable = true;
                    view.records.insert(key.clone(), entry.status.clone());
                } else if let Some(old) = view.records.get_mut(key)
                    && (old.phase != entry.status.phase
                        || old.hint != entry.status.hint
                        || old.token != entry.status.token)
                {
                    // An identical refresh rotates the removal fence, but not the
                    // Saved page's content revision.
                    phase = true;
                    old.phase = entry.status.phase;
                    old.hint = entry.status.hint;
                    old.token.clone_from(&entry.status.token);
                }
            }
            if durable {
                view.revision = view.revision.wrapping_add(1);
            }
            durable || phase
        });
    }
}

enum AttemptResult {
    Saved {
        committed: Fingerprint,
        token: String,
    },
    Reload, // Intent or committed snapshot changed outside this attempt.
    Retry {
        error: ApiError,
        retry_after: Option<Duration>,
        reload: bool,
    },
}

struct Attempt {
    job: Arc<Record>,
    cancelled: Arc<AtomicBool>,
    progress: watch::Receiver<Progress>,
    sample: Instant,
    run: BoxFuture<'static, AttemptResult>,
}

impl Attempt {
    fn start(
        scope: Scope,
        access: AccessRx,
        disk: Disk,
        transfer: Transfer,
        job: Arc<Record>,
        expected_committed: Option<Fingerprint>,
    ) -> Self {
        let (report, progress) = watch::channel((0, 0));
        let cancelled = Arc::new(AtomicBool::new(false));
        let work = job.clone();
        let token = cancelled.clone();
        let run = Box::pin(async move {
            let mut online = scope.access.clone();
            let retry_after = online.session.observe_backpressure();
            let live: Live = Arc::new(move || {
                if token.load(Ordering::Acquire) {
                    return Err(STALE);
                }
                scope.check_set(&access, true)
            });
            if let Err(error) = live() {
                return AttemptResult::Retry {
                    error,
                    retry_after: None,
                    reload: false,
                };
            }
            let save =
                match transfer(online.clone(), work.target.clone(), report, live.clone()).await {
                    Ok(save) => save,
                    Err(error) => {
                        return AttemptResult::Retry {
                            error,
                            retry_after: retry_after.get().copied(),
                            reload: false,
                        };
                    }
                };
            match disk
                .run(move |open| {
                    live()?;
                    let store = open(&online)?;
                    let committed = fingerprint(&save.membership);
                    let _audio_guard = collections::lock_pin_members(&online, &save)?;
                    live()?;
                    Ok(store
                        .publish(&online, &work, expected_committed, save.membership, || {
                            live()
                        })?
                        .map(|token| (committed, token)))
                })
                .await
            {
                Ok(Some((committed, token))) => AttemptResult::Saved { committed, token },
                Ok(None) => AttemptResult::Reload,
                Err(error) => AttemptResult::Retry {
                    error,
                    retry_after: None,
                    reload: true,
                },
            }
        });
        Self {
            job,
            cancelled,
            progress,
            sample: Instant::now() + PROGRESS_INTERVAL,
            run,
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        // Fence already-running blocking work, then drop the network future.
        self.cancelled.store(true, Ordering::Release);
    }
}

enum StorageResult {
    Listed(Scope, Result<Vec<Stored>, ApiError>),
    Expired {
        scope: Scope,
        job: Arc<Record>,
        result: Result<Option<Stored>, ApiError>,
    },
    Set {
        scope: Scope,
        before: Option<String>,
        result: Result<Stored, ApiError>,
        reply: oneshot::Sender<Result<(), ApiError>>,
    },
}

enum Event {
    Access,
    Personal,
    Command(Option<Command>),
    Storage(StorageResult),
    Attempt(AttemptResult),
    Sample,
    Wake,
}

async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => pending().await,
    }
}

async fn poll<T>(run: Option<&mut BoxFuture<'static, T>>) -> T {
    match run {
        Some(run) => run.await,
        None => pending().await,
    }
}

async fn network_changed(scope: Option<&Scope>) {
    if let Some(scope) = scope {
        let mut rx = scope.network.clone();
        let _ = rx.wait_for(|n| *n != scope.generation).await;
    } else {
        pending().await
    }
}

async fn personal_changed(changes: &mut Option<watch::Receiver<u64>>) {
    if let Some(changes) = changes
        && changes.changed().await.is_ok()
    {
        return;
    }
    pending().await
}

async fn run(
    mut access: AccessRx,
    epoch: Arc<AtomicU64>,
    mut commands: mpsc::Receiver<Command>,
    view: watch::Sender<View>,
    disk: Disk,
    transfer: Transfer,
) {
    let mut scope: Option<Scope> = None;
    let mut owner = None;
    let mut rows = Rows::default();
    let mut attempt: Option<Attempt> = None;
    let mut storage: Option<BoxFuture<'static, StorageResult>> = None;
    let mut load = false;
    let mut load_backoff = Backoff::default();
    let mut connection = None;
    let mut personal = None;
    let mut refresh_on_ready = false;
    let mut receive = true;

    loop {
        let (next_owner, next) = {
            let current = access.borrow_and_update();
            (
                current
                    .as_ref()
                    .and_then(|a| SchedulerOwner::capture(a, &epoch)),
                current
                    .as_ref()
                    .and_then(|a| Scope::capture(a, &epoch).ok()),
            )
        };
        if access.has_changed().is_err() {
            break;
        }
        let same_owner = owner == next_owner;
        let same_scope = match (&scope, &next) {
            (Some(a), Some(b)) => a.same(b),
            (None, None) => true,
            _ => false,
        };
        if !same_owner || !same_scope {
            attempt = None;
            if same_owner {
                rows.interrupt();
                refresh_on_ready = next.as_ref().is_some_and(|s| !s.offline());
                if refresh_on_ready && scope.as_ref().is_some_and(Scope::offline) {
                    for entry in rows.entries.values_mut() {
                        entry.resume_reconciliation();
                    }
                }
            } else {
                rows = Rows::default();
                refresh_on_ready = false;
            }
            owner = next_owner;
            scope = next;
            load = scope.is_some();
            load_backoff = Backoff::default();
            connection = None;
            personal = scope.as_ref().filter(|s| !s.offline()).map(|s| {
                let mut changes = s.access.personal.changes();
                changes.mark_changed();
                changes
            });
        }
        let now = Instant::now();
        let mut wake = None;
        if storage.is_none()
            && attempt.is_none()
            && let Some(scope) = &scope
        {
            if load && load_backoff.ready(now) {
                let (disk, check, captured) = (disk.clone(), access.clone(), scope.clone());
                storage = Some(Box::pin(async move {
                    let operation_scope = captured.clone();
                    let result = disk
                        .run(move |open| {
                            operation_scope.check(&check)?;
                            let access = &operation_scope.access;
                            // Corrupt records are not scheduled or restored from
                            // a cached row; valid records remain independent.
                            let (good, _) = open(access)?.scan(access)?;
                            Ok(good.into_iter().map(Stored::from).collect())
                        })
                        .await;
                    StorageResult::Listed(captured, result)
                }));
            } else {
                // A global scan error backs off the scan, not known-good jobs.
                // Publish still verifies the on-disk token before committing.
                wake = load_backoff.due.filter(|_| load);
                if !scope.offline() {
                    if let Some(key) = rows.ready(now) {
                        rows.requeue(&key);
                        let entry = rows.entries.get_mut(&key).unwrap();
                        entry.schedule = Schedule::Active;
                        entry.status.phase = Phase::Downloading {
                            verified: 0,
                            total: 0,
                        };
                        entry.status.hint = None;
                        attempt = Some(Attempt::start(
                            scope.clone(),
                            access.clone(),
                            disk.clone(),
                            transfer.clone(),
                            entry.intent.clone(),
                            entry.status.committed,
                        ));
                    } else {
                        wake = wake.into_iter().chain(rows.due()).min();
                    }
                }
            }
        }
        if let Some(scope) = &scope {
            // A transfer can wait indefinitely on the network. Neither it nor
            // offline mode may prevent a removal from expiring on time.
            // Let user commands through between overdue records on startup.
            if storage.is_none()
                && commands.is_empty()
                && let Some((due, job)) = rows.expiry(now)
            {
                if due <= now {
                    let (disk, check, captured) = (disk.clone(), access.clone(), scope.clone());
                    storage = Some(Box::pin(async move {
                        let operation_scope = captured.clone();
                        let work = job.clone();
                        let result = disk
                            .run(move |open| {
                                let live = || operation_scope.check_set(&check, false);
                                live()?;
                                let access = &operation_scope.access;
                                Ok(open(access)?
                                    .expire(access, &work.key, &work.token, live)?
                                    .map(Stored::from))
                            })
                            .await;
                        StorageResult::Expired {
                            scope: captured,
                            job,
                            result,
                        }
                    }));
                } else {
                    // Recheck the wall clock after sleep or a clock adjustment.
                    wake = wake
                        .into_iter()
                        .chain([due, now + Duration::from_secs(30)])
                        .min();
                }
            }
            rows.project(Some(scope.access.epoch), &view);
        } else {
            Rows::default().project(None, &view);
        }

        let sample = attempt.as_ref().map(|work| work.sample);
        let event = tokio::select! {
            biased;
            _ = access.changed() => Event::Access,
            _ = network_changed(scope.as_ref()) => Event::Access,
            cmd = commands.recv(), if storage.is_none() && receive => Event::Command(cmd),
            result = poll(storage.as_mut()) => Event::Storage(result),
            _ = personal_changed(&mut personal) => Event::Personal,
            _ = wait_until(sample) => Event::Sample,
            result = poll(attempt.as_mut().map(|work| &mut work.run)) => Event::Attempt(result),
            _ = wait_until(wake) => Event::Wake,
        };
        let now = Instant::now();
        match event {
            Event::Access | Event::Wake => {}
            Event::Personal => {
                let access = &scope.as_ref().unwrap().access;
                access.personal.read(|status, replica| {
                    if status.epoch != access.epoch || status.link != Link::Ready {
                        return;
                    }
                    if connection != Some(status.generation) {
                        // Socket churn alone must not restart a failed HTTP request.
                        if std::mem::take(&mut refresh_on_ready) || connection.is_some() {
                            rows.refresh_saved();
                        }
                        connection = Some(status.generation);
                        load_backoff = Backoff::default();
                    }
                    for entry in rows.entries.values_mut() {
                        let target = &entry.intent.target;
                        if let Some(kind) = target.kind.playlist()
                            && let Some(p) =
                                replica.live_summary(&target.id).filter(|p| p.kind == kind)
                        {
                            entry.observe(Source {
                                revision: p.revision,
                                ready: p.evaluation_ready(),
                                available: p.available_count,
                            });
                        }
                    }
                });
            }
            Event::Command(None) => receive = false,
            Event::Command(Some(Command {
                scope: captured,
                target,
                mut change,
                reply,
            })) => {
                let save = matches!(change, Change::Save);
                if let Err(err) = captured.check_set(&access, save) {
                    let _ = reply.send(Err(err));
                    continue;
                }
                let key = match collections::pin_key(&captured.access, target.kind, &target.id) {
                    Ok(key) => key,
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        continue;
                    }
                };
                let before = rows.entries.get(&key).map(|e| e.intent.token.clone());
                if let Change::Remove(expected) = &mut change {
                    // A request can arrive during the initial scan. Otherwise
                    // reject stale cancellation before touching a new worker.
                    if expected.is_none() && rows.entries.get(&key).is_some_and(|e| e.discovered) {
                        *expected = before.clone();
                    } else if *expected != before {
                        let _ = reply.send(Err(CHANGED));
                        continue;
                    }
                    if attempt
                        .as_ref()
                        .is_some_and(|a| a.job.key == key && a.job.target.kind == target.kind)
                    {
                        attempt = None;
                        if let Some(entry) = rows.entries.get_mut(&key) {
                            entry.status.phase = Phase::Pending;
                        }
                    }
                }
                let (disk, check) = (disk.clone(), access.clone());
                storage = Some(Box::pin(async move {
                    let operation_scope = captured.clone();
                    let result = disk
                        .run(move |open| {
                            let live = || {
                                operation_scope.check_set(&check, save)?;
                                let access = &operation_scope.access;
                                if save
                                    && target.kind == Kind::Derived
                                    && !access
                                        .personal
                                        .can_download_playlist(access.epoch, &target.id)
                                {
                                    return Err(DETAIL_CHANGED);
                                }
                                Ok(())
                            };
                            live()?;
                            let store = open(&operation_scope.access)?;
                            store
                                .change(&operation_scope.access, &target, change, live)
                                .map(Stored::from)
                        })
                        .await;
                    StorageResult::Set {
                        scope: captured,
                        before,
                        result,
                        reply,
                    }
                }));
            }
            Event::Storage(StorageResult::Listed(captured, result)) => {
                storage = None;
                if captured.check(&access).is_ok() {
                    match result {
                        Ok(records) => {
                            rows.replace(records);
                            if let Some(rx) = &mut personal {
                                rx.mark_changed();
                            }
                            load = false;
                            load_backoff = Backoff::default();
                        }
                        Err(_) => load_backoff.fail(now),
                    }
                }
            }
            Event::Storage(StorageResult::Expired {
                scope: captured,
                job,
                result,
            }) => {
                storage = None;
                if captured.current_account(&access).is_ok()
                    && let Some(entry) = rows.entries.get_mut(&job.key)
                    && Arc::ptr_eq(&entry.intent, &job)
                {
                    match result {
                        Ok(Some(record)) => rows.put(record),
                        Ok(None) => {
                            rows.entries.remove(&job.key);
                        }
                        Err(_) => {
                            // Failed cleanup cannot extend the user's undo window.
                            if !job.undoable() {
                                entry.status.undo_token = None;
                                entry.status.committed = None;
                                entry.status.has_committed = false;
                                entry.status.phase = Phase::Pending;
                            }
                            entry.backoff.fail(now);
                            if entry.backoff.failures >= MAX_PIN_ATTEMPTS {
                                entry.schedule = Schedule::Stopped;
                            }
                        }
                    }
                }
            }
            Event::Storage(StorageResult::Set {
                scope: captured,
                before,
                result,
                reply,
            }) => {
                storage = None;
                if captured.current_account(&access).is_ok() {
                    match &result {
                        Ok(stored) => {
                            let record = &stored.intent;
                            if attempt.as_ref().is_some_and(|work| {
                                work.job.key == record.key
                                    && (work.job.token != record.token || !record.wanted)
                            }) {
                                attempt = None;
                            }
                        }
                        // A storage error can be after the atomic rename.
                        Err(_) => load = true,
                    }
                }
                let _ = reply.send(result.map(|stored| {
                    if captured.current_account(&access).is_ok() {
                        // An idempotent Set can return the old token while
                        // an already-submitted publication is completing.
                        let superseded = rows.entries.get(&stored.intent.key).is_some_and(|e| {
                            before.as_ref() == Some(&stored.intent.token)
                                && e.intent.token != stored.intent.token
                        });
                        if !superseded {
                            rows.put(stored);
                            if let Some(rx) = &mut personal {
                                rx.mark_changed();
                            }
                            rows.project(Some(captured.access.epoch), &view);
                        }
                    }
                }));
            }
            Event::Attempt(result) => {
                let work = attempt.take().unwrap();
                if scope
                    .as_ref()
                    .is_some_and(|s| s.check_set(&access, true).is_ok())
                    && let Some(entry) = rows.entries.get_mut(&work.job.key)
                    && Arc::ptr_eq(&entry.intent, &work.job)
                {
                    if let Some(rx) = &mut personal {
                        rx.mark_changed();
                    }
                    match result {
                        AttemptResult::Saved { committed, token } => {
                            entry.discovered = false;
                            entry.status.token.clone_from(&token);
                            Arc::make_mut(&mut entry.intent).token = token;
                            entry.status.committed = Some(committed);
                            entry.status.has_committed = true;
                            entry.status.phase = Phase::Saved;
                            entry.backoff = Backoff::default();
                            entry.bursts = 0;
                        }
                        AttemptResult::Reload => {
                            entry.status.phase = Phase::Pending;
                            entry.backoff.fail(now);
                            load = true;
                        }
                        AttemptResult::Retry {
                            error,
                            retry_after,
                            reload,
                        } => {
                            entry.failed(now, error, retry_after);
                            load |= reload;
                        }
                    }
                }
            }
            Event::Sample => {
                let work = attempt.as_mut().unwrap();
                work.sample = now + PROGRESS_INTERVAL;
                if scope
                    .as_ref()
                    .is_some_and(|s| s.check_set(&access, true).is_ok())
                    && let Some(entry) = rows.entries.get_mut(&work.job.key)
                    && Arc::ptr_eq(&entry.intent, &work.job)
                {
                    let (verified, total) = *work.progress.borrow_and_update();
                    entry.status.phase = Phase::Downloading { verified, total };
                }
            }
        }
    }
    drop(attempt);
    Rows::default().project(None, &view);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{Api, Origin},
        playlist_pin_store::{Membership, Provenance},
    };
    use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf};
    use tokio::time::timeout;

    fn target(id: &str) -> Target {
        Target {
            id: id.into(),
            title: "Playlist".into(),
            kind: Kind::Manual,
        }
    }

    fn pending_record(key: &str) -> Record {
        Record {
            key: key.into(),
            target: target(key),
            token: "synthetic-token".into(),
            wanted: true,
            undo_until: None,
            committed: None,
        }
    }

    #[test]
    fn exhausted_http_backpressure_waits_for_reconciliation_and_the_full_server_floor() {
        let now = Instant::now();
        for (status, wait, expected) in [
            (429, None, 60),
            (429, Some(3), 60),
            (429, Some(3600), 3600),
            (503, Some(3600), 3600),
        ] {
            let mut rows = Rows::default();
            rows.put(pending_record("a").into());
            let entry = rows.entries.get_mut("a").unwrap();
            let source = Source {
                revision: 1,
                ready: true,
                available: Some(1),
            };
            entry.observe(source);
            entry.failed(
                now,
                ApiError {
                    status,
                    ..UNAVAILABLE
                },
                wait.map(Duration::from_secs),
            );
            entry.observe(Source {
                revision: 2,
                ..source
            });
            entry.resume_reconciliation();
            rows.refresh_saved();
            rows.replace(vec![pending_record("a").into()]);
            let due = now + Duration::from_secs(expected);
            assert_eq!(rows.due(), Some(due));
            assert_eq!(rows.ready(due - Duration::from_millis(1)), None);
            assert_eq!(rows.entries["a"].status.phase, Phase::Retry);
            assert_eq!(rows.ready(due).as_deref(), Some("a"));
        }
    }

    #[test]
    fn transient_pins_back_off_without_starving_later_pins_or_resetting_on_reconnect() {
        let now = Instant::now();
        let mut rows = Rows::default();
        rows.put(pending_record("a").into());
        rows.put(pending_record("b").into());
        assert_eq!(rows.ready(now).as_deref(), Some("a"));
        rows.requeue("a");
        let temporary = ApiError {
            status: 503,
            ..UNAVAILABLE
        };
        rows.entries
            .get_mut("a")
            .unwrap()
            .failed(now, temporary, None);
        assert_eq!(rows.ready(now).as_deref(), Some("b"));
        rows.entries.get_mut("b").unwrap().status.phase = Phase::Saved;
        let first = now + Duration::from_secs(2);
        assert_eq!(rows.due(), Some(first));
        rows.refresh_saved();
        assert_eq!(rows.entries["b"].status.phase, Phase::Pending);
        assert_eq!(rows.due(), Some(first));
        rows.entries.get_mut("b").unwrap().status.phase = Phase::Saved;
        assert_eq!(rows.ready(now), None);
        assert_eq!(rows.ready(first).as_deref(), Some("a"));
        rows.entries
            .get_mut("a")
            .unwrap()
            .failed(first, temporary, None);
        let second = first + Duration::from_secs(4);
        assert_eq!(rows.due(), Some(second));
        assert_eq!(rows.ready(second).as_deref(), Some("a"));
        let mut now = second;
        for pause in [60, 120, 240, 480, 900, 900] {
            for delay in [pause, 2, 4] {
                rows.entries
                    .get_mut("a")
                    .unwrap()
                    .failed(now, temporary, None);
                assert_eq!(rows.entries["a"].status.phase, Phase::Retry);
                assert!(rows.entries["a"].status.wanted);
                now += Duration::from_secs(delay);
                rows.refresh_saved();
                rows.entries.get_mut("b").unwrap().status.phase = Phase::Saved;
                assert_eq!(rows.due(), Some(now));
                assert_eq!(rows.ready(now - Duration::from_millis(1)), None);
                assert_eq!(rows.ready(now).as_deref(), Some("a"));
            }
        }
    }

    #[test]
    fn permanent_failure_stops_until_a_new_intent_or_relevant_source_change() {
        let now = Instant::now();
        let mut rows = Rows::default();
        let mut intent = pending_record("a");
        rows.put(intent.clone().into());
        let missing = ApiError {
            status: 404,
            ..UNAVAILABLE
        };
        rows.entries
            .get_mut("a")
            .unwrap()
            .failed(now, missing, None);
        assert_eq!(rows.ready(now), None);
        assert_eq!(rows.due(), None);
        rows.interrupt();
        rows.refresh_saved();
        rows.replace(vec![intent.clone().into()]);
        rows.put(intent.clone().into());
        assert_eq!(rows.ready(now), None);
        let entry = rows.entries.get_mut("a").unwrap();
        let same = Source {
            revision: 3,
            ready: true,
            available: Some(1),
        };
        entry.observe(same);
        entry.observe(same);
        entry.observe(Source {
            revision: 2,
            ..same
        });
        entry.observe(Source {
            revision: 4,
            ready: false,
            ..same
        });
        assert!(!entry.scheduled());
        entry.observe(Source {
            revision: 4,
            ..same
        });
        assert!(entry.scheduled());
        for status in [401, 403, 0] {
            entry.failed(
                now,
                ApiError {
                    status,
                    ..UNAVAILABLE
                },
                None,
            );
            entry.observe(Source {
                revision: 5,
                ..same
            });
            entry.resume_reconciliation();
            assert!(!entry.scheduled());
        }
        intent.token = "repinned".into();
        rows.put(intent.into());
        assert_eq!(rows.ready(now).as_deref(), Some("a"));
    }

    #[test]
    fn detail_feedback_tracks_typed_phase_without_repeating_saved_state() {
        let mut rows = Rows::default();
        rows.put(pending_record("a").into());
        let status = &mut rows.entries.get_mut("a").unwrap().status;
        assert_eq!(status.detail_feedback(), "Waiting to download");
        status.phase = Phase::Downloading {
            verified: 2,
            total: 4,
        };
        assert_eq!(status.detail_feedback(), "Downloading 2 of 4");
        status.phase = Phase::Retry;
        status.hint = Some("The library is temporarily unavailable.");
        assert_eq!(
            status.detail_feedback(),
            "Download interrupted · The library is temporarily unavailable."
        );
        status.has_committed = true;
        status.phase = Phase::Saved;
        assert_eq!(status.detail_feedback(), "");
        assert_eq!(status.label(), "Saved on this device");
        status.phase = Phase::Pending;
        assert_eq!(status.detail_feedback(), "Refresh pending");
        status.phase = Phase::Downloading {
            verified: 0,
            total: 0,
        };
        assert_eq!(status.detail_feedback(), "Refreshing");
        status.phase = Phase::Downloading {
            verified: 2,
            total: 4,
        };
        assert_eq!(status.detail_feedback(), "Refreshing 2 of 4");
    }

    #[test]
    fn progress_and_refresh_keep_revision_and_playable_snapshot() {
        let mut record = pending_record("a");
        let mut rows = Rows::default();
        let (tx, view) = watch::channel(View::default());
        let membership = |track: &str, occurrence_id: &str| Membership {
            title: "Saved".into(),
            tracks: vec![track.into()],
            provenance: Some(Provenance {
                revision: 7,
                occurrence_ids: vec![occurrence_id.into()],
            }),
        };
        record.committed = Some(membership("one", "first"));
        rows.put(record.clone().into());
        rows.project(Some(3), &tx);
        let revision = view.borrow().revision;
        assert!(rows.ready(Instant::now()).is_none());
        rows.refresh_saved();
        rows.project(Some(3), &tx);
        assert_eq!(
            view.borrow().records["a"].label(),
            "Saved · Refresh pending"
        );
        let a = rows.entries.get_mut("a").unwrap();
        a.status.phase = Phase::Downloading {
            verified: 2,
            total: 4,
        };
        rows.project(Some(3), &tx);
        assert_eq!(view.borrow().revision, revision);
        let a = rows.entries.get_mut("a").unwrap();
        a.failed(
            Instant::now(),
            ApiError {
                status: 503,
                ..UNAVAILABLE
            },
            None,
        );
        rows.project(Some(3), &tx);
        assert_eq!(
            view.borrow().records["a"].label(),
            "Saved · Refresh interrupted · Will resume automatically"
        );
        assert!(view.borrow().records["a"].has_committed);
        assert_eq!(view.borrow().revision, revision);
        record.token = "rotated-token".into();
        rows.put(record.clone().into());
        rows.project(Some(3), &tx);
        assert_eq!(view.borrow().revision, revision);
        assert_eq!(view.borrow().records["a"].phase, Phase::Saved);
        // A replaced playlist entry can retain the same recording and title.
        // Its changed identity must still invalidate the Saved page projection.
        record.committed = Some(membership("one", "second"));
        rows.put(record.clone().into());
        rows.project(Some(3), &tx);
        assert_eq!(view.borrow().revision, revision + 1);
        assert_eq!(view.borrow().records["a"].phase, Phase::Saved);
        record.committed = Some(membership("two", "third"));
        rows.put(record.into());
        rows.project(Some(3), &tx);
        assert_eq!(view.borrow().revision, revision + 2);
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("spofify-pin-worker-test-{}", uuid::Uuid::new_v4()));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn manifest_cooldown_survives_reconnect_then_only_relevant_source_changes_rearm_absence()
    {
        use crate::{
            api::tests::Wire,
            personal::{PersonalUpdate, Snapshot},
            personal_bridge::PersonalHub,
        };
        let root = Fixture::new();
        let wire = Wire::new(vec![
            b"HTTP/1.1 429 Busy\r\nRetry-After: 3600\r\nContent-Length: 0\r\n\r\n".to_vec(),
            b"HTTP/1.1 404 Missing\r\nContent-Length: 0\r\n\r\n".to_vec(),
            b"HTTP/1.1 403 Denied\r\nContent-Length: 0\r\n\r\n".to_vec(),
        ]);
        let api = Arc::new(wire.api());
        let hub = PersonalHub::default();
        let online = Access {
            epoch: 7,
            session: api.test_session(),
            api,
            offline: false,
            personal: hub.access(),
        };
        let playlist = |revision| {
            serde_json::from_value(serde_json::json!({
                "id":"mix", "name":"Mix", "description":"", "kind":"manual", "countState":"exact",
                "trackCount":1,"availableCount":1,"capabilities":{"editMetadata":true,"editEntries":true,
                "editDefinition":false,"play":true,"copyToManual":false,"delete":true,"addTracks":true},
                "revision":revision,"createdAt":"2026-08-03T00:00:00Z","updatedAt":"2026-08-03T00:00:00Z"
            })).unwrap()
        };
        let ready = |generation, revision| {
            hub.begin(online.epoch, generation);
            hub.receive(
                online.epoch,
                generation,
                PersonalUpdate::Snapshot(Snapshot {
                    playlists: vec![playlist(revision)],
                    ..Default::default()
                }),
            )
            .unwrap();
        };
        ready(1, 1);
        let (_access, rx) = watch::channel(Some(online.clone()));
        let path = root.0.clone();
        let open: Open = Arc::new(move |access| Store::open(&path, access));
        let (controller, mut view) =
            start_with(rx, Arc::new(online.epoch.into()), open, Arc::new(transfer));
        controller.set(&online, target("mix"), true).await.unwrap();
        let interrupted = |v: &View| {
            v.records
                .values()
                .any(|s| s.wanted && s.phase == Phase::Retry)
        };
        timeout(Duration::from_secs(3), view.wait_for(interrupted))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(wire.request_count(), 1);
        tokio::time::pause();
        ready(2, 2);
        tokio::time::advance(Duration::from_secs(3599)).await;
        tokio::task::yield_now().await;
        assert!(!view.has_changed().unwrap());
        assert_eq!(wire.request_count(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::time::resume();
        timeout(
            Duration::from_secs(3),
            view.wait_for(|v| {
                v.records
                    .values()
                    .any(|s| s.label().contains("no longer available"))
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(wire.request_count(), 2);
        ready(3, 2);
        tokio::task::yield_now().await;
        assert!(!view.has_changed().unwrap());
        hub.receive(
            online.epoch,
            3,
            PersonalUpdate::Change(crate::personal::Change {
                playlist: Some(playlist(3)),
                ..Default::default()
            }),
        )
        .unwrap();
        timeout(
            Duration::from_secs(3),
            view.wait_for(|v| interrupted(v) && v.records.values().all(|s| s.hint.is_none())),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(wire.request_count(), 3);
        ready(5, 4);
        tokio::task::yield_now().await;
        assert!(!view.has_changed().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn subscription_recovers_after_exhaustion_and_sleeps_offline_until_reconnected() {
        let root = Fixture::new();
        let api = Arc::new(Api::new(Origin::parse("https://music.invalid").unwrap()).unwrap());
        let online = Access {
            epoch: 7,
            session: api.test_session(),
            api,
            offline: false,
            personal: Default::default(),
        };
        let (access, rx) = watch::channel(Some(online.clone()));
        let path = root.0.clone();
        let open: Open = Arc::new(move |access| Store::open(&path, access));
        let store = open(&online).unwrap();
        let (started, mut attempts) = mpsc::unbounded_channel();
        let fake: Transfer = Arc::new(move |_, target, _, live| {
            let started = started.clone();
            Box::pin(async move {
                live()?;
                let (finish, result) = oneshot::channel();
                assert!(started.send((target.id, finish)).is_ok());
                result.await.unwrap()
            })
        });
        let (controller, mut view) = start_with(rx, Arc::new(online.epoch.into()), open, fake);
        let pin = target("mix");
        let key = collections::pin_key(&online, pin.kind, &pin.id).unwrap();
        let phase = |phase| {
            let key = &key;
            move |v: &View| v.records.get(key).is_some_and(|s| s.phase == phase)
        };
        controller.set(&online, pin.clone(), true).await.unwrap();
        let temporary = ApiError {
            status: 503,
            ..UNAVAILABLE
        };
        for delay in [2, 4, 60, 2, 4] {
            let (id, finish) = attempts.recv().await.unwrap();
            assert_eq!(id, pin.id);
            assert!(finish.send(Err(temporary)).is_ok());
            view.wait_for(phase(Phase::Retry)).await.unwrap();
            assert!(
                view.borrow().records[&key].wanted && !view.borrow().records[&key].has_committed
            );
            tokio::time::advance(Duration::from_secs(delay) - Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
            assert!(attempts.try_recv().is_err());
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        let (_, finish) = attempts.recv().await.unwrap();
        assert!(finish.send(Err(temporary)).is_ok());
        view.wait_for(phase(Phase::Retry)).await.unwrap();
        online.session.set_offline(true);
        access.send_replace(Some(Access {
            offline: true,
            ..online.clone()
        }));
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        assert!(attempts.try_recv().is_err());
        online.session.set_offline(false);
        access.send_replace(Some(online.clone()));
        let (_, finish) = timeout(Duration::from_secs(1), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        let membership = Membership {
            title: "Recovered".into(),
            tracks: vec![],
            provenance: Some(Provenance {
                revision: 1,
                occurrence_ids: vec![],
            }),
        };
        assert!(
            finish
                .send(Ok(collections::PinSave {
                    membership: membership.clone(),
                    verified_ids: vec![]
                }))
                .is_ok()
        );
        view.wait_for(phase(Phase::Saved)).await.unwrap();
        assert_eq!(
            store.get(&online, &key).unwrap().unwrap().committed,
            Some(membership)
        );

        let other = target("cancel");
        controller.set(&online, other.clone(), true).await.unwrap();
        let (id, finish) = attempts.recv().await.unwrap();
        assert_eq!(id, other.id);
        assert!(finish.send(Err(temporary)).is_ok());
        view.wait_for(|v| v.records.values().any(|s| s.phase == Phase::Retry))
            .await
            .unwrap();
        controller.set(&online, other, false).await.unwrap();
        tokio::time::advance(MAX_RECONCILE * 2).await;
        tokio::task::yield_now().await;
        assert!(attempts.try_recv().is_err());
    }

    #[tokio::test]
    async fn stale_refresh_cannot_replace_newer_membership_for_the_same_intent() {
        let root = Fixture::new();
        let api = Arc::new(Api::new(Origin::parse("https://music.invalid").unwrap()).unwrap());
        let online = Access {
            epoch: 8,
            session: api.test_session(),
            api,
            offline: false,
            personal: Default::default(),
        };
        let path = root.0.clone();
        let open: Open = Arc::new(move |access| Store::open(&path, access));
        let store = open(&online).unwrap();
        let pin = store
            .set(&online, target("refresh"), true, || Ok(()))
            .unwrap();
        // An empty synthetic snapshot never opens the installed audio store.
        let snapshot = |title: &str| Membership {
            title: title.into(),
            tracks: vec![],
            provenance: Some(Provenance {
                revision: 7,
                occurrence_ids: vec![],
            }),
        };
        let token = store
            .publish(&online, &pin, None, snapshot("Previous"), || Ok(()))
            .unwrap()
            .unwrap();
        let captured = Stored::from(store.get(&online, &pin.key).unwrap().unwrap());
        assert_eq!(captured.intent.token, token);
        assert!(captured.intent.committed.is_none());
        let basis = captured.intent.clone();
        assert_eq!(captured.committed, Some(fingerprint(&snapshot("Previous"))));

        let epoch = Arc::new(AtomicU64::new(online.epoch));
        let (_access, rx) = watch::channel(Some(online.clone()));
        let fake: Transfer = Arc::new(move |_, _, _, _| {
            Box::pin(async move {
                Ok(collections::PinSave {
                    membership: snapshot("Stale candidate"),
                    verified_ids: vec![],
                })
            })
        });
        let mut attempt = Attempt::start(
            Scope::capture(&online, &epoch).unwrap(),
            rx,
            Disk::new(open),
            fake,
            Arc::new(captured.intent),
            captured.committed,
        );
        // Another process publishes identical content. The fingerprint is
        // unchanged, but the rotated token must still reject the stale attempt.
        let newer_token = store
            .publish(
                &online,
                &basis,
                captured.committed,
                snapshot("Previous"),
                || Ok(()),
            )
            .unwrap()
            .unwrap();
        assert_ne!(newer_token, token);
        let result = timeout(Duration::from_secs(5), &mut attempt.run)
            .await
            .unwrap();
        assert!(matches!(result, AttemptResult::Reload));
        let current = store.get(&online, &pin.key).unwrap().unwrap();
        assert_eq!(current.token, newer_token);
        assert_eq!(current.committed, Some(snapshot("Previous")));
    }

    struct NotifyDrop(Option<oneshot::Sender<()>>);
    impl Drop for NotifyDrop {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }

    #[tokio::test]
    async fn expiry_hides_authority_but_retains_terminal_pin_until_a_new_owner() {
        let root = Fixture::new();
        timeout(Duration::from_secs(5), async {
            let api = Arc::new(Api::new(Origin::parse("https://music.invalid").unwrap()).unwrap());
            let online = Access {
                epoch: 7,
                session: api.test_session(),
                api,
                offline: false,
                personal: Default::default(),
            };
            let epoch = Arc::new(AtomicU64::new(online.epoch));
            let (access, rx) = watch::channel(Some(online.clone()));
            let path = root.0.clone();
            let open: Open = Arc::new(move |access| Store::open(&path, access));
            let (started, mut attempts) = mpsc::unbounded_channel();
            let fake: Transfer = Arc::new(move |access, _, _, live| {
                let started = started.clone();
                Box::pin(async move {
                    live()?;
                    started.send(access.epoch).unwrap();
                    Err(ApiError {
                        status: 404,
                        ..error("Not found. Try again.")
                    })
                })
            });
            let (controller, mut view) = start_with(rx, epoch.clone(), open, fake);
            let pin = target("lost");
            let key = collections::pin_key(&online, pin.kind, &pin.id).unwrap();
            controller.set(&online, pin.clone(), true).await.unwrap();
            assert_eq!(attempts.recv().await, Some(7));
            let terminal = |v: &View| v.records.get(&key).is_some_and(|s| s.phase == Phase::Retry);
            assert!(
                !view.wait_for(terminal).await.unwrap().records[&key]
                    .detail_feedback()
                    .to_lowercase()
                    .contains("try again")
            );

            online.session.test_expire_without_revoking();
            access.send_replace(Some(online.clone()));
            view.wait_for(|v| v.epoch.is_none() && v.records.is_empty())
                .await
                .unwrap();
            assert!(
                controller
                    .set(&online, pin.clone(), false)
                    .await
                    .unwrap_err()
                    .expired
            );

            // A replacement transport revalidates the same origin, account and epoch.
            let revalidated = Access {
                session: online.api.test_session(),
                ..online.clone()
            };
            access.send_replace(Some(revalidated.clone()));
            controller.set(&revalidated, pin, true).await.unwrap();
            view.wait_for(terminal).await.unwrap();
            assert!(attempts.try_recv().is_err());

            // A real sign-out followed by a new account owner starts fresh, even
            // if it signs back in to the same persisted account and pin token.
            epoch.store(8, Ordering::SeqCst);
            let new_owner = Access {
                epoch: 8,
                session: online.api.test_session(),
                ..online
            };
            access.send_replace(Some(new_owner));
            assert_eq!(attempts.recv().await, Some(8));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn catalog_pins_resume_cancel_and_refresh_independently_for_the_same_id() {
        use crate::{personal::PersonalUpdate, personal_bridge::PersonalHub};

        let root = Fixture::new();
        timeout(Duration::from_secs(5), async {
            let hub = PersonalHub::default();
            let api = Arc::new(Api::new(Origin::parse("https://music.invalid").unwrap()).unwrap());
            let online = Access {
                epoch: 7,
                session: api.test_session(),
                api,
                offline: false,
                personal: hub.access(),
            };
            let ready = |generation| {
                hub.begin(online.epoch, generation);
                hub.receive(
                    online.epoch,
                    generation,
                    PersonalUpdate::Snapshot(Default::default()),
                )
                .unwrap();
            };
            ready(1);
            let epoch = Arc::new(AtomicU64::new(online.epoch));
            let (_access, rx) = watch::channel(Some(online.clone()));
            let path = root.0.clone();
            let open: Open = Arc::new(move |access| Store::open(&path, access));
            let store = open(&online).unwrap();
            let pin = |kind| Target {
                kind,
                ..target("shared")
            };
            let album = store
                .set(&online, pin(Kind::Album), true, || Ok(()))
                .unwrap();
            let artist_key = collections::pin_key(&online, Kind::Artist, "shared").unwrap();
            let (started, mut attempts) = mpsc::unbounded_channel();
            let fake: Transfer = Arc::new(move |_, target, _, live| {
                let started = started.clone();
                Box::pin(async move {
                    live()?;
                    let (finish, result) = oneshot::channel();
                    assert!(started.send((target.kind, live, finish)).is_ok());
                    Ok(collections::PinSave {
                        membership: result.await.unwrap(),
                        verified_ids: vec![],
                    })
                })
            });
            let (controller, mut view) = start_with(rx, epoch, open, fake);
            let (kind, live, finish) = attempts.recv().await.unwrap();
            assert_eq!(kind, Kind::Album);

            // Accept and queue other domains without waiting for the album.
            let absent_removal = controller.set(&online, pin(Kind::Artist), false);
            for kind in [Kind::Artist, Kind::Manual] {
                controller.set(&online, pin(kind), true).await.unwrap();
            }
            assert_eq!(view.borrow().records.len(), 3);
            assert_eq!(absent_removal.await, Err(CHANGED));
            assert_eq!(
                controller.set(&online, pin(Kind::Derived), true).await,
                Err(DETAIL_CHANGED)
            );
            controller
                .set(&online, pin(Kind::Manual), false)
                .await
                .unwrap();
            assert!(live().is_ok());
            controller.set(&online, album.target, false).await.unwrap();
            assert_eq!(live(), Err(STALE));
            assert!(finish.is_closed());
            assert!(!view.borrow().records[&album.key].wanted);

            let saved = |title: &str| Membership {
                title: title.into(),
                tracks: vec![],
                provenance: None,
            };
            let (kind, _, finish) = attempts.recv().await.unwrap();
            assert_eq!(kind, Kind::Artist);
            finish.send(saved("First")).unwrap();
            let complete = |v: &View| v.records[&artist_key].phase == Phase::Saved;
            view.wait_for(complete).await.unwrap();
            let first = store.get(&online, &artist_key).unwrap().unwrap();
            assert_eq!(first.committed, Some(saved("First")));

            ready(2);
            let (kind, _, finish) = attempts.recv().await.unwrap();
            assert_eq!(kind, Kind::Artist);
            assert!(view.borrow().records[&artist_key].has_committed);
            assert_eq!(store.get(&online, &artist_key), Ok(Some(first.clone())));
            let stale_removal = controller.set(&online, pin(Kind::Artist), false);
            finish.send(saved("Refreshed")).unwrap();
            view.wait_for(complete).await.unwrap();
            let refreshed = store.get(&online, &artist_key).unwrap().unwrap();
            assert_ne!(refreshed.token, first.token);
            assert_eq!(refreshed.committed, Some(saved("Refreshed")));
            assert_eq!(stale_removal.await, Err(CHANGED));

            ready(3);
            let (kind, live, finish) = attempts.recv().await.unwrap();
            assert_eq!(kind, Kind::Artist);
            let delayed_save = controller.set(&online, pin(kind), true);
            controller.set(&online, pin(kind), false).await.unwrap();
            assert!(finish.is_closed());
            assert_eq!(live(), Err(STALE));
            let removed = store.get(&online, &artist_key).unwrap().unwrap();
            assert!(removed.undoable());
            assert_eq!(removed.committed, refreshed.committed);
            assert_eq!(delayed_save.await, Err(CHANGED));
            assert_eq!(store.get(&online, &artist_key), Ok(Some(removed.clone())));
            controller
                .undo(&online, pin(kind), removed.token)
                .await
                .unwrap();
            assert_eq!(view.borrow().records[&artist_key].phase, Phase::Saved);
            assert_eq!(
                store.get(&online, &artist_key).unwrap().unwrap().committed,
                refreshed.committed
            );
            ready(4);
            let (kind, _, finish) = attempts.recv().await.unwrap();
            assert_eq!(kind, Kind::Artist);
            finish.send(saved("After undo")).unwrap();
            view.wait_for(complete).await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn offline_restart_can_undo_saved_and_pending_derived_pins_without_detail() {
        let root = Fixture::new();
        timeout(Duration::from_secs(5), async {
            let api = Arc::new(Api::new(Origin::parse("https://music.invalid").unwrap()).unwrap());
            let online = Access {
                epoch: 7,
                session: api.test_session(),
                api,
                offline: false,
                personal: Default::default(),
            };
            online.session.set_offline(true);
            let offline = Access {
                offline: true,
                ..online.clone()
            };
            let epoch = Arc::new(AtomicU64::new(online.epoch));
            let path = root.0.clone();
            let open: Open = Arc::new(move |access| Store::open(&path, access));
            let store = open(&offline).unwrap();
            let derived = |id| Target {
                kind: Kind::Derived,
                ..target(id)
            };
            let saved = store
                .set(&offline, derived("saved"), true, || Ok(()))
                .unwrap();
            let waiting = store
                .set(&offline, derived("waiting"), true, || Ok(()))
                .unwrap();
            let membership = Membership {
                title: "Original".into(),
                tracks: vec!["same".into(), "same".into()],
                provenance: Some(Provenance {
                    revision: 15,
                    occurrence_ids: vec!["a".into(), "b".into()],
                }),
            };
            store
                .publish(&offline, &saved, None, membership.clone(), || Ok(()))
                .unwrap()
                .unwrap();
            let (started, mut attempts) = mpsc::unbounded_channel();
            let fake: Transfer = Arc::new(move |_, target, _, _| {
                started.send(target.id).unwrap();
                Box::pin(pending())
            });
            let (access, rx) = watch::channel(Some(offline.clone()));
            let (controller, mut view) = start_with(rx, epoch.clone(), open.clone(), fake.clone());
            view.wait_for(|v| v.records.len() == 2).await.unwrap();
            for pin in [&saved, &waiting] {
                let before = view.borrow().revision;
                controller
                    .set(&offline, pin.target.clone(), false)
                    .await
                    .unwrap();
                let latest = view.borrow();
                let status = &latest.records[&pin.key];
                assert!(latest.revision > before);
                assert!(!status.wanted && status.undo_token.is_some());
                assert_eq!(status.label(), "Removal pending");
                assert_eq!(status.detail_feedback(), "");
            }
            let removed = store.get(&offline, &saved.key).unwrap().unwrap();
            drop(access);
            view.wait_for(|v| v.epoch.is_none()).await.unwrap();
            drop(controller);

            let (access, rx) = watch::channel(Some(offline.clone()));
            let (controller, mut view) = start_with(rx, epoch.clone(), open, fake);
            view.wait_for(|v| v.records.len() == 2).await.unwrap();
            assert_eq!(store.get(&offline, &saved.key), Ok(Some(removed.clone())));
            let token = |key: &str| view.borrow().records[key].undo_token.clone().unwrap();
            assert_eq!(token(&saved.key), removed.token);
            let before = view.borrow().revision;
            controller
                .undo(&offline, saved.target, removed.token)
                .await
                .unwrap();
            let restored = store.get(&offline, &saved.key).unwrap().unwrap();
            assert!(restored.wanted && restored.undo_until.is_none());
            assert_eq!(restored.committed, Some(membership));
            assert_eq!(view.borrow().records[&saved.key].phase, Phase::Saved);
            assert!(view.borrow().revision > before);
            let pending_token = token(&waiting.key);
            let undo = controller.undo(&offline, waiting.target.clone(), pending_token.clone());
            epoch.fetch_add(1, Ordering::SeqCst);
            assert_eq!(undo.await, Err(STALE));
            assert!(
                store
                    .get(&offline, &waiting.key)
                    .unwrap()
                    .unwrap()
                    .undoable()
            );
            assert!(attempts.try_recv().is_err());

            // A reauthenticated owner can still undo the pending intent offline.
            let offline = Access {
                epoch: 8,
                ..offline
            };
            access.send_replace(Some(offline.clone()));
            controller
                .undo(&offline, waiting.target, pending_token)
                .await
                .unwrap();
            assert_eq!(view.borrow().records[&waiting.key].phase, Phase::Pending);
            assert!(attempts.try_recv().is_err());
            online.session.set_offline(false);
            access.send_replace(Some(Access { epoch: 8, ..online }));
            assert_eq!(attempts.recv().await.as_deref(), Some("waiting"));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn removal_expires_offline_and_during_an_unrelated_transfer() {
        for offline in [true, false] {
            let root = Fixture::new();
            timeout(Duration::from_secs(5), async {
                let api =
                    Arc::new(Api::new(Origin::parse("https://music.invalid").unwrap()).unwrap());
                let access = Access {
                    epoch: 7,
                    session: api.test_session(),
                    api,
                    offline,
                    personal: Default::default(),
                };
                access.session.set_offline(offline);
                let path = root.0.clone();
                let open: Open = Arc::new(move |access| Store::open(&path, access));
                let store = open(&access).unwrap();
                let pin = store
                    .set(
                        &access,
                        Target {
                            kind: Kind::Album,
                            ..target("album")
                        },
                        true,
                        || Ok(()),
                    )
                    .unwrap();
                if !offline {
                    let saved = Membership {
                        title: "Album".into(),
                        tracks: vec!["track".into()],
                        provenance: None,
                    };
                    store
                        .publish(&access, &pin, None, saved, || Ok(()))
                        .unwrap()
                        .unwrap();
                }
                let removed = store
                    .set(&access, pin.target.clone(), false, || Ok(()))
                    .unwrap();
                store
                    .set(&access, target("other"), true, || Ok(()))
                    .unwrap();
                // Simulate reopening near the end of the persisted grace period.
                let dir = fs::read_dir(&root.0)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .path();
                let path = dir.join(format!("{}.json", pin.key));
                let mut disk: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                let deadline = UNIX_EPOCH.elapsed().unwrap().as_millis() as u64 + 750;
                disk["record"]["undo_until"] = deadline.into();
                fs::write(&path, serde_json::to_vec(&disk).unwrap()).unwrap();

                let (_access, rx) = watch::channel(Some(access.clone()));
                let (started, mut attempts) = mpsc::unbounded_channel();
                let fake: Transfer = Arc::new(move |_, job, _, live| {
                    assert_eq!(job.id, "other");
                    assert!(started.send(live).is_ok());
                    Box::pin(pending())
                });
                let (controller, mut view) =
                    start_with(rx, Arc::new(access.epoch.into()), open, fake);
                if !offline {
                    // Submit before the initial scan has projected the pending removal.
                    assert_eq!(
                        controller.set(&access, pin.target.clone(), true).await,
                        Err(CHANGED)
                    );
                    let retained = store.get(&access, &pin.key).unwrap().unwrap();
                    assert_eq!(retained.token, removed.token);
                    assert_eq!(retained.undo_until, Some(deadline));
                    assert_eq!(retained.committed, removed.committed);
                }
                let revision = view
                    .wait_for(|v| {
                        v.records
                            .get(&pin.key)
                            .is_some_and(|s| s.undo_token.is_some())
                    })
                    .await
                    .unwrap()
                    .revision;
                let unrelated = if offline { None } else { attempts.recv().await };
                view.wait_for(|v| {
                    v.revision > revision && v.records[&pin.key].undo_token.is_none()
                })
                .await
                .unwrap();
                assert!(!view.borrow().records[&pin.key].has_committed);
                assert!(
                    controller
                        .undo(&access, pin.target.clone(), removed.token.clone())
                        .await
                        .is_err()
                );
                let expired = store.get(&access, &pin.key).unwrap().unwrap();
                assert!(
                    !expired.wanted && expired.undo_until.is_none() && expired.committed.is_none()
                );
                assert_ne!(expired.token, removed.token);
                if let Some(live) = unrelated {
                    live().unwrap();
                    controller
                        .set(&access, pin.target.clone(), true)
                        .await
                        .unwrap();
                    assert!(
                        controller
                            .undo(&access, pin.target, removed.token)
                            .await
                            .is_err()
                    );
                    let new = store.get(&access, &pin.key).unwrap().unwrap();
                    assert!(new.wanted && new.committed.is_none());
                    live().unwrap();
                }
                assert!(attempts.try_recv().is_err());
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn persisted_intent_resumes_and_offline_or_unpin_drop_active_transfer() {
        let root = Fixture::new();
        timeout(Duration::from_secs(5), async {
            let api = Arc::new(Api::new(Origin::parse("https://music.invalid").unwrap()).unwrap());
            let online = Access {
                epoch: 7,
                session: api.test_session(),
                api,
                offline: false,
                personal: Default::default(),
            };
            let epoch = Arc::new(AtomicU64::new(online.epoch));
            let (access, rx) = watch::channel(Some(online.clone()));
            let path = root.0.clone();
            let open: Open = Arc::new(move |access| Store::open(&path, access));
            let store = open(&online).unwrap();
            let original = store
                .set(&online, target("original"), true, || Ok(()))
                .unwrap();
            let damaged = store
                .set(&online, target("damaged"), true, || Ok(()))
                .unwrap();
            let dir = fs::read_dir(&root.0)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            fs::write(dir.join(format!("{}.json", damaged.key)), b"{broken").unwrap();
            let (started, mut attempts) = mpsc::channel(4);
            let fake: Transfer = Arc::new(move |_, _, _, live| {
                let started = started.clone();
                Box::pin(async move {
                    let (done, dropped) = oneshot::channel();
                    let _notify = NotifyDrop(Some(done));
                    assert!(started.try_send((live, dropped)).is_ok());
                    pending().await
                })
            });
            let (controller, mut view) = start_with(rx, epoch.clone(), open, fake);
            let (first_live, first_dropped) = attempts.recv().await.unwrap();
            assert!(first_live().is_ok());
            assert!(view.borrow().records.contains_key(&original.key));
            assert!(!view.borrow().records.contains_key(&damaged.key));

            online.session.set_offline(true);
            let offline = Access {
                offline: true,
                ..online.clone()
            };
            access.send_replace(Some(offline.clone()));
            first_dropped.await.unwrap();
            assert!(first_live().is_err());
            assert_eq!(
                controller.set(&offline, target("other"), true).await,
                Err(OFFLINE)
            );
            // The caller's same-account online snapshot still admits local unpin.
            controller
                .set(&online, target("other"), false)
                .await
                .unwrap();
            assert!(matches!(
                attempts.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));

            online.session.set_offline(false);
            access.send_replace(Some(online.clone()));
            let (second_live, second_dropped) = attempts.recv().await.unwrap();
            assert!(second_live().is_ok());

            // Title changes must not prevent immediate cancellation by key.
            let renamed = Target {
                title: "Renamed".into(),
                ..original.target.clone()
            };
            let delayed_save = controller.set(&online, original.target.clone(), true);
            controller.set(&online, renamed, false).await.unwrap();
            assert_eq!(delayed_save.await, Err(CHANGED));
            second_dropped.await.unwrap();
            assert!(second_live().is_err());
            assert!(!view.borrow().records[&original.key].wanted);
            // Even a detached publisher that fails to observe cancellation
            // cannot replace the tombstone using its stale durable token.
            let membership = Membership {
                title: "Stale".into(),
                tracks: vec![],
                provenance: Some(Provenance {
                    revision: 7,
                    occurrence_ids: vec![],
                }),
            };
            assert_eq!(
                store
                    .publish(&online, &original, None, membership, || Ok(()))
                    .unwrap(),
                None,
            );
            let (good, unreadable) = store.scan(&online).unwrap();
            assert!(good.iter().all(|record| !record.wanted));
            assert_eq!(unreadable, [damaged.key]);

            let removed = store.get(&online, &original.key).unwrap().unwrap();
            assert!(removed.undoable() && removed.committed.is_none());
            let delayed = controller.set(&online, original.target.clone(), false);
            let undo = || controller.undo(&online, original.target.clone(), removed.token.clone());
            undo().await.unwrap();
            let (resumed_live, resumed_dropped) = attempts.recv().await.unwrap();
            assert_eq!(delayed.await, Err(CHANGED));
            assert!(undo().await.is_err());
            resumed_live().unwrap();
            controller
                .set(&online, original.target.clone(), false)
                .await
                .unwrap();
            resumed_dropped.await.unwrap();
            assert_eq!(resumed_live(), Err(STALE));
            assert!(undo().await.is_err());
            assert!(!view.borrow().records[&original.key].wanted);

            // Logout must fence existing work even before Access is published.
            controller
                .set(&online, target("logout"), true)
                .await
                .unwrap();
            let (third_live, third_dropped) = attempts.recv().await.unwrap();
            assert!(third_live().is_ok());
            epoch.fetch_add(1, Ordering::SeqCst);
            assert_eq!(third_live(), Err(STALE));
            assert_eq!(
                controller.set(&online, target("other"), false).await,
                Err(STALE)
            );
            access.send_replace(None);
            third_dropped.await.unwrap();
            view.wait_for(|latest| latest.epoch.is_none() && latest.records.is_empty())
                .await
                .unwrap();
        })
        .await
        .unwrap();
    }
}
