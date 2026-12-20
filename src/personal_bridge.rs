//! Account/transport generation fence between the engine and the desktop actor.
//! A watch notification is only a wakeup: the bounded reducer applies every
//! socket frame before readers see it, including frames coalesced by the watch.
use crate::{
    api::library::{PlaylistKind, PlaylistSummary, RuleDefinition},
    desk::Access,
    personal::{AcceptedPlaylist, PersonalCommand, PersonalUpdate, Replica},
    personal_cache::{self, Cache, FRESHNESS},
    playlist_pin_store::PUBLICATION_GATE,
    quick_add::{self, BulkEnd, BulkTicket, BulkWrite, QuickAdd, Ticket},
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

#[derive(Clone, Debug)]
pub struct Mutation {
    pub command: PersonalCommand,
    pub effect: Effect,
}

#[derive(Clone, Debug)]
pub enum Effect {
    Create {
        name: String,
        description: String,
        kind: PlaylistKind,
        has_track: bool,
    },
    Rename {
        id: String,
        name: String,
        description: String,
        revision: u64,
    },
    Delete {
        id: String,
    },
    Rules {
        id: String,
        definition: RuleDefinition,
        revision: u64,
    },
    Add {
        id: String,
        track_id: String,
        revision: u64,
        visit: bool,
    },
    Remove {
        id: String,
        entry_id: String,
        revision: u64,
    },
    Move {
        id: String,
        entry_id: String,
        after: String,
        revision: u64,
    },
    ClearHistory,
}

#[derive(Clone, Copy, Debug)]
pub struct PersonalGap;
impl std::fmt::Display for PersonalGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Account library needs a fresh snapshot")
    }
}
impl std::error::Error for PersonalGap {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Link {
    Disconnected,
    Waiting,
    Ready,
    Gap,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Status {
    pub epoch: u64,
    pub generation: u64,
    pub link: Link,
    pub refused: u64,
    pub interruption: u64,
    /// Changes only when a validated playlist part advances the scoped pull.
    pub playlist_progress: u64,
    /// Changes when the watched route or authoritative playlist detail changes.
    pub playlist_detail: u64,
    sequence: u64,
}

#[derive(Default)]
struct Observation {
    sequence: u64,
    playlist: Option<PlaylistSummary>,
    created: bool,
    deleted: Option<String>,
    added_track: Option<String>,
    removed: Option<String>,
    moved: Option<String>,
    after: Option<String>,
    emptied_recent: bool,
}

struct CacheBinding {
    scope: personal_cache::Scope,
    session: crate::api::Session,
    current_epoch: Arc<AtomicU64>,
    mode: Option<u64>,
    writer: personal_cache::Writer,
}

impl CacheBinding {
    fn local(&self, epoch: u64) -> bool {
        self.current_epoch.load(Ordering::SeqCst) == epoch && self.session.can_access_local()
    }

    fn network(&self, epoch: u64) -> bool {
        self.local(epoch)
            && !self.session.is_expired()
            && self.mode == Some(*self.session.network_changes().borrow())
            && !self.session.is_offline()
    }
}

struct Attempt {
    count: u8,
    until: Instant,
}
impl Attempt {
    fn start(&mut self, tick: Instant) {
        self.count = if self.count >= 3 { 1 } else { self.count + 1 };
        self.extend(tick);
    }
    fn extend(&mut self, tick: Instant) {
        self.until = tick
            + match self.count {
                1 => Duration::from_secs(10),
                2 => Duration::from_secs(20),
                _ => FRESHNESS,
            };
    }
}

struct State {
    status: Status,
    detail_attempts: HashMap<String, Attempt>,
    account_attempt: Option<Attempt>,
    detail_visible: bool,
    cache: Cache,
    // Dropped with this account epoch. Row authority and artwork have separate clocks.
    artwork: watch::Sender<HashMap<String, u64>>,
    history_revision: u64,
    snapshot_serial: u64,
    cache_binding: Option<CacheBinding>,
    replica: Replica,
    quick: QuickAdd,
    observations: VecDeque<Observation>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            status: Status {
                epoch: 0,
                generation: 0,
                link: Link::Disconnected,
                refused: 0,
                interruption: 0,
                playlist_progress: 0,
                playlist_detail: 0,
                sequence: 0,
            },
            cache: Cache::default(),
            artwork: watch::Sender::new(HashMap::new()),
            history_revision: 0,
            snapshot_serial: 0,
            cache_binding: None,
            detail_attempts: HashMap::new(),
            account_attempt: None,
            detail_visible: false,
            replica: Replica::default(),
            quick: QuickAdd::default(),
            observations: VecDeque::new(),
        }
    }
}
impl State {
    fn publish_artwork(&self) {
        let revisions = self
            .cache
            .snapshot
            .iter()
            .flat_map(|s| &s.playlists)
            .filter(|p| p.artwork_revision != 0)
            .map(|p| (p.id.clone(), p.artwork_revision))
            .collect::<HashMap<_, _>>();
        self.artwork.send_if_modified(|old| {
            if *old == revisions {
                return false;
            }
            *old = revisions;
            true
        });
    }

    fn history_access(&self, access: &Access, mode: u64) -> bool {
        !access.offline
            && mode & 1 == 0
            && self.status.epoch == access.epoch
            && self.cache_binding.as_ref().is_some_and(|binding| {
                binding.local(access.epoch)
                    && binding.session.same_grant(&access.session)
                    && !binding.session.is_expired()
                    && *binding.session.network_changes().borrow() == mode
            })
    }

    fn scoped(&self, epoch: u64, generation: u64) -> bool {
        self.status.epoch == epoch && self.status.generation == generation
    }

    fn watch(&mut self, id: Option<String>) -> (bool, Option<PersonalCommand>) {
        let before = self.replica.watched_playlist().map(str::to_owned);
        let tick = Instant::now();
        if let Some(id) = id.as_ref().filter(|id| before.as_ref() != Some(id))
            && self
                .detail_attempts
                .get(id)
                .is_some_and(|attempt| tick >= attempt.until)
        {
            self.replica.retire_background(id);
        }
        if self.cache_binding.is_some()
            && !self.quick.searching()
            && let Some(detail) = id.as_ref().and_then(|id| self.cache.details.get(id))
        {
            self.replica.seed_detail(detail.playlist.clone());
        }
        let command = if self.cache_binding.is_some() {
            self.replica.watch_shared(id)
        } else {
            self.replica.watch(id)
        };
        let command = self.prepare_detail(command, personal_cache::now_ms(), tick);
        let changed = before.as_deref() != self.replica.watched_playlist();
        if changed {
            self.status.playlist_detail = self.status.playlist_detail.wrapping_add(1);
        }
        (changed, command)
    }

    fn prepare_detail(
        &mut self,
        command: Option<PersonalCommand>,
        now: u64,
        tick: Instant,
    ) -> Option<PersonalCommand> {
        if self.cache_binding.is_none() || self.quick.searching() {
            return command;
        }
        let Some(PersonalCommand::SyncPlaylist {
            playlist_id,
            offset: 0,
            ..
        }) = &command
        else {
            return command;
        };
        if !self.replica.needs_rules_basis(playlist_id)
            && self
                .cache
                .details
                .get(playlist_id)
                .is_some_and(|d| d.fresh(now, FRESHNESS))
        {
            self.replica.defer_detail();
            return None;
        }
        let attempt = self
            .detail_attempts
            .entry(playlist_id.clone())
            .or_insert(Attempt {
                count: 0,
                until: tick,
            });
        if tick < attempt.until {
            self.replica.defer_detail();
            return None;
        }
        attempt.start(tick);
        self.replica.read_full_detail()
    }

    fn retire_cache(&mut self) {
        if let Some(binding) = self.cache_binding.take() {
            binding.writer.retire();
        }
        self.cache = Cache::default();
    }

    fn quick_watch(&mut self) -> (bool, Option<PersonalCommand>) {
        let id = self.quick.watched().map(str::to_owned);
        self.watch(id)
    }

    fn quick_read(&mut self, command: Option<&PersonalCommand>, progressed: bool, now: Instant) {
        let complete = self.replica.playlist().is_some_and(|p| !p.stale);
        self.quick.on_read(command, complete, progressed, now);
    }

    fn quick_tick(&mut self, now: Instant) {
        if self.quick.tick(now) {
            self.quick_watch();
        }
    }

    fn expire_quick_read(&mut self, now: Instant) {
        if self.quick.retire_expired_read(now) {
            self.quick_watch();
        }
    }

    fn run_quick_timer(&mut self, now: Instant) -> Option<PersonalCommand> {
        self.quick_tick(now);
        if self.status.link == Link::Ready && self.quick.take_probe_due(now) {
            self.replica.probe_playlist()
        } else {
            None
        }
    }

    fn interrupt(&mut self) {
        self.replica.disconnected();
        self.quick.interrupted();
        if self.quick.searching() {
            self.quick_watch();
        }
    }

    fn accepts_playlist_sync(
        &self,
        epoch: u64,
        generation: u64,
        command: &PersonalCommand,
    ) -> bool {
        self.scoped(epoch, generation)
            && self.status.link == Link::Ready
            && self.replica.accepts_sync(command)
    }

    fn download_basis(&self, epoch: u64, id: &str) -> Option<&crate::personal::Playlist> {
        if self.status.epoch != epoch
            || self.status.link != Link::Ready
            || !self.cache_binding.as_ref()?.network(epoch)
            || !self.replica.can_play_shared_playlist(id)
        {
            return None;
        }
        let detail = &self.cache.details.get(id)?.playlist;
        let live = self.replica.current_detail(id)?;
        (!detail.stale && live.summary == detail.summary && live.rows == detail.rows)
            .then_some(detail)
    }

    fn quick_candidate(&self, id: &str) -> Option<&PlaylistSummary> {
        if self.status.link != Link::Ready {
            return None;
        }
        self.replica
            .snapshot()?
            .playlists
            .iter()
            .find(|p| p.id == id)
            .filter(|p| quick_add::editable(p))
    }
}

#[derive(Clone)]
pub struct PersonalAccess {
    state: Arc<Mutex<State>>,
    changed: watch::Sender<u64>,
    // The installation's existing output identity, not an account capability.
    bulk_device: Arc<Mutex<Option<BulkDevice>>>,
}

#[derive(Clone)]
pub(crate) struct BulkDevice {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) link: watch::Receiver<crate::socket::Link>,
    pub(crate) order: crate::socket::BulkOrder,
}

impl Default for PersonalAccess {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            changed: watch::channel(0).0,
            bulk_device: Arc::default(),
        }
    }
}
impl PersonalAccess {
    pub(crate) fn account_fence(&self, epoch: u64) -> Option<(Arc<AtomicU64>, u64)> {
        let state = self.state.lock().expect("personal state");
        let binding = state.cache_binding.as_ref()?;
        (state.status.epoch == epoch).then(|| (binding.current_epoch.clone(), epoch))
    }

    pub(crate) fn artwork(&self, epoch: u64) -> Option<watch::Receiver<HashMap<String, u64>>> {
        let state = self.state.lock().expect("personal state");
        (state.status.epoch == epoch).then(|| state.artwork.subscribe())
    }

    pub(crate) fn cached_page(
        &self,
        epoch: u64,
        route: &crate::pages::Route,
    ) -> Option<crate::pages::Page> {
        let state = self.state.lock().expect("personal state");
        if state.status.epoch != epoch || !state.cache_binding.as_ref()?.local(epoch) {
            return None;
        }
        state.cache.projection(route)
    }

    pub(crate) fn admits_playlist_play(&self, observed: Status, id: &str, revision: u64) -> bool {
        self.read(|now, replica| {
            now.epoch == observed.epoch
                && now.generation == observed.generation
                && now.interruption == observed.interruption
                && now.link == Link::Ready
                && replica.current_detail(id).is_some_and(|detail| {
                    detail.summary.revision == revision && detail.summary.capabilities.play
                })
        })
    }

    pub(crate) fn can_play_shared_playlist(&self, epoch: u64, id: &str) -> bool {
        let state = self.state.lock().expect("personal state");
        state.status.epoch == epoch
            && state.status.link == Link::Ready
            && state
                .cache_binding
                .as_ref()
                .is_none_or(|binding| binding.network(epoch))
            && state.replica.can_play_shared_playlist(id)
    }

    pub(crate) fn can_download_playlist(&self, epoch: u64, id: &str) -> bool {
        let state = self.state.lock().expect("personal state");
        state.download_basis(epoch, id).is_some()
    }

    pub(crate) fn can_download_playlist_row(
        &self,
        epoch: u64,
        id: &str,
        occurrence: &str,
        track: &str,
    ) -> bool {
        let state = self.state.lock().expect("personal state");
        state.download_basis(epoch, id).is_some_and(|p| {
            p.rows
                .iter()
                .any(|row| row.id == occurrence && row.track.id == track && row.track.has_audio)
        })
    }

    pub(crate) async fn save_playlist_details(&self, epoch: u64, id: &str) -> bool {
        let (writer, mut basis, generation) = {
            let state = self.state.lock().expect("personal state");
            let Some(basis) = state.download_basis(epoch, id) else {
                return false;
            };
            (
                state.cache_binding.as_ref().unwrap().writer.clone(),
                basis.clone(),
                state.status.generation,
            )
        };
        if !tokio::time::timeout(Duration::from_secs(3), writer.flush())
            .await
            .unwrap_or(false)
        {
            return false;
        }
        let state = self.state.lock().expect("personal state");
        state.status.generation == generation
            && state.download_basis(epoch, id).is_some_and(|current| {
                // A cover can change while the durable membership write is flushing.
                basis.summary.artwork_revision = current.summary.artwork_revision;
                current == &basis
            })
    }

    /// Capture the three retained play windows together. Parse timestamps and
    /// group events outside the reducer lock, including in Work offline.
    pub(crate) fn history_plays(&self, access: &Access) -> Option<HistoryPlays> {
        let state = self.state.lock().expect("personal state");
        let binding = state.cache_binding.as_ref()?;
        if state.status.epoch != access.epoch
            || !binding.local(access.epoch)
            || !binding.session.same_grant(&access.session)
        {
            return None;
        }
        Some(HistoryPlays {
            version: *self.changed.borrow(),
            live: !access.offline
                && state.status.link == Link::Ready
                && binding.network(access.epoch),
            snapshot: state.cache.snapshot.clone(),
            recent: state.cache.history_recent.items.clone(),
            local: state.cache.local_recent.clone(),
            local_omitted_at: state.cache.local_omitted_at,
        })
    }

    /// Observe the same known-clear marker as Recent, including Work offline.
    /// No new socket fields or durable Top data are needed.
    pub(crate) fn history_calendar_stamp(
        &self,
        access: &Access,
        mode: u64,
    ) -> Option<(Option<String>, Option<u64>)> {
        let state = self.state.lock().expect("personal state");
        (state.status.epoch == access.epoch
            && state.cache_binding.as_ref().is_some_and(|binding| {
                binding.local(access.epoch) && binding.session.same_grant(&access.session)
            }))
        .then(|| {
            (
                state.cache.history_recent.clear.clone(),
                state
                    .history_access(access, mode)
                    .then_some(state.history_revision),
            )
        })
    }

    pub(crate) fn history_stamp(
        &self,
        access: &Access,
        mode: u64,
    ) -> Option<(u64, Option<String>)> {
        let state = self.state.lock().expect("personal state");
        state.history_access(access, mode).then(|| {
            (
                state.history_revision,
                state.cache.history_recent.clear.clone(),
            )
        })
    }

    pub(crate) fn publish_history(
        &self,
        access: &Access,
        mode: u64,
        clear: Option<&str>,
        items: Vec<crate::api::library::HistoryEntry>,
    ) {
        let _publication = PUBLICATION_GATE.lock().unwrap();
        let mut state = self.state.lock().expect("personal state");
        if !state.history_access(access, mode)
            || state.cache.history_recent.clear.as_deref() != clear
            || !state.cache.accept_history_recent(items)
        {
            return;
        }
        state
            .cache_binding
            .as_ref()
            .unwrap()
            .writer
            .publish(&state.cache);
        self.signal();
    }

    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }
    pub(crate) fn read<R>(&self, read: impl FnOnce(Status, &Replica) -> R) -> R {
        let state = self.state.lock().expect("personal state");
        read(state.status, &state.replica)
    }
    pub(crate) fn watch_playlist(
        &self,
        epoch: u64,
        id: Option<String>,
    ) -> Option<(u64, PersonalCommand)> {
        let mut state = self.state.lock().expect("personal state");
        if state.status.epoch != epoch {
            return None;
        }
        state.detail_visible = id.is_some();
        let (changed, command) = state.watch(id);
        if changed {
            self.signal();
        }
        if state.status.link != Link::Ready {
            return None;
        }
        Some((state.status.generation, command?))
    }

    /// A single owner of the scoped pull: Search temporarily watches the quick
    /// target, while the actual detail route owns it everywhere else.
    pub(crate) fn quick_watch(
        &self,
        epoch: u64,
        searching: bool,
        detail: Option<String>,
    ) -> Option<(u64, PersonalCommand)> {
        let mut state = self.state.lock().expect("personal state");
        if state.status.epoch != epoch {
            return None;
        }
        let mode_changed = state.quick.searching() != searching;
        state.quick.set_searching(searching);
        state.detail_visible = detail.is_some();
        let (watch_changed, command) = if searching {
            state.quick_watch()
        } else if !mode_changed
            && detail.is_none()
            && state.cache_binding.is_some()
            && state.replica.pending_sync().is_some()
        {
            // Leaving for a list/history does not retire the shared read. A
            // revisit can consume that same part set, with or without rows yet.
            (false, None)
        } else {
            state.watch(detail)
        };
        if searching && mode_changed && command.is_none() {
            // Detail -> Search can inherit the exact in-progress pull.
            let inherited = state.replica.pending_sync().cloned();
            state.quick_read(inherited.as_ref(), false, Instant::now());
        } else {
            state.quick_read(command.as_ref(), false, Instant::now());
        }
        if mode_changed || watch_changed {
            self.signal();
        }
        Some((state.status.generation, command?))
    }

    pub(crate) fn quick_targets(&self, epoch: u64) -> Vec<PlaylistSummary> {
        let state = self.state.lock().expect("personal state");
        if state.status.epoch != epoch || state.status.link != Link::Ready {
            return Vec::new();
        }
        state
            .replica
            .snapshot()
            .into_iter()
            .flat_map(|s| &s.playlists)
            .filter(|p| quick_add::editable(p))
            .cloned()
            .collect()
    }

    pub(crate) fn quick_select(
        &self,
        epoch: u64,
        id: Option<&str>,
    ) -> Option<(u64, PersonalCommand)> {
        let mut state = self.state.lock().expect("personal state");
        if state.status.epoch != epoch || state.quick.selected() == id {
            return None;
        }
        let target = match id {
            Some(id) => Some(state.quick_candidate(id)?.clone()),
            None => None,
        };
        state.quick.select(target);
        let command = if state.quick.searching() {
            state.quick_watch().1
        } else {
            None
        };
        state.quick_read(command.as_ref(), false, Instant::now());
        self.signal();
        Some((state.status.generation, command?))
    }

    pub(crate) fn quick_view<R>(
        &self,
        epoch: u64,
        read: impl FnOnce(quick_add::View<'_>) -> R,
    ) -> R {
        let state = self.state.lock().expect("personal state");
        read(
            state
                .quick
                .view(state.status.epoch == epoch, &state.replica, state.status),
        )
    }

    pub(crate) fn quick_bulk_device(&self) -> Option<BulkDevice> {
        self.bulk_device
            .lock()
            .expect("bulk device identity")
            .clone()
    }

    pub(crate) fn quick_skip(&self, epoch: u64, skip: bool) {
        let mut state = self.state.lock().expect("personal state");
        if state.status.epoch == epoch {
            state.quick.bulk_skip(skip);
            self.signal();
        }
    }

    pub(crate) fn quick_abort_bulk(&self, epoch: u64) {
        let mut state = self.state.lock().expect("personal state");
        if state.status.epoch == epoch && state.quick.abort_bulk(BulkEnd::Cancelled) {
            self.signal();
        }
    }

    pub(crate) fn quick_abort_bulk_scoped(&self, epoch: u64, mode: u64, scope: &str) {
        let mut state = self.state.lock().expect("personal state");
        if state.status.epoch == epoch
            && state
                .quick
                .view(true, &state.replica, state.status)
                .bulk_scope(mode)
                == scope
            && state.quick.abort_bulk(BulkEnd::Cancelled)
        {
            self.signal();
        }
    }

    pub(crate) fn quick_begin_bulk(
        &self,
        epoch: u64,
        mode: u64,
        scope: &str,
        target: &str,
        kind: &str,
        source: &str,
    ) -> Option<BulkTicket> {
        let mut state = self.state.lock().expect("personal state");
        let State {
            quick,
            replica,
            status,
            ..
        } = &mut *state;
        if status.epoch != epoch || quick.view(true, replica, *status).bulk_scope(mode) != scope {
            return None;
        }
        let ticket = quick.begin_bulk(*status, replica, mode, target, kind, source)?;
        self.signal();
        Some(ticket)
    }

    pub(crate) fn quick_bulk_current(&self, ticket: &BulkTicket) -> bool {
        let state = self.state.lock().expect("personal state");
        state.quick.bulk_current(state.status, ticket)
    }

    pub(crate) fn quick_bulk_revision(&self, ticket: &BulkTicket) -> Option<u64> {
        let state = self.state.lock().expect("personal state");
        state
            .quick
            .bulk_revision(state.status, &state.replica, ticket)
    }

    #[cfg(test)]
    pub(crate) fn quick_bulk_send(
        &self,
        ticket: &BulkTicket,
        track: &str,
        start: impl FnOnce() -> bool,
    ) -> BulkWrite {
        self.quick_bulk_send_ordered(ticket, track, None, &AtomicU64::new(ticket.epoch), start)
    }

    pub(crate) fn quick_bulk_send_ordered(
        &self,
        ticket: &BulkTicket,
        track: &str,
        primary: Option<&BulkDevice>,
        current_epoch: &AtomicU64,
        start: impl FnOnce() -> bool,
    ) -> BulkWrite {
        // Actual writes call this while holding PUBLICATION_GATE, just as
        // individual quick adds do. Do not wait for Engine to retire Access.
        if current_epoch.load(Ordering::SeqCst) != ticket.epoch {
            return BulkWrite::Stop;
        }
        let mut state = self.state.lock().expect("personal state");
        let State {
            quick,
            replica,
            status,
            ..
        } = &mut *state;
        let outcome = if let Some(primary) = primary {
            // Follow the ordinary personal order-admission lock ordering.
            // The actual write guard additionally owns PUBLICATION_GATE.
            primary
                .order
                .when_applied(|| {
                    let link = primary.link.borrow();
                    if *link != crate::socket::Link::Connected(ticket.generation) {
                        return BulkWrite::Stop;
                    }
                    quick.bulk_start(*status, replica, ticket, track, start)
                })
                .unwrap_or(BulkWrite::Wait)
        } else {
            quick.bulk_start(*status, replica, ticket, track, start)
        };
        if outcome == BulkWrite::Started {
            self.signal();
        }
        outcome
    }

    pub(crate) fn quick_bulk_ack(&self, ticket: &BulkTicket, revision: u64) -> bool {
        let mut state = self.state.lock().expect("personal state");
        let ok = state.quick.bulk_ack(ticket, revision);
        if ok {
            self.signal();
        }
        ok
    }

    pub(crate) fn quick_bulk_checkpoint(&self, ticket: &BulkTicket) {
        let mut state = self.state.lock().expect("personal state");
        let State {
            quick,
            replica,
            status,
            ..
        } = &mut *state;
        quick.bulk_checkpoint(*status, replica, ticket);
        self.signal();
    }

    pub(crate) fn quick_finish_bulk(&self, ticket: &BulkTicket, end: BulkEnd) {
        let mut state = self.state.lock().expect("personal state");
        state.quick.finish_bulk(ticket, end);
        self.signal();
    }

    #[cfg(test)]
    pub(crate) fn quick_stage(
        &self,
        epoch: u64,
        mode_stamp: u64,
        expected_target: &str,
        track_id: &str,
    ) -> Option<Ticket> {
        let scope = self.quick_view(epoch, |view| view.scope(mode_stamp));
        self.quick_stage_scoped(epoch, mode_stamp, &scope, expected_target, track_id)
    }

    pub(crate) fn quick_stage_scoped(
        &self,
        epoch: u64,
        mode_stamp: u64,
        expected_scope: &str,
        expected_target: &str,
        track_id: &str,
    ) -> Option<Ticket> {
        let mut state = self.state.lock().expect("personal state");
        let State {
            quick,
            replica,
            status,
            ..
        } = &mut *state;
        if status.epoch != epoch
            || quick.view(true, replica, *status).scope(mode_stamp) != expected_scope
        {
            return None;
        }
        let ticket = quick.stage(
            *status,
            replica,
            mode_stamp,
            expected_target,
            track_id,
            Instant::now(),
        );
        self.signal();
        ticket
    }

    pub(crate) fn quick_cancel(&self, ticket: &Ticket) {
        let mut state = self.state.lock().expect("personal state");
        if state.quick.cancel(ticket) {
            self.signal();
        }
    }

    pub(crate) fn quick_tick(&self, epoch: u64) -> Option<(u64, PersonalCommand)> {
        let mut state = self.state.lock().expect("personal state");
        if state.status.epoch != epoch {
            return None;
        }
        let command = state.run_quick_timer(Instant::now());
        self.signal();
        Some((state.status.generation, command?))
    }

    pub(crate) fn inspect_playlist_sync<R>(
        &self,
        epoch: u64,
        generation: u64,
        command: &PersonalCommand,
        check: impl FnOnce(bool) -> R,
    ) -> Option<R> {
        let state = self.state.lock().expect("personal state");
        state
            .accepts_playlist_sync(epoch, generation, command)
            .then(|| check(state.quick.searching() || state.replica.is_catchup_sync()))
    }

    #[cfg(test)]
    pub(crate) fn start_playlist_sync(
        &self,
        epoch: u64,
        generation: u64,
        command: &PersonalCommand,
        start: impl FnOnce() -> bool,
    ) -> bool {
        self.start_playlist_sync_after(epoch, generation, command, 0, start)
    }

    pub(crate) fn start_playlist_sync_after(
        &self,
        epoch: u64,
        generation: u64,
        command: &PersonalCommand,
        after: u64,
        start: impl FnOnce() -> bool,
    ) -> bool {
        let mut state = self.state.lock().expect("personal state");
        if !state.accepts_playlist_sync(epoch, generation, command) || !start() {
            return false;
        }
        state.replica.started_sync(command, after);
        if matches!(command, PersonalCommand::SyncPlaylist { playlist_id, .. }
            if state.replica.watched_playlist() == Some(playlist_id))
            && state.replica.playlist().is_none_or(|p| p.stale)
        {
            state.quick.started_read(generation, command);
        }
        true
    }

    // Socket writer calls this immediately before committing the local send.
    // No async wait inside this guard; a successful start is still uncertain.
    pub(crate) fn start_quick_add(&self, ticket: &Ticket, start: impl FnOnce() -> bool) -> bool {
        let mut state = self.state.lock().expect("personal state");
        let State {
            quick,
            replica,
            status,
            ..
        } = &mut *state;
        let started = quick.start(*status, replica, ticket, Instant::now(), start);
        self.signal();
        started
    }

    pub(crate) fn refresh_playlist(&self, epoch: u64) -> Option<(u64, PersonalCommand)> {
        let mut state = self.state.lock().expect("personal state");
        if state.status.epoch != epoch || state.status.link != Link::Ready {
            return None;
        }
        Some((state.status.generation, state.replica.refresh_playlist()?))
    }

    pub(crate) fn browse_view(
        &self,
        epoch: u64,
        route: &crate::pages::Route,
        pending: Option<(Status, &Effect)>,
    ) -> BrowseView {
        let state = self.state.lock().expect("personal state");
        let current = state.status.epoch == epoch;
        let live_page = current
            .then(|| crate::pages::personal_projection(route, &state.replica))
            .flatten();
        let cached_page = state
            .cache_binding
            .as_ref()
            .filter(|b| current && b.local(epoch))
            .and_then(|_| state.cache.projection(route));
        let detail_live = match route {
            crate::pages::Route::Playlist(id) => state.replica.current_detail(id).is_some(),
            _ => false,
        };
        let detail_nonready = matches!(route, crate::pages::Route::Playlist(id)
            if state.replica.live_summary(id).is_some_and(|p| !p.evaluation_ready()));
        let live = live_page.is_some();
        let mut page = cached_page.or(live_page);
        if let Some(page) = &mut page {
            if let crate::pages::Route::Playlist(id) = route
                && page
                    .playlist
                    .as_ref()
                    .is_some_and(|p| p.kind == PlaylistKind::Derived)
            {
                // This view is used by the editor. A retained definition is
                // not a live witness, even if the last-good rows are visible.
                let basis = state.replica.editable_rules(id).filter(|basis| {
                    current
                        && state.status.link == Link::Ready
                        && page
                            .playlist
                            .as_ref()
                            .is_some_and(|p| p.revision == basis.revision)
                        && state
                            .cache_binding
                            .as_ref()
                            .is_none_or(|b| b.network(epoch))
                });
                page.definition = basis.map(|basis| basis.definition.clone());
                page.live_rules = basis.is_some();
            }
            if matches!(route, crate::pages::Route::Playlist(id)
                if page.playlist.as_ref().is_some_and(|p| p.kind == PlaylistKind::Derived)
                    && !state.replica.can_play_shared_playlist(id))
            {
                crate::pages::withhold_shared_playlist_actions(page);
            }
            if matches!(route, crate::pages::Route::Playlists) {
                for row in &mut page.rows {
                    if let Some(meta) = row
                        .playlist
                        .as_mut()
                        .filter(|p| p.kind == PlaylistKind::Derived)
                        && !state.replica.can_play_shared_playlist(&meta.id)
                    {
                        // Keep the summary capability for requesting a fresh detail
                        // from the sidebar. Only that live detail can authorize the save.
                        meta.capabilities.copy_to_manual = false;
                        row.playable = false;
                        row.playback = None;
                    }
                }
            }
        }
        let confirmed = pending.and_then(|(before, effect)| {
            if matches!(effect, Effect::Move { .. } | Effect::Remove { .. }) && !detail_live {
                return None;
            }
            Self::observed_in(&state, before, effect)
        });
        let snapshot = state
            .cache
            .snapshot
            .as_deref()
            .filter(|_| current && state.cache_binding.as_ref().is_none_or(|b| b.local(epoch)));
        BrowseView {
            status: state.status,
            layout: snapshot.map(|s| s.layout.clone()).unwrap_or_default(),
            playlist_played_at: snapshot
                .map(|s| s.playlist_played_at.clone())
                .unwrap_or_default(),
            snapshot_serial: state.snapshot_serial,
            live,
            detail_live,
            detail_nonready,
            page,
            confirmed,
            unavailable: matches!(route, crate::pages::Route::Playlist(_))
                && state.replica.playlist_unavailable(),
        }
    }

    #[cfg(test)]
    pub(crate) fn observed(
        &self,
        before: Status,
        effect: &Effect,
    ) -> Option<Option<crate::pages::Route>> {
        Self::observed_in(&self.state.lock().expect("personal state"), before, effect)
    }

    /// Return evidence of matching server state, never a command receipt. A
    /// concurrent client can produce the same change; do not attribute it here.
    fn observed_in(
        state: &State,
        before: Status,
        effect: &Effect,
    ) -> Option<Option<crate::pages::Route>> {
        use crate::pages::Route;
        if !state.scoped(before.epoch, before.generation)
            || state.status.link != Link::Ready
            || state.status.refused != before.refused
            || state.status.interruption != before.interruption
        {
            return None;
        }
        let changes = state
            .observations
            .iter()
            .filter(|change| change.sequence > before.sequence);
        for change in changes {
            let p = change.playlist.as_ref();
            let matches_id =
                |id: &str, revision: u64| p.is_some_and(|p| p.id == id && p.revision > revision);
            match effect {
                Effect::Create {
                    name,
                    description,
                    kind,
                    has_track,
                } if change.created => {
                    if let Some(p) = p.filter(|p| {
                        p.name == *name
                            && p.description == *description
                            && p.kind == *kind
                            && (!has_track || p.track_count == Some(1))
                    }) {
                        return Some(Some(Route::Playlist(p.id.clone())));
                    }
                }
                Effect::Rename {
                    id,
                    name,
                    description,
                    revision,
                } if matches_id(id, *revision)
                    && p.is_some_and(|p| p.name == *name && p.description == *description) =>
                {
                    return Some(None);
                }
                Effect::Delete { id } if change.deleted.as_ref() == Some(id) => {
                    return Some(Some(Route::History));
                }
                Effect::Rules {
                    id,
                    definition,
                    revision,
                } if matches_id(id, *revision) => {
                    if state.replica.editable_rules(id).is_some_and(|basis| {
                        basis.revision > *revision && &basis.definition == definition
                    }) {
                        return Some(None);
                    }
                }
                Effect::Add {
                    id,
                    track_id,
                    revision,
                    visit,
                } if matches_id(id, *revision) && change.added_track.as_ref() == Some(track_id) => {
                    return Some(visit.then(|| Route::Playlist(id.clone())));
                }
                Effect::Remove {
                    id,
                    entry_id,
                    revision,
                } if matches_id(id, *revision) && change.removed.as_ref() == Some(entry_id) => {
                    return Some(None);
                }
                Effect::Move {
                    id,
                    entry_id,
                    after,
                    revision,
                } if matches_id(id, *revision)
                    && change.moved.as_ref() == Some(entry_id)
                    && change.after.as_deref().unwrap_or_default() == after =>
                {
                    return Some(None);
                }
                Effect::ClearHistory if change.emptied_recent => return Some(None),
                _ => {}
            }
        }
        None
    }
    fn signal(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }
}

#[derive(Default)]
pub(crate) struct HistoryPlays {
    pub version: u64,
    pub live: bool,
    pub snapshot: Option<Arc<crate::personal::Snapshot>>,
    pub recent: Option<Arc<Vec<crate::api::library::HistoryEntry>>>,
    pub local: Arc<Vec<crate::api::library::HistoryEntry>>,
    pub local_omitted_at: Option<i64>,
}

pub(crate) struct BrowseView {
    pub status: Status,
    pub layout: crate::personal::PlaylistLayout,
    pub playlist_played_at: HashMap<String, u64>,
    /// A full snapshot can answer a refused CAS without changing the layout.
    pub snapshot_serial: u64,
    pub page: Option<crate::pages::Page>,
    pub live: bool,
    pub detail_live: bool,
    pub detail_nonready: bool,
    pub unavailable: bool,
    pub confirmed: Option<Option<crate::pages::Route>>,
}

#[derive(Default)]
pub struct PersonalHub(PersonalAccess);
impl PersonalHub {
    pub(crate) fn set_bulk_device(&self, identity: BulkDevice) {
        *self.0.bulk_device.lock().expect("bulk device identity") = Some(identity);
    }

    pub fn access(&self) -> PersonalAccess {
        self.0.clone()
    }
    /// Load last-good disk projections before publishing Access or opening the
    /// account transport. A successful reconnect can rebind the same scope.
    pub(crate) fn bind_cache(&self, access: Option<&Access>, current_epoch: &Arc<AtomicU64>) {
        if let Some(access) = access {
            self.reset(access.epoch);
        }
        let admitted = access.zip(access.and_then(personal_cache::Scope::new));
        {
            let _publication = PUBLICATION_GATE.lock().unwrap();
            let mut state = self.0.state.lock().expect("personal state");
            if let Some((access, scope)) = &admitted {
                if access.epoch != state.status.epoch
                    || access.epoch != current_epoch.load(Ordering::SeqCst)
                {
                    return;
                }
                if let Some(binding) = state.cache_binding.as_mut().filter(|b| b.scope == *scope) {
                    binding.session = access.session.clone();
                    binding.writer.rebind(access.session.clone());
                    return;
                }
            }
            state.retire_cache();
        }
        let Some((access, scope)) = admitted else {
            return;
        };
        let cache = scope.load(); // No publication or reader lock across disk I/O.
        let _publication = PUBLICATION_GATE.lock().unwrap();
        let mut state = self.0.state.lock().expect("personal state");
        if access.epoch != state.status.epoch
            || access.epoch != current_epoch.load(Ordering::SeqCst)
            || !access.session.can_access_local()
            || state.cache_binding.is_some()
        {
            return;
        }
        state.cache = cache;
        state.publish_artwork();
        state.cache_binding = Some(CacheBinding {
            writer: personal_cache::Writer::start(
                scope.clone(),
                access.epoch,
                current_epoch.clone(),
                access.session.clone(),
            ),
            scope,
            session: access.session.clone(),
            current_epoch: current_epoch.clone(),
            mode: None,
        });
    }

    pub(crate) fn record_local(&self, epoch: u64, mut event: crate::api::library::HistoryEntry) {
        let _publication = PUBLICATION_GATE.lock().unwrap();
        let mut state = self.0.state.lock().expect("personal state");
        if state.status.epoch != epoch
            || !state.cache_binding.as_ref().is_some_and(|b| b.local(epoch))
        {
            return;
        }
        // Prefer complete catalog metadata where a saved projection has it.
        if let Some(track) = state
            .cache
            .details
            .values()
            .flat_map(|d| d.playlist.rows.iter())
            .find(|row| row.track.id == event.track.id)
            .map(|row| row.track.clone())
        {
            event.track = track;
        }
        if state.cache.record(event) {
            state.history_revision = state.history_revision.wrapping_add(1);
            state
                .cache_binding
                .as_ref()
                .unwrap()
                .writer
                .publish(&state.cache);
            self.0.signal();
        }
    }

    pub(crate) async fn flush_cache(&self) {
        let writer = self
            .0
            .state
            .lock()
            .expect("personal state")
            .cache_binding
            .as_ref()
            .map(|b| b.writer.clone());
        if let Some(writer) = writer
            && !writer.flush().await
        {
            eprintln!("The latest account library changes were not saved");
        }
    }

    pub fn reset(&self, epoch: u64) {
        let _publication = PUBLICATION_GATE.lock().unwrap();
        let mut state = self.0.state.lock().expect("personal state");
        if epoch > state.status.epoch {
            state.retire_cache();
            *state = State::default();
            state.status.epoch = epoch;
            self.0.signal();
        }
    }
    pub fn begin(&self, epoch: u64, generation: u64) {
        self.reset(epoch);
        let mut state = self.0.state.lock().expect("personal state");
        if state.status.epoch != epoch || generation < state.status.generation {
            return;
        }
        if state.status.generation == generation && state.status.link != Link::Disconnected {
            return;
        }
        state.status.generation = generation;
        state.status.link = Link::Waiting;
        state.detail_attempts.clear();
        state.account_attempt = None;
        if let Some(binding) = state.cache_binding.as_mut() {
            binding.mode = Some(*binding.session.network_changes().borrow());
        }
        state.interrupt();
        self.0.signal();
    }
    pub fn disconnect(&self, epoch: u64, generation: u64) {
        self.pause(epoch, generation, Link::Disconnected);
    }
    pub fn gap(&self, epoch: u64, generation: u64) {
        self.pause(epoch, generation, Link::Gap);
    }
    fn pause(&self, epoch: u64, generation: u64, link: Link) {
        let mut state = self.0.state.lock().expect("personal state");
        if state.scoped(epoch, generation)
            && state.status.link != link
            && !(state.status.link == Link::Disconnected && link == Link::Gap)
        {
            state.status.link = link;
            state.status.interruption = state.status.interruption.wrapping_add(1);
            state.interrupt();
            state.observations.clear();
            self.0.signal();
        }
    }
    #[cfg(test)]
    pub fn receive(
        &self,
        epoch: u64,
        generation: u64,
        update: PersonalUpdate,
    ) -> Result<Option<PersonalCommand>, PersonalGap> {
        self.receive_stamped(epoch, generation, update, Some(1))
    }

    pub(crate) fn receive_stamped(
        &self,
        epoch: u64,
        generation: u64,
        update: PersonalUpdate,
        ingress: Option<u64>,
    ) -> Result<Option<PersonalCommand>, PersonalGap> {
        // Same order as socket admission: publication → reducer. Only
        // accepted projections reach the disk worker.
        let _publication = PUBLICATION_GATE.lock().unwrap();
        let mut state = self.0.state.lock().expect("personal state");
        if !state.scoped(epoch, generation)
            || state.status.link == Link::Disconnected
            || state
                .cache_binding
                .as_ref()
                .is_some_and(|b| !b.network(epoch))
        {
            return Ok(None);
        }
        if update == PersonalUpdate::Unavailable {
            if state.status.link != Link::Unavailable {
                state.status.link = Link::Unavailable;
                state.status.interruption = state.status.interruption.wrapping_add(1);
                state.interrupt();
                state.observations.clear();
                state.detail_attempts.clear();
                state.account_attempt = None;
                self.0.signal();
            }
            return Ok(None);
        }
        let snapshot = matches!(&update, PersonalUpdate::Snapshot(_));
        let recent_delta =
            matches!(&update, PersonalUpdate::Change(change) if change.recent.is_some());
        if !snapshot && state.status.link == Link::Unavailable {
            return Ok(None); // A delta cannot restore personal authority.
        }
        let part = matches!(&update, PersonalUpdate::Part(_));
        let background = match &update {
            PersonalUpdate::Part(p) => state.replica.watched_playlist() != Some(&p.summary.id),
            PersonalUpdate::Missing { playlist_id } => {
                state.replica.watched_playlist() != Some(playlist_id)
            }
            _ => false,
        };
        // These clocks do not confirm a content write, advance a read deadline,
        // reseed cached rows or retire a live playback/reorder admission.
        let organization = matches!(&update, PersonalUpdate::Change(change)
            if change.layout.is_some() || change.playlist_played_at.is_some());
        let metadata_only = matches!(&update, PersonalUpdate::Change(change)
            if change.deleted.is_none() && change.recent.is_none()
                && (state.replica.artwork_only(change) || organization && change.playlist.is_none()));
        let now = Instant::now();
        if !metadata_only {
            state.expire_quick_read(now);
        }
        if !snapshot && state.status.link != Link::Ready {
            if matches!(update, PersonalUpdate::Missing { .. }) {
                return Ok(None); // There cannot be a current scoped read yet.
            }
            // A repair snapshot may be queued behind older in-flight updates.
            if state.status.link == Link::Gap {
                return Ok(None);
            }
            state.status.link = Link::Gap;
            state.status.interruption = state.status.interruption.wrapping_add(1);
            state.interrupt();
            self.0.signal();
            return Err(PersonalGap);
        }
        let final_part = match &update {
            PersonalUpdate::Part(part) if !part.more => {
                Some((part.summary.id.clone(), part.token.clone()))
            }
            _ => None,
        };
        let observation = if let PersonalUpdate::Change(change) = &update {
            let current = state.replica.snapshot();
            let entries = change.entries.as_ref();
            Some(Observation {
                sequence: state.status.sequence.wrapping_add(1),
                playlist: change.playlist.clone(),
                created: change.playlist.as_ref().is_some_and(|p| {
                    current.is_some_and(|s| !s.playlists.iter().any(|old| old.id == p.id))
                }),
                deleted: change.deleted.clone(),
                added_track: entries
                    .and_then(|e| e.added.as_ref())
                    .map(|r| r.track.id.clone()),
                removed: entries.and_then(|e| e.removed.clone()),
                moved: entries.and_then(|e| e.moved.clone()),
                after: entries.and_then(|e| e.after.clone()),
                emptied_recent: change
                    .recent
                    .as_ref()
                    .is_some_and(|e| !e.removed.is_empty() && e.inserted.is_empty())
                    && current.is_some_and(|s| {
                        change
                            .recent
                            .as_ref()
                            .is_some_and(|e| s.recent.len() == e.removed.len())
                    }),
            })
        } else {
            None
        };
        if !metadata_only
            && state.cache_binding.is_some()
            && let PersonalUpdate::Change(change) = &update
            && let Some(detail) = change
                .playlist
                .as_ref()
                .and_then(|p| state.cache.details.get(&p.id))
        {
            let playlist = detail.playlist.clone();
            state.replica.seed_detail(playlist);
        }
        // A summary update can supersede an individual part set. Release its
        // retry reservation only when that exact resource request was retired.
        let pending_before: Vec<_> = if snapshot {
            state
                .detail_attempts
                .keys()
                .filter_map(|id| Some((id.clone(), state.replica.pending_sync_for(id)?.clone())))
                .collect()
        } else {
            Vec::new()
        };
        let at = personal_cache::now_ms();
        let State {
            replica,
            quick,
            cache,
            ..
        } = &mut *state;
        let mut cache_changed = false;
        let mut deleted = None;
        let mut nonready = None;
        let received = replica.receive_observed(update, ingress, |event| {
            match event {
                AcceptedPlaylist::Deleted(id) => deleted = Some(id.to_owned()),
                AcceptedPlaylist::NotReady { summary, .. } => nonready = Some(summary.id.clone()),
                _ => (),
            }
            cache.accept(event, part.then_some(at));
            cache_changed = true;
            if metadata_only {
                return;
            }
            quick.observe(event);
            if part && let AcceptedPlaylist::Complete(playlist) = event {
                quick.validated_read(&playlist.summary.id);
            }
        });
        let result = match received {
            Ok(mut command) => {
                if snapshot || organization || deleted.is_some() {
                    cache.sync_organization(replica.snapshot().expect("accepted projection"));
                }
                if metadata_only {
                    if let Some(binding) = &state.cache_binding {
                        binding.writer.publish(&state.cache);
                    }
                    if cache_changed {
                        state.publish_artwork();
                    }
                    if organization {
                        self.0.signal();
                    }
                    return Ok(None);
                }
                quick.observe_scoped(replica);
                if snapshot {
                    for (id, previous) in pending_before {
                        if !state.replica.accepts_sync(&previous) {
                            state.detail_attempts.remove(&id);
                        }
                    }
                    state.status.link = Link::Ready;
                    state.snapshot_serial = state.snapshot_serial.wrapping_add(1);
                    state.cache.snapshot_at = at;
                    state.account_attempt = None;
                    if state.cache_binding.is_some() && !state.quick.searching() {
                        let playlist = state
                            .replica
                            .watched_playlist()
                            .and_then(|id| state.cache.details.get(id))
                            .map(|detail| detail.playlist.clone());
                        if let Some(playlist) = playlist {
                            state.replica.seed_detail(playlist);
                        }
                    }
                    if state.detail_visible
                        || state.cache_binding.is_none()
                        || state.quick.searching()
                    {
                        command = state.prepare_detail(command, at, now);
                    } else if command.is_some() {
                        state.replica.defer_detail();
                        command = None;
                    }
                }
                if let Some(id) = &deleted {
                    state.detail_attempts.remove(id);
                }
                if let Some(id) = &nonready {
                    // Terminal evaluation is not freshness. Keep a cooldown
                    // even when the request was an explicit probe.
                    let attempt = state.detail_attempts.entry(id.clone()).or_insert(Attempt {
                        count: 0,
                        until: now,
                    });
                    if attempt.until <= now {
                        attempt.start(now);
                    }
                }
                let known_clear = observation
                    .as_ref()
                    .is_some_and(|change| change.emptied_recent);
                if known_clear {
                    let clear = uuid::Uuid::new_v4().to_string();
                    if let Some(binding) = &state.cache_binding
                        && let Err(error) = binding.scope.mark_history_cleared(&clear)
                    {
                        eprintln!("Unable to persist the account History clear marker: {error}");
                    }
                    state.cache.history_recent.clear = Some(clear);
                    state.cache.history_recent.items = None;
                }
                if snapshot
                    || recent_delta
                        && state
                            .replica
                            .snapshot()
                            .zip(state.cache.snapshot.as_ref())
                            .is_some_and(|(current, cached)| current.recent != cached.recent)
                {
                    state.history_revision = state.history_revision.wrapping_add(1);
                }
                if cache_changed {
                    state.publish_artwork();
                }
                if cache_changed || observation.is_some() {
                    let State {
                        cache,
                        replica,
                        cache_binding,
                        ..
                    } = &mut *state;
                    if let Some(snapshot) = replica.snapshot() {
                        // Accepted playlist events maintain the durable list;
                        // reconcile Recent independently with the live entries.
                        cache.sync_recent(&snapshot.recent);
                        if let Some(binding) = cache_binding {
                            binding.writer.publish(cache);
                        }
                    }
                }
                if state.quick.searching()
                    && state.quick.watched() != state.replica.watched_playlist()
                {
                    command = state.quick_watch().1;
                }
                let progressed = matches!(command, Some(PersonalCommand::SyncPlaylist { offset, .. }) if offset > 0);
                // A valid part at the deadline is evidence, not a timeout.
                // Reduce it before ticking the optional Search read budget.
                if !background {
                    state.quick_read(command.as_ref(), progressed, now);
                    state.quick_tick(now);
                }
                if let Some(candidate) = &command
                    && !state.replica.accepts_sync(candidate)
                {
                    command = None;
                }
                if progressed {
                    state.status.playlist_progress = state.status.playlist_progress.wrapping_add(1);
                    if let Some(PersonalCommand::SyncPlaylist { playlist_id, .. }) = &command
                        && let Some(attempt) = state.detail_attempts.get_mut(playlist_id)
                    {
                        attempt.extend(now);
                    }
                }
                if let Some((id, token)) = &final_part
                    && cache_changed
                    && state
                        .cache
                        .details
                        .get(id)
                        .is_some_and(|d| d.playlist.token == *token)
                {
                    state.detail_attempts.remove(id);
                }
                let watched_changed = state.replica.watched_playlist().is_some_and(|id| {
                    deleted.as_deref() == Some(id)
                        || observation
                            .as_ref()
                            .is_some_and(|item| item.playlist.as_ref().is_some_and(|p| p.id == id))
                });
                if snapshot
                    || watched_changed
                    || nonready
                        .as_deref()
                        .is_some_and(|id| state.replica.watched_playlist() == Some(id))
                    || final_part.is_some_and(|(id, token)| {
                        state
                            .replica
                            .playlist()
                            .is_some_and(|p| !p.stale && p.summary.id == id && p.token == token)
                    })
                {
                    state.status.playlist_detail = state.status.playlist_detail.wrapping_add(1);
                }
                if let Some(observation) = observation {
                    state.status.sequence = observation.sequence;
                    if state.observations.len() >= 32 {
                        state.observations.pop_front();
                    }
                    state.observations.push_back(observation);
                }
                Ok(command)
            }
            Err(_) => {
                state.status.link = Link::Gap;
                state.status.interruption = state.status.interruption.wrapping_add(1);
                state.interrupt();
                state.observations.clear();
                Err(PersonalGap)
            }
        };
        self.0.signal();
        result
    }
    // v3 refreshes the list and recent history in one ordered snapshot.
    // Admission is shared by all consumers, including foreground and routes.
    pub(crate) fn account_refresh_due(&self, epoch: u64, generation: u64) -> bool {
        let mut state = self.0.state.lock().expect("personal state");
        if !state.scoped(epoch, generation)
            || state.status.link != Link::Ready
            || !state
                .cache_binding
                .as_ref()
                .is_some_and(|b| b.network(epoch))
            || state
                .cache
                .snapshot_fresh(personal_cache::now_ms(), FRESHNESS)
        {
            return false;
        }
        let tick = Instant::now();
        let attempt = state.account_attempt.get_or_insert(Attempt {
            count: 0,
            until: tick,
        });
        if tick < attempt.until {
            return false;
        }
        attempt.start(tick);
        true
    }

    pub(crate) fn refresh_due(&self, epoch: u64, generation: u64) -> Option<PersonalCommand> {
        let mut state = self.0.state.lock().expect("personal state");
        if !state.scoped(epoch, generation)
            || state.status.link != Link::Ready
            || state.quick.searching()
            || !state.detail_visible
            || !state
                .cache_binding
                .as_ref()
                .is_some_and(|b| b.network(epoch))
        {
            return None;
        }
        let id = state.replica.watched_playlist()?.to_owned();
        let now = personal_cache::now_ms();
        let tick = Instant::now();
        if (!state.replica.needs_rules_basis(&id)
            && state
                .cache
                .details
                .get(&id)
                .is_some_and(|d| d.fresh(now, FRESHNESS)))
            || state
                .detail_attempts
                .get(&id)
                .is_some_and(|attempt| tick < attempt.until)
        {
            return None;
        }
        let command = state.replica.read_full_detail()?;
        state.prepare_detail(Some(command), now, tick)
    }

    pub fn refused(&self, epoch: u64, generation: u64) {
        let mut state = self.0.state.lock().expect("personal state");
        if state.scoped(epoch, generation) {
            state.status.refused = state.status.refused.wrapping_add(1);
            self.0.signal();
        }
    }
    // An obsolete read is not a mutation refusal. Atomically check the
    // current scoped request at queue admission, and use the quick read's
    // own deadline for a local refusal instead of poisoning normal writes.
    pub(crate) fn send_playlist_sync(
        &self,
        epoch: u64,
        generation: u64,
        command: &PersonalCommand,
        send: impl FnOnce() -> bool,
    ) {
        let mut state = self.0.state.lock().expect("personal state");
        if !state.accepts_playlist_sync(epoch, generation, command) {
            return;
        }
        if !send() && !state.quick.searching() && !state.replica.is_catchup_sync() {
            state.status.refused = state.status.refused.wrapping_add(1);
            self.0.signal();
        }
    }

    pub(crate) fn admit_quick_add(&self, ticket: &Ticket, send: impl FnOnce() -> bool) -> bool {
        let mut state = self.0.state.lock().expect("personal state");
        let State {
            quick,
            replica,
            status,
            ..
        } = &mut *state;
        let admitted = quick.admit(*status, replica, ticket, Instant::now(), send);
        self.0.signal();
        admitted
    }

    // Validate the exact observed detail and occurrence pair all the way to
    // transport admission. The live wire has no expected revision field.
    pub(crate) fn admit_move(
        &self,
        observed: Status,
        command: &PersonalCommand,
        send: impl FnOnce() -> bool,
    ) -> bool {
        let state = self.0.state.lock().expect("personal state");
        let PersonalCommand::MoveEntry {
            playlist_id,
            entry_id,
            after,
        } = command
        else {
            return false;
        };
        if state.status != observed || observed.link != Link::Ready || !command.valid() {
            return false;
        }
        let Some(playlist) = state.replica.playlist().filter(|p| {
            !p.stale
                && p.summary.id == *playlist_id
                && p.summary.kind == PlaylistKind::Manual
                && p.summary.capabilities.edit_entries
        }) else {
            return false;
        };
        let Some(index) = playlist.rows.iter().position(|row| row.id == *entry_id) else {
            return false;
        };
        let original = index
            .checked_sub(1)
            .map(|i| playlist.rows[i].id.as_str())
            .unwrap_or_default();
        if after == original
            || after == entry_id
            || !after.is_empty() && !playlist.rows.iter().any(|row| row.id == *after)
        {
            return false;
        }
        send()
    }

    pub(crate) fn admit_rules_edit(
        &self,
        epoch: u64,
        generation: u64,
        prior: &crate::personal::RulesBasis,
        command: &PersonalCommand,
        send: impl FnOnce() -> bool,
    ) -> bool {
        let state = self.0.state.lock().expect("personal state");
        let PersonalCommand::SetPlaylistRules { playlist_id, .. } = command else {
            return false;
        };
        state.scoped(epoch, generation)
            && state.status.link == Link::Ready
            && state.replica.watched_playlist() == Some(playlist_id)
            && state.replica.editable_rules(playlist_id) == Some(prior)
            && state
                .cache_binding
                .as_ref()
                .is_none_or(|binding| binding.network(epoch))
            && command.valid()
            && send()
    }

    pub fn authorizes(&self, epoch: u64, generation: u64, command: &PersonalCommand) -> bool {
        let state = self.0.state.lock().expect("personal state");
        state.scoped(epoch, generation)
            && state.status.link == Link::Ready
            && (!matches!(command, PersonalCommand::SetPlaylistLayout { .. })
                || state
                    .cache_binding
                    .as_ref()
                    .is_none_or(|b| b.network(epoch)))
            && if matches!(command, PersonalCommand::SyncPlaylist { .. }) {
                state.replica.accepts_sync(command)
            } else {
                state.replica.command(command.clone()).is_some()
            }
    }
}

#[cfg(test)]
#[path = "personal_quick_add_tests.rs"]
mod quick_add_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn empty() -> PersonalUpdate {
        serde_json::from_value(json!({"snapshot":{"playlists":[],"recent":[]}})).unwrap()
    }

    fn snapshot_for_part(update: PersonalUpdate) -> PersonalUpdate {
        let PersonalUpdate::Part(part) = update else {
            panic!("expected fixture part")
        };
        PersonalUpdate::Snapshot(crate::personal::Snapshot {
            playlists: vec![part.summary],
            ..Default::default()
        })
    }

    #[test]
    fn only_the_active_epoch_and_socket_generation_can_commit_or_send() {
        let hub = PersonalHub::default();
        let command = PersonalCommand::ClearHistory;
        let access = hub.access();
        hub.reset(7);
        hub.begin(7, 11);
        assert!(!hub.authorizes(7, 11, &command));
        hub.receive(7, 10, empty()).unwrap();
        assert!(access.read(|_, r| r.snapshot().is_none()));
        hub.receive(7, 11, empty()).unwrap();
        assert!(hub.authorizes(7, 11, &command));
        hub.disconnect(7, 11);
        assert!(!hub.authorizes(7, 11, &command));
        assert!(access.read(|_, r| r.snapshot().is_some()));
        hub.begin(7, 12);
        hub.receive(7, 11, empty()).unwrap();
        assert!(!hub.authorizes(7, 12, &command));
        hub.receive(7, 12, empty()).unwrap();
        assert!(hub.authorizes(7, 12, &command));
        hub.reset(8);
        hub.receive(7, 12, empty()).unwrap();
        assert!(access.read(|_, r| r.snapshot().is_none()));
        assert!(!hub.authorizes(7, 12, &command));
    }

    #[test]
    fn only_accepted_continuations_signal_playlist_progress() {
        let hub = PersonalHub::default();
        hub.begin(1, 3);
        let access = hub.access();
        let progress = || access.read(|status, _| status.playlist_progress);
        let part = || {
            serde_json::from_value(json!({"part": {
                "summary": {"id":"large", "name":"Large", "description":"", "kind":"manual",
                    "countState":"exact", "trackCount":2, "availableCount":2, "revision":1,
                    "createdAt":"2026-08-03T00:00:00Z", "updatedAt":"2026-08-03T00:00:00Z",
                    "capabilities":{"editMetadata":true,"editEntries":true,"editDefinition":false,
                        "play":true,"copyToManual":false,"delete":true,"addTracks":true}},
                "token":"t", "offset":0, "more":true, "rows":[{"id":"entry", "position":1,
                    "track":{"kind":"track","id":"song","name":"Song","artists":[],
                        "hasAudio":true,"coverage":{"tracks":1,"inLibrary":1,"albums":1}}}]
            }}))
            .unwrap()
        };
        hub.receive(1, 3, snapshot_for_part(part())).unwrap();
        assert!(access.watch_playlist(1, Some("large".into())).is_some());
        hub.receive(1, 2, part()).unwrap();
        assert_eq!(progress(), 0);
        assert!(matches!(
            hub.receive(1, 3, part()).unwrap(),
            Some(PersonalCommand::SyncPlaylist { offset: 1, .. })
        ));
        assert_eq!(progress(), 1);
        assert_eq!(hub.receive(1, 3, part()).unwrap(), None);
        hub.receive(1, 3, serde_json::from_value(json!({"change":{}})).unwrap())
            .unwrap();
        assert_eq!(progress(), 1);
    }

    #[test]
    fn move_admission_rejects_same_revision_detail_replacement() {
        let hub = PersonalHub::default();
        let access = hub.access();
        hub.begin(7, 3);
        let part = |token: &str, keys: [&str; 3]| {
            let rows: Vec<_> = keys.into_iter().enumerate().map(|(i, key)| json!({
                "id":key, "position":i, "track":{"kind":"track","id":"same-song","name":"Song","artists":[],
                    "hasAudio":true,"coverage":{"tracks":1,"inLibrary":1,"albums":1}}})).collect();
            serde_json::from_value(json!({"part":{
                "summary":{"id":"mix","name":"Mix","description":"","kind":"manual","countState":"exact",
                    "trackCount":3,"availableCount":3,"revision":4,"createdAt":"2026-08-03T00:00:00Z",
                    "updatedAt":"2026-08-03T00:00:00Z","capabilities":{"editMetadata":true,"editEntries":true,
                    "editDefinition":false,"play":true,"copyToManual":false,"delete":true,"addTracks":true}},
                "token":token,"offset":0,"more":false,"rows":rows}})).unwrap()
        };
        let first: PersonalUpdate = part("first", ["a", "b", "c"]);
        hub.receive(7, 3, snapshot_for_part(first.clone())).unwrap();
        assert!(access.watch_playlist(7, Some("mix".into())).is_some());
        hub.receive(7, 3, first).unwrap();
        let before = access.read(|s, _| s);
        let order = PersonalCommand::MoveEntry {
            playlist_id: "mix".into(),
            entry_id: "a".into(),
            after: "c".into(),
        };
        assert!(hub.admit_move(before, &order, || true));
        let mut revisions = access.artwork(7).unwrap();
        let changes = access.changes();
        let mut art = access.read(|_, replica| replica.live_summary("mix").unwrap().clone());
        art.artwork_revision = 8;
        let change = serde_json::from_value(json!({"change":{"playlist":art}})).unwrap();
        assert_eq!(hub.receive(7, 3, change).unwrap(), None);
        assert_eq!(revisions.borrow_and_update().get("mix"), Some(&8));
        assert!(!changes.has_changed().unwrap());
        assert_eq!(access.read(|s, _| s), before);
        assert!(hub.admit_move(before, &order, || true));
        assert!(access.admits_playlist_play(before, "mix", 4));
        let past = PersonalCommand::MoveEntry {
            playlist_id: "mix".into(),
            entry_id: "b".into(),
            after: "a".into(),
        };
        assert!(!hub.admit_move(before, &past, || panic!("same-slot drop submitted")));
        assert!(access.refresh_playlist(7).is_some());
        assert!(!hub.admit_move(before, &order, || panic!("stale detail submitted")));
        hub.receive(7, 3, part("other", ["b", "a", "c"])).unwrap();
        let after = access.read(|s, _| s);
        assert!(!revisions.has_changed().unwrap());
        assert_ne!(after.playlist_detail, before.playlist_detail);
        assert!(!hub.admit_move(before, &order, || panic!("old observation submitted")));
        assert!(hub.admit_move(after, &order, || true));
    }

    #[test]
    fn full_account_snapshot_replaces_saved_summaries_and_details_at_quota() {
        use crate::{pages::Route, personal::Snapshot};
        let hub = PersonalHub::default();
        let known: PlaylistSummary = serde_json::from_value(json!({
            "id":"known","name":"Last known","description":"Detail not saved","kind":"manual",
            "countState":"exact","trackCount":2,"availableCount":2,"revision":1,
            "createdAt":"2026-08-03T00:00:00Z","updatedAt":"2026-08-03T00:00:00Z",
            "capabilities":{"editMetadata":true,"editEntries":true,"editDefinition":false,"play":true,
                "copyToManual":false,"delete":true,"addTracks":true}
        })).unwrap();
        let full: Vec<_> = (0..100)
            .map(|n| PlaylistSummary {
                id: format!("playlist-{n}"),
                updated_at: "2026-08-03T01:00:00Z".into(),
                ..known.clone()
            })
            .collect();
        let snapshot = |playlists| {
            PersonalUpdate::Snapshot(Snapshot {
                playlists,
                ..Default::default()
            })
        };
        hub.begin(1, 2);
        hub.receive(1, 2, snapshot(vec![known.clone()])).unwrap();
        let route = Route::Playlist(known.id.clone());
        let (_, read) = hub
            .access()
            .watch_playlist(1, Some(known.id.clone()))
            .unwrap();
        let prior = crate::personal::Part {
            summary: PlaylistSummary {
                track_count: Some(0),
                available_count: Some(0),
                ..known.clone()
            },
            definition: None,
            token: "accepted".into(),
            offset: 0,
            rows: vec![],
            more: false,
        };
        assert!(hub.access().start_playlist_sync(1, 2, &read, || true));
        hub.receive(1, 2, PersonalUpdate::Part(prior)).unwrap();
        let command = PersonalCommand::DeletePlaylist {
            playlist_id: known.id.clone(),
        };
        assert!(hub.authorizes(1, 2, &command));
        hub.disconnect(1, 2);
        hub.begin(1, 3);
        assert!(
            !hub.authorizes(1, 3, &command),
            "cached data has no edit authority before refresh"
        );
        hub.receive(1, 3, snapshot(full)).unwrap();
        assert!(!hub.authorizes(1, 3, &command));
        let state = hub.0.state.lock().unwrap();
        assert_eq!(state.replica.snapshot().unwrap().playlists.len(), 100);
        let durable: Cache =
            serde_json::from_slice(&serde_json::to_vec(&state.cache).unwrap()).unwrap();
        assert_eq!(
            durable.projection(&Route::Playlists).unwrap().rows.len(),
            100
        );
        assert!(durable.projection(&route).is_none());
        assert!(!durable.details.contains_key(&known.id));
    }

    #[test]
    fn unavailable_is_not_a_gap_or_authoritative_empty_account() {
        let hub = PersonalHub::default();
        let access = hub.access();
        hub.begin(4, 7);
        let playlist: PlaylistSummary = serde_json::from_value(json!({
            "id":"mix","name":"Mix","description":"","kind":"manual","countState":"exact",
            "trackCount":0,"availableCount":0,"revision":1,"createdAt":"2026-08-03T00:00:00Z",
            "updatedAt":"2026-08-03T00:00:00Z","capabilities":{"editMetadata":true,"editEntries":true,
                "editDefinition":false,"play":true,"copyToManual":false,"delete":true,"addTracks":true}
        })).unwrap();
        let snapshot = PersonalUpdate::Snapshot(crate::personal::Snapshot {
            playlists: vec![playlist],
            ..Default::default()
        });
        let unavailable = json!({"unavailable":{"code":"PERSONAL_UNAVAILABLE"}});
        assert!(
            serde_json::from_value::<PersonalUpdate>(
                json!({"unavailable":{"code":"unrecognized"}})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<PersonalUpdate>(
                json!({"snapshot":{"playlists":[],"recent":[]},
            "unavailable":{"code":"PERSONAL_UNAVAILABLE"}})
            )
            .is_err()
        );
        let update = serde_json::from_value::<PersonalUpdate>(unavailable).unwrap();
        hub.receive(4, 7, snapshot.clone()).unwrap();
        assert!(access.can_play_shared_playlist(4, "mix"));
        assert_eq!(hub.receive(4, 7, update.clone()).unwrap(), None);
        assert!(!access.can_play_shared_playlist(4, "mix"));
        access.read(|status, replica| {
            assert_eq!(status.link, Link::Unavailable);
            assert_eq!(replica.snapshot().unwrap().playlists.len(), 1);
        });
        assert_eq!(
            hub.receive(4, 7, PersonalUpdate::Change(Default::default()))
                .unwrap(),
            None
        );
        assert!(!hub.authorizes(4, 7, &PersonalCommand::ClearHistory));
        hub.receive(4, 7, snapshot).unwrap();
        assert!(access.can_play_shared_playlist(4, "mix"));
        hub.disconnect(4, 7);
        hub.receive(4, 7, update).unwrap();
        assert_eq!(access.read(|status, _| status.link), Link::Disconnected);
    }

    #[test]
    fn scoped_missing_retires_saved_detail_without_a_personal_gap() {
        use crate::{pages::Route, personal::Snapshot};
        let hub = PersonalHub::default();
        let personal = hub.access();
        hub.begin(4, 7);
        let playlist: PlaylistSummary = serde_json::from_value(json!({
            "id":"mix","name":"Mix","description":"","kind":"manual","countState":"exact",
            "trackCount":0,"availableCount":0,"revision":1,"createdAt":"2026-08-03T00:00:00Z",
            "updatedAt":"2026-08-03T00:00:00Z","capabilities":{"editMetadata":true,"editEntries":true,
                "editDefinition":false,"play":true,"copyToManual":false,"delete":true,"addTracks":true}
        })).unwrap();
        hub.receive(
            4,
            7,
            PersonalUpdate::Snapshot(Snapshot {
                playlists: vec![playlist.clone()],
                ..Default::default()
            }),
        )
        .unwrap();
        hub.0.state.lock().unwrap().cache.accept(
            AcceptedPlaylist::Complete(&crate::personal::Playlist {
                summary: playlist,
                definition: None,
                token: "prior".into(),
                rows: Arc::default(),
                stale: false,
            }),
            Some(1),
        );
        let (_, read) = personal.watch_playlist(4, Some("mix".into())).unwrap();
        let decode = |id| serde_json::from_value(json!({"missing":{"playlistId":id}})).unwrap();
        let route = Route::Playlist("mix".into());
        let send = |epoch, generation, id, stamp| {
            hub.receive_stamped(epoch, generation, decode(id), Some(stamp))
                .unwrap()
        };
        assert_eq!(send(4, 7, "mix", 9), None);
        assert!(personal.start_playlist_sync_after(4, 7, &read, 9, || true));
        assert_eq!(send(4, 7, "mix", 9), None);
        assert_eq!(send(4, 6, "mix", 10), None);
        assert_eq!(send(3, 7, "mix", 10), None);
        assert_eq!(send(4, 7, "foreign-other", 10), None);
        assert!(
            hub.0
                .state
                .lock()
                .unwrap()
                .cache
                .projection(&route)
                .is_some()
        );
        assert_eq!(send(4, 7, "mix", 11), None);
        let state = hub.0.state.lock().unwrap();
        assert!(state.cache.projection(&route).is_none());
        assert!(!state.replica.accepts_sync(&read));
        assert!(state.replica.playlist_unavailable());
        assert_eq!(state.status.link, Link::Ready);
    }

    #[tokio::test]
    async fn derived_rows_remain_last_ready_while_shared_actions_lose_authority() {
        use crate::{
            api::{Api, Origin},
            pages::Route,
            personal::Snapshot,
        };
        let hub = PersonalHub::default();
        let personal = hub.access();
        let api = Arc::new(Api::new(Origin::parse("http://127.0.0.1:19432").unwrap()).unwrap());
        let access = Access {
            epoch: 5,
            session: api.test_session(),
            api,
            offline: false,
            personal: personal.clone(),
        };
        let epoch = Arc::new(AtomicU64::new(access.epoch));
        hub.bind_cache(Some(&access), &epoch);
        hub.begin(5, 7);
        let make_part = |evaluation: &str,
                         count: &str,
                         revision,
                         token: &str,
                         id: Option<&str>|
         -> PersonalUpdate {
            let total = (count != "pending").then_some(usize::from(id.is_some()));
            let rows = id
                .into_iter()
                .map(|id| {
                    json!({"id":id,"position":3,
                "track":{"kind":"track","id":"song","name":"Song","hasAudio":true,
                "coverage":{"tracks":1,"inLibrary":1,"albums":1}}})
                })
                .collect::<Vec<_>>();
            serde_json::from_value(json!({"part":{
                "summary":{"id":"rules","name":"Rules","description":"","kind":"derived","countState":count,
                    "evaluationState":evaluation,"trackCount":total,"availableCount":total,"revision":revision,
                    "createdAt":"2026-08-03T00:00:00Z","updatedAt":"2026-08-03T00:00:00Z",
                    "capabilities":{"editMetadata":true,"editEntries":false,"editDefinition":true,"play":true,
                        "copyToManual":true,"delete":true,"addTracks":false}},
                "definition":{"version":1,"sources":[{"kind":"allSaved","slotId":"root"}],"duplicates":"keep","sort":"sourceOrder"},
                "token":token,"offset":0,"more":false,"rows":rows
            }})).unwrap()
        };
        let route = Route::Playlist("rules".into());
        let snapshot = |update: &PersonalUpdate| {
            let PersonalUpdate::Part(p) = update else {
                unreachable!()
            };
            PersonalUpdate::Snapshot(Snapshot {
                playlists: vec![p.summary.clone()],
                ..Default::default()
            })
        };
        let copy = PersonalCommand::CopyPlaylist {
            playlist_id: "rules".into(),
            name: "Copy".into(),
            description: String::new(),
        };
        let assert_authority = |allowed: bool| {
            assert_eq!(personal.can_play_shared_playlist(5, "rules"), allowed);
            assert_eq!(personal.can_download_playlist(5, "rules"), allowed);
            if !allowed {
                assert!(!personal.can_download_playlist_row(5, "rules", "o1_ready", "song"));
            }
            assert_eq!(hub.authorizes(5, 7, &copy), allowed);
            let list = personal
                .browse_view(5, &Route::Playlists, None)
                .page
                .unwrap();
            assert_eq!(list.rows[0].playable, allowed);
            assert_eq!(list.rows[0].playback.is_some(), allowed);
        };
        let pending = make_part("pending", "pending", 1, "pending", None);
        hub.receive(5, 7, snapshot(&pending)).unwrap();
        personal.watch_playlist(5, Some("rules".into())).unwrap();
        hub.receive(5, 7, pending).unwrap();
        let view = personal.browse_view(5, &route, None);
        assert!(view.detail_nonready && !view.detail_live);
        let page = view.page.unwrap();
        assert!(page.rows.is_empty());
        assert_eq!(
            page.total, None,
            "unmaterialized pending is not an accepted empty detail"
        );
        assert!(
            !personal
                .state
                .lock()
                .unwrap()
                .cache
                .details
                .contains_key("rules")
        );
        assert_authority(false);

        let stored = make_part("stale", "stale", 2, "stored", Some("o1_stored"));
        personal.refresh_playlist(5).unwrap();
        hub.receive(5, 7, stored).unwrap();
        let detail = personal.state.lock().unwrap().cache.details["rules"].clone();
        assert_eq!(detail.refreshed_at, 0);
        assert_eq!(detail.playlist.rows[0].id, "o1_stored");
        assert!(detail.playlist.stale);
        assert_authority(false);

        let ready = make_part("ready", "exact", 3, "ready", Some("o1_ready"));
        personal.refresh_playlist(5).unwrap();
        hub.receive(5, 7, ready.clone()).unwrap();
        assert_authority(true);
        assert!(personal.can_download_playlist_row(5, "rules", "o1_ready", "song"));
        let ready_at = personal.state.lock().unwrap().cache.details["rules"].refreshed_at;
        assert_ne!(ready_at, 0);
        for (i, (evaluation, count, row)) in [
            ("stale", "stale", Some("o1_not_ready")),
            ("error", "stale", None),
            ("pending", "pending", None),
        ]
        .into_iter()
        .enumerate()
        {
            let update = make_part(evaluation, count, 4 + i, evaluation, row);
            hub.receive(5, 7, snapshot(&update)).unwrap();
            assert_authority(false);
            personal.refresh_playlist(5).unwrap();
            hub.receive(5, 7, update).unwrap();
            let view = personal.browse_view(5, &route, None);
            assert!(view.detail_nonready && !view.detail_live);
            let page = view.page.unwrap();
            assert_eq!(page.rows.len(), 1);
            assert!(!page.rows[0].playable && page.rows[0].playback.is_none());
            assert!(page.playback.is_none() && !page.playlist.unwrap().capabilities.copy_to_manual);
            let detail = personal.state.lock().unwrap().cache.details["rules"].clone();
            assert_eq!(detail.refreshed_at, ready_at);
            assert_eq!(detail.playlist.rows[0].id, "o1_ready");
            assert_eq!(detail.playlist.summary.revision, 3);
            assert!(!detail.fresh(ready_at, FRESHNESS));
            assert!(!personal.save_playlist_details(5, "rules").await);
        }
        let replacement = make_part("ready", "exact", 7, "fresh", Some("o1_replacement"));
        hub.receive(5, 7, snapshot(&replacement)).unwrap();
        assert_authority(false); // A ready summary by itself restores no authority.
        personal.refresh_playlist(5).unwrap();
        hub.receive(5, 7, replacement).unwrap();
        assert_authority(true);
        assert!(!personal.can_download_playlist_row(5, "rules", "o1_ready", "song"));
        assert!(personal.can_download_playlist_row(5, "rules", "o1_replacement", "song"));
        let detail = personal.state.lock().unwrap().cache.details["rules"].clone();
        assert_eq!(detail.playlist.rows[0].id, "o1_replacement");
        assert!(detail.refreshed_at >= ready_at && !detail.playlist.stale);

        let empty = make_part("ready", "exact", 8, "empty", None);
        personal.refresh_playlist(5).unwrap();
        hub.receive(5, 7, empty).unwrap();
        let empty_at = personal.state.lock().unwrap().cache.details["rules"].refreshed_at;
        personal.refresh_playlist(5).unwrap();
        hub.receive(
            5,
            7,
            make_part("error", "stale", 9, "error-after-empty", Some("o1_stored")),
        )
        .unwrap();
        let detail = personal.state.lock().unwrap().cache.details["rules"].clone();
        assert!(detail.playlist.rows.is_empty() && detail.playlist.stale);
        assert_eq!(
            detail.refreshed_at, empty_at,
            "a ready empty membership also has continuity"
        );
        assert_authority(false);
    }

    #[tokio::test]
    async fn v2_complete_detail_refresh_is_fresh_and_mode_fenced() {
        use crate::{
            api::{Api, Origin},
            pages::Route,
            personal::{Change, Part, Snapshot},
        };
        let hub = PersonalHub::default();
        let personal = hub.access();
        let api = Arc::new(Api::new(Origin::parse("http://127.0.0.1:1").unwrap()).unwrap());
        let session = api.test_session();
        let access = Access {
            epoch: 1,
            api,
            session: session.clone(),
            offline: false,
            personal: personal.clone(),
        };
        let epoch = Arc::new(AtomicU64::new(1));
        hub.bind_cache(Some(&access), &epoch);
        hub.begin(1, 2);
        hub.receive(1, 2, empty()).unwrap();
        let route = Route::Playlist("mix".into());
        let schedule = || personal.watch_playlist(1, Some("mix".into()));
        let part: PersonalUpdate = serde_json::from_value(json!({"part":{
            "summary":{"id":"mix","name":"Mix","description":"","kind":"manual","countState":"exact",
                "trackCount":2,"availableCount":2,"revision":1,"createdAt":"2026-08-03T00:00:00Z",
                "updatedAt":"2026-08-03T00:00:00Z","capabilities":{"editMetadata":true,"editEntries":true,
                   "editDefinition":false,"play":true,"copyToManual":false,"delete":true,"addTracks":true}},
            "token":"complete","offset":0,"more":false,"rows":[
                {"id":"a","position":0,"track":{"kind":"track","id":"same","name":"Song","hasAudio":true,"coverage":{"tracks":1,"inLibrary":1,"albums":1}}},
                {"id":"b","position":1,"track":{"kind":"track","id":"same","name":"Song","hasAudio":true,"coverage":{"tracks":1,"inLibrary":1,"albums":1}}}]
        }})).unwrap();
        let PersonalUpdate::Part(part) = part else {
            unreachable!()
        };
        let mut second = part.clone();
        second.summary.id = "second".into();
        second.summary.name = "Second".into();
        let snapshot = |summary: &PlaylistSummary| {
            PersonalUpdate::Snapshot(Snapshot {
                playlists: vec![part.summary.clone(), summary.clone()],
                ..Default::default()
            })
        };
        hub.receive(1, 2, snapshot(&second.summary)).unwrap();
        let (generation, refresh) = schedule().unwrap();
        assert!(schedule().is_none());
        let (b_generation, b) = personal.watch_playlist(1, Some("second".into())).unwrap();
        assert!(
            personal
                .inspect_playlist_sync(1, generation, &refresh, |_| true)
                .unwrap()
        );
        assert!(
            schedule().is_none(),
            "A→B→A must share the original A request"
        );
        assert!(
            personal
                .inspect_playlist_sync(1, b_generation, &b, |_| true)
                .unwrap()
        );
        let next_a = hub
            .receive(
                1,
                2,
                PersonalUpdate::Part(Part {
                    more: true,
                    rows: part.rows[..1].to_vec(),
                    ..part.clone()
                }),
            )
            .unwrap()
            .unwrap();
        assert!(
            matches!(&next_a, PersonalCommand::SyncPlaylist { playlist_id, offset: 1, .. } if playlist_id == "mix")
        );
        assert!(personal.cached_page(1, &route).unwrap().rows.is_empty());
        assert!(personal.watch_playlist(1, Some("second".into())).is_none());
        assert!(
            personal
                .inspect_playlist_sync(1, generation, &next_a, |_| true)
                .unwrap()
        );
        assert!(
            hub.receive(1, 2, snapshot(&second.summary))
                .unwrap()
                .is_none()
        );
        assert!(
            personal
                .inspect_playlist_sync(1, generation, &next_a, |_| true)
                .unwrap()
        );
        assert!(
            personal
                .inspect_playlist_sync(1, b_generation, &b, |_| true)
                .unwrap()
        );
        // Change only B, while both resources have staged parts. The parked
        // A continuation stays valid, and B can restart before its old timer.
        let b_part = hub
            .receive(
                1,
                2,
                PersonalUpdate::Part(Part {
                    more: true,
                    rows: second.rows[..1].to_vec(),
                    ..second.clone()
                }),
            )
            .unwrap()
            .unwrap();
        let retired_b = Part {
            offset: 1,
            rows: second.rows[1..].to_vec(),
            ..second.clone()
        };
        second.summary.revision += 1;
        let replacement = hub
            .receive(1, 2, snapshot(&second.summary))
            .unwrap()
            .unwrap();
        assert!(
            matches!(&replacement, PersonalCommand::SyncPlaylist { playlist_id, known: None, offset: 0, .. } if playlist_id == "second")
        );
        assert!(
            personal
                .inspect_playlist_sync(1, b_generation, &b_part, |_| true)
                .is_none()
        );
        assert!(
            personal
                .inspect_playlist_sync(1, generation, &next_a, |_| true)
                .unwrap()
        );
        assert!(
            hub.receive(1, 2, PersonalUpdate::Part(retired_b))
                .unwrap()
                .is_none()
        );
        assert!(
            personal
                .cached_page(1, &Route::Playlist("second".into()))
                .unwrap()
                .rows
                .is_empty()
        );
        hub.receive(1, 2, PersonalUpdate::Part(second)).unwrap();
        assert!(
            personal.cached_page(1, &route).unwrap().rows.is_empty(),
            "B must not consume or publish A's staged rows"
        );
        hub.receive(
            1,
            2,
            PersonalUpdate::Part(Part {
                offset: 1,
                rows: part.rows[1..].to_vec(),
                ..part.clone()
            }),
        )
        .unwrap();
        assert!(schedule().is_none());
        let projection = personal.cached_page(1, &route).unwrap();
        assert_eq!(projection.rows.len(), 2);
        assert_ne!(projection.rows[0].key, projection.rows[1].key);
        personal.watch_playlist(1, None);
        assert!(
            schedule().is_none(),
            "fresh complete detail must not request the wire"
        );
        {
            let mut state = personal.state.lock().unwrap();
            state.cache.details.get_mut("mix").unwrap().refreshed_at =
                personal_cache::now_ms() - FRESHNESS.as_millis() as u64;
        }
        let expired_at = personal.state.lock().unwrap().cache.details["mix"].refreshed_at;
        assert!(matches!(
            hub.refresh_due(1, 2),
            Some(PersonalCommand::SyncPlaylist {
                known: None,
                offset: 0,
                ..
            })
        ));
        assert!(hub.refresh_due(1, 2).is_none());
        hub.receive(1, 2, PersonalUpdate::Part(part.clone()))
            .unwrap(); // same token, full validated response
        let refreshed_at = personal.state.lock().unwrap().cache.details["mix"].refreshed_at;
        assert!(refreshed_at > expired_at && hub.refresh_due(1, 2).is_none());
        personal.watch_playlist(1, None);
        assert!(schedule().is_none());
        assert!(personal.refresh_playlist(1).is_some());
        hub.receive(
            1,
            2,
            PersonalUpdate::Part(Part {
                token: "partial".into(),
                rows: part.rows[..1].to_vec(),
                more: true,
                ..part.clone()
            }),
        )
        .unwrap();
        assert_eq!(personal.cached_page(1, &route).unwrap(), projection);
        assert_eq!(
            personal.state.lock().unwrap().cache.details["mix"].refreshed_at,
            refreshed_at
        );

        let mut summary = part.summary.clone();
        summary.name = "Confirmed edit".into();
        summary.revision = 2;
        hub.receive(
            1,
            2,
            PersonalUpdate::Change(Change {
                playlist: Some(summary),
                ..Change::default()
            }),
        )
        .unwrap();
        hub.receive(1, 2, PersonalUpdate::Part(part.clone()))
            .unwrap();
        assert_eq!(
            personal.cached_page(1, &route).unwrap().title,
            "Confirmed edit"
        );
        let mut summary = part.summary.clone();
        summary.name = "Confirmed edit".into();
        summary.revision = 2;
        assert!(personal.refresh_playlist(1).is_some());
        hub.receive(
            1,
            2,
            PersonalUpdate::Part(Part {
                summary: summary.clone(),
                ..part.clone()
            }),
        )
        .unwrap();
        let before = personal.read(|status, _| status);
        let effect = Effect::Move {
            id: "mix".into(),
            entry_id: "a".into(),
            after: "b".into(),
            revision: 2,
        };
        let previous = personal.browse_view(1, &route, Some((before, &effect)));
        assert_eq!(previous.confirmed, None);
        summary.revision = 3;
        hub.receive(
            1,
            2,
            PersonalUpdate::Change(Change {
                playlist: Some(summary),
                entries: Some(crate::personal::EntryChange {
                    moved: Some("a".into()),
                    after: Some("b".into()),
                    ..Default::default()
                }),
                ..Change::default()
            }),
        )
        .unwrap();
        let first_confirmed = personal.browse_view(1, &route, Some((before, &effect)));
        assert_eq!(first_confirmed.confirmed, Some(None));
        let rows = first_confirmed.page.unwrap().rows;
        assert_eq!(rows[0].key, projection.rows[1].key);
        assert_eq!(rows[1].key, projection.rows[0].key);
        session.set_offline(true);
        hub.receive(1, 2, empty()).unwrap();
        assert_eq!(
            personal.cached_page(1, &route).unwrap().title,
            "Confirmed edit"
        );
        epoch.store(2, Ordering::SeqCst);
        hub.reset(2);
        hub.receive(1, 2, PersonalUpdate::Part(part)).unwrap();
        assert!(personal.cached_page(2, &route).is_none());
    }

    #[test]
    fn publication_owner_can_read_hub_while_receive_is_waiting() {
        let hub = Arc::new(PersonalHub::default());
        hub.begin(7, 11);
        let (holding, held) = std::sync::mpsc::channel();
        let (inspect, inspection) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let admitting = hub.clone();
        let socket = std::thread::spawn(move || {
            let _publication = PUBLICATION_GATE.lock().unwrap();
            holding.send(()).unwrap();
            inspection.recv().unwrap();
            assert!(
                admitting.access().state.try_lock().is_ok(),
                "waiting receive held reducer ahead of publication gate"
            );
            done.send(()).unwrap();
        });
        held.recv().unwrap();
        let receiving = hub.clone();
        let (start, started) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            start.send(()).unwrap();
            receiving.receive(7, 11, empty()).unwrap();
        });
        started.recv().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        inspect.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(2)).unwrap();
        socket.join().unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn submission_and_an_empty_delta_do_not_confirm_a_write() {
        let hub = PersonalHub::default();
        hub.begin(1, 3);
        hub.receive(1, 3, empty()).unwrap();
        let access = hub.access();
        let before = access.read(|s, _| s);
        let effect = Effect::ClearHistory;
        assert!(hub.authorizes(1, 3, &PersonalCommand::ClearHistory));
        assert_eq!(access.observed(before, &effect), None);
        let no_op = serde_json::from_value(json!({"change":{}})).unwrap();
        hub.receive(1, 3, no_op).unwrap();
        assert_eq!(access.observed(before, &effect), None);
        hub.refused(1, 2);
        assert_eq!(access.read(|s, _| s.refused), before.refused);
        hub.refused(1, 3);
        assert_ne!(access.read(|s, _| s.refused), before.refused);
    }
}
