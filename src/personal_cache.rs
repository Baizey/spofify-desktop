//! Durable last-good personal projections, not credentials or playback grants.
//! Only the personal reducer can publish a snapshot; one worker per account
//! epoch writes accepted state in order and coalesces superseded disk work.
use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufReader, BufWriter, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{
    api::library::{HistoryEntry, PlaylistSummary},
    desk::Access,
    history_recent,
    pages::{self, Page, Route},
    personal::{AcceptedPlaylist, Playlist, Snapshot, sort_summaries},
    playlist_pin_store::PUBLICATION_GATE,
    storage,
};

#[path = "personal_cache/receipts.rs"]
pub(crate) mod receipts;

const ROOT: &str = "spofify-personal-v2";
const FILE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);
const FLAGS: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);
pub(crate) const FRESHNESS: Duration = Duration::from_secs(5 * 60);

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// Matches the server's v3 per-visit rule: over 30 seconds of actual
// media progress. A seek or decoder replacement is never counted as progress.
#[derive(Default)]
pub(crate) struct Listening {
    event: String,
    prior: Option<(u64, u64)>,
    listened_ms: u64,
    local_progress: bool,
    qualified: Option<receipts::Qualification>,
    submitted: bool,
}

impl Listening {
    /// Collect progress online too, but publish a local event only if the
    /// visit needs offline credit. Go is responsible for fully online visits.
    pub fn observe(
        &mut self,
        event: &str,
        sample: Option<(u64, u64)>,
        local: bool,
    ) -> Option<receipts::Qualification> {
        if self.event != event {
            *self = Self {
                event: event.into(),
                ..Self::default()
            };
        }
        if let (Some((old_run, before)), Some((run, now))) = (self.prior, sample)
            && old_run == run
        {
            let progress = now.saturating_sub(before);
            self.listened_ms = self.listened_ms.saturating_add(progress);
            // Go cannot see detached progress even if qualification happens
            // after this same shared visit has rejoined the account room.
            self.local_progress |= local && progress != 0;
        }
        self.prior = sample;
        // A shared visit may detach well after crossing the threshold. Neither
        // that transition nor an eventual upload may move the occurrence.
        if self.listened_ms > 30_000 && self.qualified.is_none() {
            self.qualified = Some(receipts::Qualification {
                occurred_at_ms: now_ms(),
                progressed_ms: self.listened_ms,
            });
        }
        if (local || self.local_progress) && self.qualified.is_some() && !self.submitted {
            // Ownership transfers once; the outbox retains the evidence for
            // local write retries even after playback advances to another visit.
            self.submitted = true;
            return self.qualified;
        }
        None
    }

    // Once Go has published this visit, a later disconnect cannot turn it
    // back into pending local history, even after a clear or tail eviction.
    pub fn confirmed(&mut self, recent: &[HistoryEntry]) {
        if self.event.starts_with("v3:")
            && recent
                .iter()
                .any(|entry| history_recent::event_key(entry) == ("online", self.event.as_str()))
        {
            self.submitted = true;
        }
    }

    pub fn suspend(&mut self) {
        self.prior = None;
    }
}

fn same_event(left: &HistoryEntry, right: &HistoryEntry) -> bool {
    fn online(origin: Option<&str>) -> bool {
        matches!(origin, None | Some("online"))
    }
    left.id == right.id
        && (left.origin == right.origin
            || left.id.starts_with("v3:")
                && online(left.origin.as_deref())
                && online(right.origin.as_deref()))
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Cache {
    pub snapshot: Option<Arc<Snapshot>>,
    pub snapshot_at: u64,
    pub details: HashMap<String, Detail>,
    // Older local entries contain no progress evidence. Keep them display-only.
    pub local_recent: Arc<Vec<HistoryEntry>>,
    // Rebuilt from the outbox, never from a possibly pre-ACK cache write.
    #[serde(skip)]
    pending_recent: Arc<Vec<HistoryEntry>>,
    #[serde(default)]
    pub history_recent: history_recent::Retained,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Detail {
    pub playlist: Playlist,
    pub refreshed_at: u64,
}

impl Detail {
    pub fn fresh(&self, now: u64, ttl: Duration) -> bool {
        !self.playlist.stale
            && self.playlist.summary.evaluation_ready()
            && self.refreshed_at != 0
            && now
                .checked_sub(self.refreshed_at)
                .is_some_and(|elapsed| elapsed < ttl.as_millis() as u64)
    }
}

impl Cache {
    pub fn snapshot_fresh(&self, now: u64, ttl: Duration) -> bool {
        self.snapshot.is_some()
            && self.snapshot_at != 0
            && now
                .checked_sub(self.snapshot_at)
                .is_some_and(|elapsed| elapsed < ttl.as_millis() as u64)
    }

    pub fn projection(&self, route: &Route, offline: bool) -> Option<Page> {
        match route {
            Route::History
                if self.history_recent.items.is_some()
                    || self.snapshot.is_some()
                    || offline && !self.local_recent.is_empty()
                    || !self.pending_recent.is_empty() =>
            {
                let mut local = self.pending_recent.clone();
                if offline && !self.local_recent.is_empty() {
                    Arc::make_mut(&mut local).extend_from_slice(&self.local_recent);
                }
                Some(pages::recent(&history_recent::rows(
                    self.history_recent.items.as_deref().map(Vec::as_slice),
                    self.snapshot.as_ref().map_or(&[], |s| s.recent.as_slice()),
                    &local,
                )))
            }
            Route::Playlists | Route::Picker(_) => Some(pages::personal_list(
                route,
                &self.snapshot.as_ref()?.playlists,
            )),
            Route::Playlist(id) => {
                let summary = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.playlists.iter().find(|p| p.id == *id));
                if let Some(detail) = self.details.get(id) {
                    let p = &detail.playlist;
                    Some(pages::retained_personal_playlist(
                        summary.unwrap_or(&p.summary),
                        p,
                    ))
                } else {
                    Some(pages::unsaved_playlist(summary?))
                }
            }
            _ => None,
        }
    }

    pub fn accept(&mut self, event: AcceptedPlaylist<'_>, refreshed_at: Option<u64>) {
        match event {
            AcceptedPlaylist::Summaries(list) => {
                self.reconcile(list);
                self.snapshot_mut().playlists = list.to_vec();
            }
            AcceptedPlaylist::Summary {
                summary,
                invalidates_membership,
            } => {
                if summary.invalid_recipe() {
                    self.details.remove(&summary.id);
                } else if let Some(detail) = self.details.get_mut(&summary.id) {
                    detail.playlist.summary.artwork_revision = summary.artwork_revision;
                    if summary.kind == crate::api::library::PlaylistKind::Manual {
                        detail.playlist.summary = summary.clone();
                    }
                    detail.playlist.stale |= invalidates_membership || !summary.evaluation_ready();
                }
                self.upsert_summary(summary);
            }
            AcceptedPlaylist::Complete(playlist) => {
                self.upsert_summary(&playlist.summary);
                let id = playlist.summary.id.clone();
                let refreshed_at = refreshed_at
                    .unwrap_or_else(|| self.details.get(&id).map_or(0, |d| d.refreshed_at));
                self.details.insert(
                    id,
                    Detail {
                        playlist: playlist.clone(),
                        refreshed_at,
                    },
                );
            }
            AcceptedPlaylist::NotReady { summary, stored } => {
                self.upsert_summary(summary);
                if summary.invalid_recipe() {
                    self.details.remove(&summary.id);
                } else if let Some(prior) = self.details.get_mut(&summary.id) {
                    prior.playlist.stale = true;
                } else if let Some(stored) = stored {
                    self.details.insert(
                        summary.id.clone(),
                        Detail {
                            playlist: stored.clone(),
                            refreshed_at: 0,
                        },
                    );
                }
            }
            AcceptedPlaylist::DetailInvalidated(id) => {
                if let Some(detail) = self.details.get_mut(id) {
                    detail.playlist.stale = true;
                }
            }
            AcceptedPlaylist::Deleted(id) => {
                self.details.remove(id);
                self.snapshot_mut().playlists.retain(|p| p.id != id);
            }
        }
    }

    fn snapshot_mut(&mut self) -> &mut Snapshot {
        Arc::make_mut(self.snapshot.get_or_insert_with(Arc::default))
    }

    fn upsert_summary(&mut self, summary: &PlaylistSummary) {
        let known = &mut self.snapshot_mut().playlists;
        if let Some(old) = known.iter_mut().find(|p| p.id == summary.id) {
            *old = summary.clone();
        } else {
            known.push(summary.clone());
        }
        sort_summaries(known);
    }

    pub fn sync_organization(&mut self, accepted: &Snapshot) {
        let cached = self.snapshot_mut();
        cached.layout.clone_from(&accepted.layout);
        cached
            .playlist_played_at
            .clone_from(&accepted.playlist_played_at);
    }

    pub fn sync_recent(&mut self, recent: &[HistoryEntry]) {
        let unmatched = |local: &HistoryEntry| !recent.iter().any(|entry| same_event(entry, local));
        // Confirmation retires an overlay, not the pending upload. Only the
        // matching receipt ACK can retire durable evidence.
        self.retain_local(unmatched);
        let snapshot = self.snapshot_mut();
        if snapshot.recent != recent {
            snapshot.recent = recent.to_vec();
        }
    }

    /// Reconcile exact event identities only. Unmatched legacy rows remain
    /// available offline but never overlay an online account projection.
    pub fn accept_history_recent(&mut self, items: Vec<HistoryEntry>) -> bool {
        let unmatched = |local: &HistoryEntry| !contains_history_event(&items, local);
        let reconciled = self.retain_local(unmatched);
        if self.history_recent.items.as_deref() == Some(&items) {
            return reconciled;
        }
        self.history_recent.items = Some(Arc::new(items));
        true
    }

    fn reconcile(&mut self, list: &[PlaylistSummary]) {
        self.details.retain(|id, detail| {
            let Some(summary) = list.iter().find(|summary| summary.id == *id) else {
                return false;
            };
            if detail.playlist.summary.kind != summary.kind || summary.invalid_recipe() {
                return false;
            }
            detail.playlist.summary.artwork_revision = summary.artwork_revision;
            if detail.playlist.summary != *summary || !summary.evaluation_ready() {
                detail.playlist.stale = true;
                if summary.kind == crate::api::library::PlaylistKind::Manual {
                    detail.playlist.summary = summary.clone();
                }
            }
            true
        });
    }

    fn retain_local(&mut self, keep: impl Fn(&HistoryEntry) -> bool) -> bool {
        let mut changed = false;
        for items in [&mut self.local_recent, &mut self.pending_recent] {
            if items.iter().any(|item| !keep(item)) {
                Arc::make_mut(items).retain(&keep);
                changed = true;
            }
        }
        changed
    }

    pub fn acknowledge(&mut self, receipt: &receipts::Receipt) {
        self.retain_local(|item| history_recent::event_key(item) != receipt.key());
    }

    #[cfg(test)]
    pub fn record(&mut self, play: HistoryEntry) -> bool {
        self.record_entry(play, false)
    }

    pub fn record_pending(&mut self, play: HistoryEntry) -> bool {
        self.record_entry(play, true)
    }

    fn record_entry(&mut self, play: HistoryEntry, pending: bool) -> bool {
        let matches_play = |p: &HistoryEntry| same_event(p, &play);
        if self.local_recent.iter().chain(self.pending_recent.iter()).any(matches_play)
            || self
                .snapshot
                .as_ref()
                .is_some_and(|s| s.recent.iter().any(matches_play))
            // A detached visit may qualify after the REST window first
            // reported it, even when it is outside the raw socket tail.
            || self.history_recent.items.as_ref().is_some_and(|items| contains_history_event(items, &play))
        {
            return false;
        }
        let events = if pending {
            let events = Arc::make_mut(&mut self.pending_recent);
            // Only the latest occurrence per track can appear in Recent.
            // This limit does not apply to the independently stored receipts.
            events.retain(|entry| entry.track.id != play.track.id);
            events
        } else {
            Arc::make_mut(&mut self.local_recent)
        };
        events.insert(0, play);
        events.truncate(history_recent::LIMIT);
        true
    }

    fn fence_history(&mut self, clear: Option<String>) {
        if self.history_recent.clear != clear {
            self.history_recent.items = None;
            if let Some(snapshot) = &mut self.snapshot {
                let snapshot = Arc::make_mut(snapshot);
                snapshot.recent.clear();
                snapshot.playlist_played_at.clear();
            }
            self.history_recent.clear = clear;
        }
    }
}

fn contains_history_event(items: &[HistoryEntry], play: &HistoryEntry) -> bool {
    let event = history_recent::event_key(play);
    items
        .iter()
        .any(|item| history_recent::event_key(item) == event)
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Scope(String);
impl Scope {
    pub fn new(access: &Access) -> Option<Self> {
        let (origin, account) = access.api.authenticated_account(&access.session).ok()?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        hash.update(origin.as_bytes());
        hash.update(&[0]);
        hash.update(account.as_bytes());
        Some(Self(
            hash.finish()
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        ))
    }

    pub fn load(&self) -> Cache {
        let result = storage::open_default_existing(ROOT)
            .map_err(io::Error::from)
            .map(|root| self.load_from(&root));
        match result {
            Ok(cache) => cache,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("Unable to read the account library cache: {error}");
                }
                Cache::default()
            }
        }
    }

    fn load_from(&self, root: &OwnedFd) -> Cache {
        let mut cache = match Self::read_value(root, &self.0) {
            Ok(cache) => cache,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("Unable to read the account library cache: {error}");
                }
                Cache::default()
            }
        };
        let clear = match Self::read_value(root, &self.clear_name()) {
            Ok(clear) => Some(clear),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            // Fail closed on a malformed or inaccessible privacy marker.
            Err(error) => {
                eprintln!("Unable to read the account History clear marker: {error}");
                Some(uuid::Uuid::new_v4().to_string())
            }
        };
        if let Some(snapshot) = &mut cache.snapshot {
            let snapshot = Arc::make_mut(snapshot);
            if !snapshot.layout.valid_projection() {
                snapshot.layout = Default::default();
            }
            snapshot.retain_listed();
        }
        cache.fence_history(clear);
        cache
    }

    fn clear_name(&self) -> String {
        format!("{}.history-clear", self.0)
    }

    /// Caller holds PUBLICATION_GATE. A separate, small durable fence means
    /// neither a staged pre-clear cache write nor immediate logout can bring
    /// the pre-clear server history back from disk.
    pub fn mark_history_cleared(&self, clear: &str) -> io::Result<()> {
        self.mark_history_cleared_at(&storage::open_default(ROOT)?, clear)
    }

    fn mark_history_cleared_at(&self, root: &OwnedFd, clear: &str) -> io::Result<()> {
        Self::write_value(root, &clear, |stage| {
            fs::renameat(root, stage, root, self.clear_name())?;
            Ok(())
        })
    }

    fn read_value<T: serde::de::DeserializeOwned>(root: &OwnedFd, name: &str) -> io::Result<T> {
        let fd = fs::openat(root, name, FLAGS | OFlags::RDONLY, Mode::empty())?;
        let stat = fs::fstat(&fd)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_uid != geteuid().as_raw()
            || stat.st_mode & 0o7777 != 0o600
        {
            return Err(Errno::PERM.into());
        }
        Ok(serde_json::from_reader(BufReader::new(File::from(fd)))?)
    }

    fn write(&self, root: &OwnedFd, cache: &Cache, live: impl Fn() -> bool) -> io::Result<()> {
        if !live() {
            return Ok(());
        }
        Self::write_value(root, cache, |stage| {
            let _publication = PUBLICATION_GATE.lock().unwrap();
            if live() {
                fs::renameat(root, stage, root, &self.0)?;
            }
            Ok(())
        })
    }

    fn write_value<T: Serialize>(
        root: &OwnedFd,
        value: &T,
        publish: impl FnOnce(&str) -> io::Result<()>,
    ) -> io::Result<()> {
        let stage = format!(".{}", uuid::Uuid::new_v4());
        let fd = fs::openat(
            root,
            &stage,
            FLAGS | OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
            FILE_MODE,
        )?;
        let result = (|| {
            let mut file = BufWriter::new(File::from(fd));
            serde_json::to_writer(&mut file, value)?;
            file.flush()?;
            file.get_ref().sync_all()?;
            publish(&stage)?;
            fs::fsync(root)?;
            Ok(())
        })();
        let _ = fs::unlinkat(root, &stage, AtFlags::empty());
        result
    }
}

#[derive(Clone)]
pub(crate) struct Writer {
    live: Arc<AtomicBool>,
    session: Arc<Mutex<crate::api::Session>>,
    updates: watch::Sender<Option<(u64, Cache)>>,
    written: watch::Receiver<(u64, bool)>,
}
impl Writer {
    pub fn start(
        scope: Scope,
        epoch: u64,
        current: Arc<AtomicU64>,
        session: crate::api::Session,
    ) -> Self {
        let session = Arc::new(Mutex::new(session));
        let admitted = session.clone();
        let (updates, mut rx) = watch::channel::<Option<(u64, Cache)>>(None);
        let (done, written) = watch::channel((0, true));
        let live = Arc::new(AtomicBool::new(true));
        let running = live.clone();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let Some((serial, cache)) = rx.borrow_and_update().clone() else {
                    continue;
                };
                let (scope, current, running, admitted) = (
                    scope.clone(),
                    current.clone(),
                    running.clone(),
                    admitted.clone(),
                );
                let result = tokio::task::spawn_blocking(move || {
                    let live = || {
                        running.load(Ordering::SeqCst)
                            && current.load(Ordering::SeqCst) == epoch
                            && !admitted.lock().unwrap().is_revoked()
                    };
                    if !live() {
                        return Ok(());
                    }
                    scope.write(&storage::open_default(ROOT)?, &cache, live)
                })
                .await;
                let saved = matches!(result, Ok(Ok(())));
                if !saved {
                    eprintln!("Unable to persist the account library cache");
                }
                done.send_replace((serial, saved));
            }
        });
        Self {
            live,
            session,
            updates,
            written,
        }
    }
    pub fn rebind(&self, session: crate::api::Session) {
        *self.session.lock().unwrap() = session;
    }

    /// Caller holds PUBLICATION_GATE before the hub state lock.
    pub fn retire(&self) {
        self.live.store(false, Ordering::SeqCst);
    }
    pub fn publish(&self, cache: &Cache) {
        self.updates.send_modify(|state| {
            let serial = state.as_ref().map_or(1, |(last, _)| last + 1);
            *state = Some((serial, cache.clone()));
        });
    }
    pub async fn flush(mut self) -> bool {
        let target = self
            .updates
            .borrow()
            .as_ref()
            .map_or(0, |(serial, _)| *serial);
        self.written
            .wait_for(|(serial, _)| *serial >= target)
            .await
            .is_ok_and(|done| done.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn play(id: &str, played_at: &str) -> HistoryEntry {
        HistoryEntry {
            id: id.into(),
            played_at: played_at.into(),
            origin: None,
            received_at: None,
            track: serde_json::from_value(serde_json::json!({
                "kind":"track", "id":"same-track", "name":"Song", "artists":[], "genres":[],
                "album_id":"", "album_name":"", "album_type":"", "release_date":"", "relation":"",
                "duration_ms":0, "disc_number":0, "track_number":0, "has_audio":false, "coverage":{"tracks":0,"inLibrary":0,"albums":0}
            }))
            .unwrap(),
            metadata_missing: true,
        }
    }

    #[test]
    fn qualification_counts_only_movement_within_one_decoder_run() {
        let mut progress = Listening::default();
        assert!(progress.observe("one", Some((1, 1_000)), false).is_none());
        assert!(progress.observe("one", Some((1, 11_000)), false).is_none());
        progress.suspend();
        assert!(progress.observe("one", Some((2, 90_000)), true).is_none());
        assert!(progress.observe("one", Some((2, 110_000)), true).is_none());
        let evidence = progress.observe("one", Some((2, 110_001)), true).unwrap();
        assert_eq!(evidence.progressed_ms, 30_001);
        assert!(progress.observe("one", Some((2, 120_000)), true).is_none());
        assert!(progress.observe("two", Some((2, 120_010)), true).is_none());
        assert!(progress.observe("two", Some((2, 151_010)), false).is_none());
        let first = progress.qualified.unwrap();
        assert_eq!(first.progressed_ms, 31_000);
        assert_eq!(
            progress.observe("two", Some((2, 199_000)), true),
            Some(first)
        );
    }

    #[test]
    fn late_detach_after_clear_does_not_restage_an_observed_visit() {
        let event = "v3:attached";
        let mut listening = Listening::default();
        assert!(listening.observe(event, Some((1, 0)), false).is_none());
        assert!(listening.observe(event, Some((1, 31_000)), false).is_none());
        let mut row = play(event, "2026-03-01T00:00:00Z");
        row.origin = Some("offline".into());
        listening.confirmed(std::slice::from_ref(&row));
        assert!(!listening.submitted);
        row.origin = None;
        listening.confirmed(&[row]);
        listening.confirmed(&[]);
        assert!(listening.observe(event, Some((1, 35_000)), true).is_none());
        assert!(listening.observe("v3:repeat", Some((1, 0)), true).is_none());
        assert!(
            listening
                .observe("v3:repeat", Some((1, 31_000)), true)
                .is_some()
        );
    }

    #[test]
    fn detached_progress_can_qualify_after_reattaching_the_same_visit() {
        let mut progress = Listening::default();
        assert!(progress.observe("visit", Some((1, 0)), false).is_none());
        assert!(
            progress
                .observe("visit", Some((1, 10_000)), false)
                .is_none()
        );
        assert!(progress.observe("visit", Some((1, 25_000)), true).is_none());
        let evidence = progress.observe("visit", Some((1, 35_000)), false).unwrap();
        assert_eq!(evidence.progressed_ms, 35_000);
        assert!(
            progress
                .observe("visit", Some((1, 45_000)), false)
                .is_none()
        );
        assert!(progress.observe("other", Some((2, 0)), false).is_none());
        assert!(
            progress
                .observe("other", Some((2, 51_000)), false)
                .is_none()
        );
    }

    #[test]
    fn legacy_rows_are_retained_only_for_offline_display_after_refresh() {
        let mut cache = Cache::default();
        let mut old = play("old", "2026-06-10T10:00:00Z");
        old.origin = Some("offline".into());
        assert!(cache.record(old.clone()));
        assert!(cache.accept_history_recent(vec![]));
        assert!(
            cache
                .projection(&Route::History, false)
                .unwrap()
                .rows
                .is_empty()
        );
        let offline = cache.projection(&Route::History, true).unwrap();
        assert_eq!(offline.rows.len(), 1);
        assert!(cache.accept_history_recent(vec![old]));
        assert!(cache.local_recent.is_empty());
    }

    #[test]
    fn history_projection_collapses_repeated_track_after_event_reconciliation() {
        let first = play("event-1", "2026-06-10T10:00:00Z");
        let second = play("event-2", "2026-06-10T10:01:00.001Z");
        let cache = Cache {
            local_recent: Arc::new(vec![first.clone(), second.clone()]),
            ..Cache::default()
        };
        assert_eq!(
            history_recent::rows(None, std::slice::from_ref(&first), &cache.local_recent),
            vec![second]
        );
    }

    #[test]
    fn v3_online_event_and_offline_completion_merge_with_omitted_origin() {
        let mut local = play("v3:shared-visit", "2026-06-10T10:00:00Z");
        local.origin = Some("online".into());
        let server = play("v3:shared-visit", "2026-06-10T10:00:01Z");
        let distinct = play("v3:another-visit", "2026-06-10T10:02:00Z");
        let mut cache = Cache::default();
        assert!(cache.record(local.clone()));
        assert!(cache.record(distinct.clone()));
        cache.sync_recent(std::slice::from_ref(&server));
        assert!(!cache.record(server.clone()));
        assert_eq!(
            cache.local_recent.as_slice(),
            std::slice::from_ref(&distinct)
        );
        cache.sync_recent(&[]);
        assert_eq!(cache.local_recent.as_slice(), [distinct]);

        let mut local_only = play("v3:shared-visit", "2026-06-10T10:03:00Z");
        local_only.origin = Some("offline".into());
        assert!(cache.record(local_only));
    }

    #[test]
    fn recent_scope_uses_the_exact_origin_and_immutable_principal() {
        use crate::{
            api::{Api, Origin},
            personal_bridge::PersonalHub,
        };
        let access = |port| {
            let api = Arc::new(
                Api::new(Origin::parse(&format!("http://127.0.0.1:{port}")).unwrap()).unwrap(),
            );
            Access {
                epoch: 1,
                session: api.test_session(),
                api,
                offline: false,
                personal: PersonalHub::default().access(),
            }
        };
        let mut a = access(8081);
        let first = Scope::new(&a);
        assert!(first.is_some());
        a.session.account_id = "other mutable summary".into();
        assert!(first == Scope::new(&a));
        assert!(first != Scope::new(&access(8082)));
    }

    #[test]
    fn recent_clear_fences_an_old_disk_write_without_dropping_other_local_state() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let dir = storage::open_private(&root).unwrap();
        let scope = Scope("clear-account".into());
        let server = play("server-event", "2026-06-10T10:00:00Z");
        let local = play("unsynced-event", "2026-06-10T10:01:00Z");
        let mut cache = Cache::default();
        cache.sync_recent(std::slice::from_ref(&server));
        assert!(cache.record(local.clone()));
        cache.history_recent.items = Some(Arc::new(vec![server]));
        scope.write(&dir, &cache, || true).unwrap();
        assert!(scope.load_from(&dir).history_recent.items.is_some());
        scope.mark_history_cleared_at(&dir, "new-clear").unwrap();
        scope.write(&dir, &cache, || true).unwrap(); // Older writer won its rename after clear.
        let mut restored = scope.load_from(&dir);
        assert!(restored.history_recent.items.is_none());
        assert!(restored.snapshot.as_ref().unwrap().recent.is_empty());
        assert_eq!(restored.local_recent.as_slice(), [local]);
        let fresh = play("post-clear", "2026-06-10T10:02:00Z");
        restored.history_recent.items = Some(Arc::new(vec![fresh.clone()]));
        scope.write(&dir, &restored, || true).unwrap();
        assert_eq!(
            scope
                .load_from(&dir)
                .history_recent
                .items
                .unwrap()
                .as_slice(),
            [fresh]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retired_write_cannot_replace_last_good_or_leak_to_another_scope() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let dir = storage::open_private(&root).unwrap();
        let scope = Scope("first-account".into());
        let other = Scope("other-account".into());
        let mut cache = Cache {
            snapshot_at: 42,
            ..Cache::default()
        };
        scope.write(&dir, &cache, || true).unwrap();
        cache.snapshot_at = 99;
        let checked = Cell::new(false);
        scope
            .write(&dir, &cache, || !checked.replace(true))
            .unwrap();
        assert_eq!(scope.load_from(&dir).snapshot_at, 42);
        assert_eq!(other.load_from(&dir).snapshot_at, 0);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
}
