//! Playback room actor. The socket binding fences messages; only device ownership
//! authorizes the native executor. Early native starts use their own admission
//! and never consume the optimistic controller state.
use super::{
    DeviceCommand, Engine, PlayerView, QueueEntryView, Reply, artist_subtitle, context_kind,
    metadata_id, native, online_credit_views,
};
use crate::{
    DeviceRow,
    audio_input::AudioInput,
    offline,
    personal::{Command as PersonalCommand, Update as PersonalUpdate},
    playback_sync::{Projection, interrupts_play, matches_play_selection},
    player::{self, Action, LocalQueue},
    socket::{self, Claim, Event, EventKind, Generation, Link, State},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const EVENT_DRAIN_LIMIT: usize = 16;
const PLAY_START_LIMIT: Duration = Duration::from_secs(5);
const MEDIA_READ_BACKOFF: Duration = Duration::from_millis(250);

fn online_load_failure(err: crate::api::ApiError) -> native::LoadFailure {
    use native::LoadFailure;
    // A retired session is not an execution outcome. Once the read budget
    // is exhausted on a live binding, however, settle even a network failure.
    if err.cancels_media() {
        LoadFailure::Interrupted
    } else if err.identifies_unavailable_audio() {
        LoadFailure::Media
    } else {
        LoadFailure::Playback
    }
}

async fn load_media(
    api: &Arc<crate::api::Api>,
    session: &crate::api::Session,
    verify_slot: Arc<tokio::sync::Semaphore>,
    track_id: &str,
    portable_only: bool,
) -> native::MediaLoad {
    use native::{LoadFailure, MediaLoad};
    if portable_only {
        return match offline::read_verified(
            api.clone(),
            session.clone(),
            verify_slot,
            track_id.into(),
            || OfflineStore::open_existing()?.ok_or(offline::Error::NotDownloaded),
        )
        .await
        {
            Ok((_, input)) => MediaLoad::Ready(input.source),
            Err(offline::Error::NotDownloaded) => MediaLoad::Failed(LoadFailure::Offline),
            Err(offline::Error::Cancelled | offline::Error::Offline) => {
                MediaLoad::Failed(LoadFailure::Interrupted)
            }
            Err(offline::Error::UnsupportedAudio | offline::Error::InvalidMedia) => {
                MediaLoad::Failed(LoadFailure::Media)
            }
            Err(_) => MediaLoad::Failed(LoadFailure::Playback),
        };
    }
    let mode = session.network_changes();
    let stamp = *mode.borrow();
    let mut result = offline::online_media(api, session, verify_slot.clone(), track_id).await;
    if result.as_ref().is_err_and(|e| e.can_retry_offline_read()) {
        tokio::time::sleep(MEDIA_READ_BACKOFF).await;
        if *mode.borrow() != stamp {
            return MediaLoad::Failed(LoadFailure::Interrupted);
        }
        result = offline::online_media(api, session, verify_slot, track_id).await;
    }
    match result {
        Ok(media) => MediaLoad::Ready(media.source),
        Err(err) => MediaLoad::Failed(online_load_failure(err)),
    }
}

fn device_kind_glyph(kind: socket::DeviceKind) -> &'static str {
    match kind {
        socket::DeviceKind::Desktop => "desktop-output",
        socket::DeviceKind::Mobile => "mobile-output",
        socket::DeviceKind::Neutral => "neutral-output",
    }
}

#[cfg(test)]
#[test]
fn picker_glyphs_follow_roster_kind_not_names_or_ids() {
    let devices: Vec<socket::Device> = serde_json::from_str(
        r#"[
            {"deviceId":"a","name":"Phone","canPlay":true,"deviceKind":"desktop"},
            {"deviceId":"b","name":"Desktop","canPlay":true,"deviceKind":"mobile"},
            {"deviceId":"c","name":"Phone","canPlay":true,"deviceKind":"television"},
            {"deviceId":"d","name":"Desktop","canPlay":true}
        ]"#,
    )
    .unwrap();
    assert_eq!(
        devices
            .iter()
            .map(|device| device_kind_glyph(device.device_kind))
            .collect::<Vec<_>>(),
        [
            "desktop-output",
            "mobile-output",
            "neutral-output",
            "neutral-output"
        ]
    );
}

fn cycle_repeat(repeat: socket::Repeat) -> player::Repeat {
    match repeat {
        socket::Repeat::Off => player::Repeat::All,
        socket::Repeat::All => player::Repeat::One,
        socket::Repeat::One => player::Repeat::Off,
    }
}

#[derive(Default)]
pub(super) struct Online {
    pub projection: Projection,
    transport: Option<Generation>,
    personal_generation: Option<Generation>,
    connection_id: String,
    pub detached: bool,
    pub(super) detached_owner: bool,
    // The room snapshot was confirmed while the native output was private.
    deferred_snapshot: bool,
    interrupted_route: Option<socket::ReattachBasis>,
    pub superseded: bool,
    gap: bool,
    repair_sent: bool,
    refresh_at: Option<Instant>,
    return_offered: Option<socket::Cursor>,
    claim_pending: Option<PendingClaim>,
    picker_transfer: Option<PickerTransfer>,
    clock_offset_ms: Option<i64>,
    pub(super) result_status: &'static str,
    pub native: native::NativeV3,
    primary: Option<(native::MediaRequest, tokio::task::JoinHandle<()>)>,
    preview: Option<(native::MediaRequest, tokio::task::JoinHandle<()>)>,
    completed_media: [Option<(native::MediaRequest, native::MediaLoad)>; 2],
    start_load: Option<PlayStartLoad>,
    start_load_adopted: Option<(u64, native::MediaRequest)>,
}

struct PlayStartLoad {
    token: u64,
    transport: Generation,
    start: socket::PlayStart,
    deadline: Instant,
    local_only: bool,
    committing: bool,
    task: tokio::task::JoinHandle<()>,
}

struct PickerTransfer {
    id: String,
    target: String,
    transport: Generation,
    session_id: String,
    owner_generation: u64,
    issued_revision: u64,
    settled_revision: Option<u64>,
    visit: PrivateVisit,
    accepted_offer: Option<Arc<AtomicBool>>,
}

impl Drop for PickerTransfer {
    fn drop(&mut self) {
        if let Some(permit) = &self.accepted_offer {
            permit.store(false, Ordering::Release);
        }
    }
}

#[derive(PartialEq, Eq)]
struct PrivateVisit {
    operation: u64,
    local_revision: u64,
    local_queue_instance: u64,
    saved: bool,
    detached_cursor: Option<(u64, Option<String>, bool)>,
}

struct PendingClaim {
    id: String,
    deadline: Instant,
    target: socket::Cursor,
    origin: socket::ReattachBasis,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(socket::MAX_SAFE_INTEGER as u128) as u64
}

impl Online {
    pub fn visible(&self) -> Option<&State> {
        self.projection.projected()
    }
    pub fn is_owner(&self, device: &str) -> bool {
        self.projection
            .owner()
            .and_then(|owner| owner.device_id.as_deref())
            == Some(device)
    }
    pub fn reconciling_claim(&self) -> bool {
        self.claim_pending.is_some()
    }
    fn playing_route(&self) -> Option<socket::ReattachBasis> {
        let shared = &self.projection.confirmed()?.cursor;
        let local = self.native.cursor()?;
        if shared.desired_playing
            && local.key == shared.key
            && local.occurrence == shared.occurrence
        {
            return self.projection.reattach_basis();
        }
        None
    }
    fn reachable_output(&self) -> Option<&socket::Device> {
        let owner = self.projection.owner()?.device_id.as_deref()?;
        socket::playable_device(self.projection.devices(), owner)
    }
    pub(super) fn owns_output(&self, device: &str) -> bool {
        self.reachable_output()
            .is_some_and(|row| row.device_id == device)
    }
    fn server_time_ms(&self) -> Option<u64> {
        self.clock_offset_ms
            .map(|offset| now_ms().saturating_add_signed(offset))
    }
    pub fn wants_pause(&self, device: &str) -> bool {
        // A reserved lease is not a selection. Failed execution doesn't change
        // the canonical cursor either; offer Resume on the still-bound output.
        let Some(output) = self.reachable_output() else {
            return false;
        };
        if let Some(pending) = &self.claim_pending {
            return pending.target.desired_playing;
        }
        if self.native.can_defer_trial_pause() {
            return true;
        }
        let Some(state) = self.visible().filter(|p| p.cursor.desired_playing) else {
            return false;
        };
        if self.projection.transport_pending() {
            return true;
        }
        if output.device_id == device {
            self.native.failure(&state.cursor).is_none()
        } else {
            !self.projection.remote_stalled(self.server_time_ms())
        }
    }
    pub fn cancel_loads(&mut self) {
        self.interrupted_route = None;
        self.completed_media = Default::default();
        self.start_load_adopted = None;
        self.cancel_start_load(None);
        for (_, task) in self.primary.take().into_iter().chain(self.preview.take()) {
            task.abort();
        }
    }
    fn cancel_start_load(&mut self, id: Option<&str>) {
        if self
            .start_load
            .as_ref()
            .is_some_and(|load| id.is_none_or(|id| id == load.start.command_id))
            && let Some(load) = self.start_load.take()
        {
            load.task.abort();
        }
    }
    fn cancel(&mut self, request: &native::MediaRequest) {
        if self
            .start_load_adopted
            .as_ref()
            .is_some_and(|(_, adopted)| adopted == request)
        {
            self.start_load_adopted = None;
        }
        let slot = if request.preview {
            &mut self.preview
        } else {
            &mut self.primary
        };
        if slot.as_ref().is_some_and(|(r, _)| r == request)
            && let Some((_, task)) = slot.take()
        {
            task.abort();
        }
    }
}

impl Engine {
    fn transport_generation(&self) -> Option<Generation> {
        let generation = self.online.transport?;
        (self.network_allowed() && self.link() == Link::Connected(generation)).then_some(generation)
    }
    pub(super) fn online_generation(&self) -> Option<Generation> {
        (!self.online.gap)
            .then_some(self.transport_generation())
            .flatten()
    }
    pub(super) fn disconnect_personal(&mut self) {
        if let Some(generation) = self.online.personal_generation.take() {
            self.personal.disconnect(self.epoch, generation);
        }
    }
    pub(super) fn send_personal(
        &self,
        epoch: u64,
        generation: Generation,
        command: &PersonalCommand,
    ) {
        if epoch != self.epoch
            || self.transport_generation() != Some(generation)
            || self.online.personal_generation != Some(generation)
        {
            return;
        }
        if matches!(command, PersonalCommand::SyncPlaylist { .. }) {
            self.personal
                .send_playlist_sync(epoch, generation, command, || {
                    self.socket.as_ref().is_some_and(|s| {
                        s.personal_playlist_sync(
                            epoch,
                            generation,
                            command,
                            self.personal.access(),
                            self.shared_epoch.clone(),
                        )
                        .is_ok()
                    })
                });
        } else if matches!(command, PersonalCommand::SetPlaylistRules { .. })
            || !self.personal.authorizes(epoch, generation, command)
            || !self
                .socket
                .as_ref()
                .is_some_and(|s| s.personal(generation, command).is_ok())
        {
            self.personal.refused(epoch, generation);
        }
    }
    pub(super) fn send_quick_add(&self, ticket: super::QuickAddTicket) {
        let access = self.personal.access();
        if !self.current()
            || self.epoch != ticket.epoch
            || self.transport_generation() != Some(ticket.generation)
            || self.online.personal_generation != Some(ticket.generation)
            || !self.socket.as_ref().is_some_and(|socket| {
                self.personal.admit_quick_add(&ticket, || {
                    socket
                        .personal_quick_add(
                            access.clone(),
                            ticket.clone(),
                            self.shared_epoch.clone(),
                        )
                        .is_ok()
                })
            })
        {
            access.quick_cancel(&ticket);
        }
    }
    pub(super) fn send_rules_edit(
        &self,
        observed: super::PersonalStatus,
        prior: &crate::personal::RulesBasis,
        command: &PersonalCommand,
    ) -> bool {
        let generation = observed.generation;
        let (Some(account), Some(socket)) = (&self.account, &self.socket) else {
            return false;
        };
        if self.transport_generation() != Some(generation)
            || self.online.personal_generation != Some(generation)
        {
            return false;
        }
        let mode = *account.session.network_changes().borrow();
        self.personal
            .admit_rules_edit(observed.epoch, generation, prior, command, || {
                socket.personal_order(generation, mode, command).is_ok()
            })
    }

    pub(super) fn send_playlist_order(
        &self,
        observed: super::PersonalStatus,
        mode_stamp: u64,
        command: &PersonalCommand,
    ) -> bool {
        let generation = observed.generation;
        let (Some(account), Some(socket)) = (&self.account, &self.socket) else {
            return false;
        };
        if self.transport_generation() != Some(generation)
            || self.online.personal_generation != Some(generation)
            || !socket.events.is_empty()
        {
            return false;
        }
        let mode = *account.session.network_changes().borrow();
        mode == mode_stamp
            && self.personal.admit_move(observed, command, || {
                socket
                    .personal_order(generation, mode_stamp, command)
                    .is_ok()
            })
    }
    fn repair(&mut self, generation: Generation) {
        self.cancel_play_start(None);
        if !self.online.repair_sent
            && self
                .socket
                .as_ref()
                .is_some_and(|socket| socket.sync(generation).is_ok())
        {
            self.online.repair_sent = true;
        }
    }
    pub(super) fn drain_online_events(&mut self, first: Option<Event>) {
        if self
            .online
            .transport
            .is_some_and(|g| self.link() != Link::Connected(g))
        {
            self.leave_link();
        }
        if let Some(event) = first {
            self.apply_event(event);
        }
        for _ in 0..EVENT_DRAIN_LIMIT {
            let Some(event) = self.socket.as_mut().and_then(|s| s.events.try_recv().ok()) else {
                break;
            };
            self.apply_event(event);
        }
        self.finish_picker_transfer();
        self.restore_shared_transport();
        self.apply_completed_media();
    }

    pub(super) fn abandon_interrupted_route(&mut self) {
        self.online.interrupted_route = None;
    }

    fn can_restore_interrupted_route(&self, shared: &State) -> bool {
        let online = &self.online;
        let (Some(basis), Some(cursor), Some(owner), Some(local)) = (
            &online.interrupted_route,
            online.native.cursor(),
            online.projection.owner(),
            online.native.state(),
        ) else {
            return false;
        };
        let same_tenure = owner.generation == basis.generation
            && online.projection.revision() == basis.revision
            && online.owns_output(&self.device_id);
        let follows_handoff = owner.generation > basis.generation
            && online.reachable_output().is_some()
            && !online.owns_output(&self.device_id);
        online.projection.session_id() == Some(basis.session_id.as_str())
            && (same_tenure || follows_handoff)
            && shared.cursor.occurrence == basis.occurrence
            && cursor.key == shared.cursor.key
            && cursor.occurrence == shared.cursor.occurrence
            && local.queue == shared.queue
            && online.native.failure(cursor) == Some(native::LoadFailure::Offline)
    }

    fn restore_shared_transport(&mut self) {
        // Rejoin when private state is an identical pause, or an untouched
        // shared visit was interrupted and has no portable source. The latter
        // follows the confirmed output, never selecting or replaying a command.
        if self.online.detached_owner
            && self.online.picker_transfer.is_none()
            && self.local_store.is_none()
            && let Some(generation) = self.online_generation()
            && (self.online.reachable_output().is_some()
                || socket::playable_device(self.online.projection.devices(), &self.device_id)
                    .is_some())
            && let (Some(shared), Some(audio)) = (self.online.projection.confirmed(), &self.audio)
            && (self.online.native.can_yield_paused(shared, audio)
                || self.can_restore_interrupted_route(shared))
            && let Some(socket) = &self.socket
            && socket.when_ingress_caught_up(generation, || {
                // Commit the route change before releasing the ingress gate;
                // only the actor can apply another event or drive the native.
                self.online.detached = false;
                self.online.detached_owner = false;
            })
        {
            self.retire_private_audio();
            // Clear the retired native failure and bind to confirmed intent,
            // never to the optimistic controller or detached cursor.
            self.drive_native(NativeEvent::Snapshot);
        }
    }

    pub(super) fn leave_link(&mut self) {
        // Never export a speculative run as a detached visit or reattach claim.
        self.cancel_play_start(None);
        let departed = self.online.transport.take();
        self.online.deferred_snapshot = false;
        self.disconnect_personal();
        self.online.return_offered = None;
        // A visit may have advanced again while the opening snapshot was in flight.
        // Keep the accepted basis across another drop, never an unapplied write.
        let interrupted = self
            .online
            .claim_pending
            .take()
            .map(|pending| pending.origin);
        self.online.picker_transfer = None;
        self.online.clock_offset_ms = None;
        self.online.result_status = "";
        self.online.repair_sent = false;
        self.online.refresh_at = None;
        if let Some(generation) = departed {
            let link = self.link();
            let demoted = self
                .socket
                .as_ref()
                .and_then(|socket| socket.last_owner(generation))
                == Some(false);
            let eligible = link != Link::Superseded
                && self
                    .account
                    .as_ref()
                    .is_some_and(|a| !a.session.is_revoked());
            if eligible && !self.private_audio() {
                self.online.detached_owner = !self.online.gap
                    && !demoted
                    && self.online.owns_output(&self.device_id)
                    && self
                        .online
                        .native
                        .state()
                        .is_some_and(|state| !state.queue.is_empty());
                self.online.detached = self.online.detached_owner;
                if self.online.detached_owner {
                    if !self.offline {
                        self.online.interrupted_route =
                            interrupted.or_else(|| self.online.playing_route());
                    }
                    // The current run still owns its final PCM sample here.
                    // The very next detached tick (or a queued event) may
                    // advance at EOF and replace that occurrence.
                    self.record_local_listening();
                } else {
                    self.isolate_confirmed_follower();
                }
            } else if !eligible
                && !self
                    .account
                    .as_ref()
                    .is_some_and(|a| !a.session.is_revoked() && self.private_audio())
            {
                self.retire_private_audio();
            }
        }
        self.online.projection.clear_pending();
        if departed.is_some() {
            self.publish_access();
        }
    }
    fn isolate_confirmed_follower(&mut self) {
        self.retire_saved_claim();
        self.stop();
        self.online.detached_owner = false;
        self.online.detached = false;
        if let (Some(session), Some(state), Some(position_ms), Some(audio)) = (
            self.online.projection.session_id(),
            self.online.projection.confirmed(),
            self.online.projection.confirmed_position_ms(),
            &mut self.audio,
        ) {
            self.online
                .native
                .isolate_follower(session, state, position_ms, audio);
            self.online.detached = true;
            self.online.gap = false; // repair only applies to the retired binding
        }
    }
    fn apply_event(&mut self, event: Event) {
        let generation = event.generation;
        // A handshake requests a fresh, actor-serialized claim; a polling watch
        // can lose the final local action or EOF immediately before a reconnect.
        if let EventKind::ClaimRequested(reply) = event.kind {
            if self.network_allowed() {
                self.drive_native(NativeEvent::Tick);
                let claim = self.current_claim();
                self.online.return_offered = claim.return_cursor.clone();
                if let (Some(cursor), Some(audio)) = (&claim.return_cursor, &self.audio) {
                    self.online.native.witness_claim_cursor(cursor, audio);
                }
                let _ = reply.send(claim);
            }
            return;
        }
        if self.link() != Link::Connected(generation) {
            if self.link() != Link::Superseded
                && !self.private_audio()
                && self
                    .account
                    .as_ref()
                    .is_some_and(|a| !a.session.is_revoked())
                && self.socket.as_ref().and_then(|s| s.last_owner(generation)) == Some(false)
                && let EventKind::Snapshot(snapshot) = event.kind
                && self.online.projection.apply_snapshot(snapshot).applied()
            {
                // A losing first snapshot is still confirmed data even if
                // the socket closes before the actor installs its binding.
                self.isolate_confirmed_follower();
                self.online.projection.clear_pending();
                self.publish_access();
            }
            return;
        }
        let stamp = event.personal_stamp;
        match event.kind {
            EventKind::Snapshot(snapshot) => {
                let fresh = self.online.transport != Some(generation);
                let owns = snapshot.owner.device_id.as_deref() == Some(self.device_id.as_str())
                    && socket::playable_device(&snapshot.devices, &self.device_id).is_some();
                let outcome = self.online.projection.apply_snapshot(snapshot.clone());
                if outcome.needs_sync() {
                    self.online.gap = true;
                    self.repair(generation);
                }
                if !outcome.applied() {
                    return;
                }
                self.cancel_play_start(None);
                self.online.gap = false;
                self.online.result_status = "";
                self.online.repair_sent = false;
                self.online.refresh_at = None;
                self.online.claim_pending = None;
                // A fresh user decision during the handshake retires the interrupted
                // route. Otherwise follow the room, including a real handoff to a peer.
                let offered = fresh.then(|| self.online.return_offered.take()).flatten();
                let returning = offered.is_some()
                    && self.local_store.is_none()
                    && self.online.interrupted_route.take().is_some();
                if returning {
                    self.online.detached_owner = false;
                }
                let private = self.private_audio();
                if !private {
                    self.online.detached = false;
                    self.online.detached_owner = false;
                }
                if fresh {
                    self.online.picker_transfer = None;
                    // A valid auth probe alone does not establish account connectivity.
                    self.recovery = Default::default();
                    self.disconnect_personal();
                    self.online.transport = Some(generation);
                    self.online
                        .connection_id
                        .clone_from(&snapshot.connection_id);
                    self.online.personal_generation = Some(generation);
                    self.personal.begin(self.epoch, generation);
                }
                self.update_bulk_device();
                if private {
                    self.online.deferred_snapshot = true;
                    if fresh {
                        self.publish_access();
                    }
                    return;
                }
                // Ordinary progress is already in the opening snapshot. Reconcile
                // only a new visit that started while the reply was in flight.
                if owns
                    && returning
                    && offered.as_ref() == Some(&snapshot.player.cursor)
                    && let Some(cursor) = self.advanced_cursor(&snapshot)
                    && self.begin_claim_reconcile(generation, &snapshot, cursor)
                {
                    self.publish_access();
                    return;
                }
                self.drive_native(NativeEvent::Snapshot);
                if fresh {
                    self.publish_access();
                }
            }
            EventKind::ClaimRequested(_) => unreachable!(),
            _ if self.online.transport != Some(generation) => return,
            EventKind::State(update) => {
                let command = update.command.clone();
                let cursor_changed = update.delta.cursor.is_some();
                let revision = update.revision;
                if !self.online.gap {
                    let outcome = self.online.projection.apply_state(update);
                    if outcome.needs_sync() {
                        self.online.gap = true;
                        self.repair(generation);
                        self.drive_native(NativeEvent::Tick);
                    } else if outcome.applied() && self.online.projection.revision() == revision {
                        if cursor_changed {
                            self.online.result_status = "";
                        }
                        if cursor_changed
                            || command.as_ref().is_some_and(|c| interrupts_play(&c.action))
                        {
                            self.confirm_play_start_load(command.as_ref());
                        }
                        if cursor_changed && let Some(command) = &command {
                            self.submit_trial_pause(generation, command);
                        }
                        if cursor_changed
                            && (self.online.claim_pending.take().is_some()
                                || self.online.deferred_snapshot)
                        {
                            // Open on the confirmed snapshot plus this cursor, not the
                            // old intent from before an explicit Play left private
                            // playback. A cursor also supersedes pending claim repair.
                            self.drive_native(NativeEvent::OpeningState(command.as_ref()));
                        } else {
                            // Recovery can acknowledge a Play/Jump with a
                            // metadata echo; only its generation snapshot
                            // authorizes the new cursor or any native start.
                            let executable = command.as_ref().filter(|command| {
                                cursor_changed
                                    || !matches!(
                                        command.action,
                                        socket::Action::Play { .. } | socket::Action::Jump { .. }
                                    )
                            });
                            self.drive_native(NativeEvent::State(executable));
                        }
                        if self
                            .online
                            .start_load
                            .as_ref()
                            .is_some_and(|load| load.committing)
                        {
                            // The committed run chose a different, ready source.
                            self.online.cancel_start_load(None);
                        }
                    }
                }
            }
            EventKind::Execute(execute) => {
                if !self.online.gap
                    && self.online.projection.revision() == execute.revision
                    && self
                        .online
                        .projection
                        .owner()
                        .is_some_and(|owner| owner.generation == execute.generation)
                    && self.online.owns_output(&self.device_id)
                {
                    // Play may have retired private audio but been rejected without a
                    // cursor echo. Bind the confirmed visit before executing Next/Seek.
                    if self.online.claim_pending.take().is_some() || self.online.deferred_snapshot {
                        self.drive_native(NativeEvent::Snapshot);
                    }
                    self.cancel_play_start(None);
                    self.drive_native(NativeEvent::Execute(&execute.command));
                }
            }
            EventKind::PlayStart(start) => self.begin_play_start(generation, start, false),
            EventKind::PlayStartCancel(cancel) => {
                if self
                    .online
                    .projection
                    .owner()
                    .is_some_and(|owner| owner.generation == cancel.generation)
                {
                    self.cancel_play_start(Some(&cancel.command_id));
                }
            }
            EventKind::Observation(update) => {
                let playing = update.observation.status == socket::ObservationStatus::Playing;
                let outcome = self.online.projection.apply_observation(update);
                if outcome.applied() && playing {
                    self.online.result_status = "";
                }
                if outcome.needs_sync() {
                    self.online.gap = true;
                    self.repair(generation);
                    self.drive_native(NativeEvent::Tick);
                }
            }
            EventKind::Ownership(update) => {
                let owned = self.online.owns_output(&self.device_id);
                let reachable = self.online.reachable_output().is_some();
                let outcome = self.online.projection.apply_ownership(update);
                if outcome.needs_sync() {
                    self.online.gap = true;
                    self.repair(generation);
                }
                if outcome.applied() {
                    if reachable != self.online.reachable_output().is_some() {
                        self.online.result_status = "";
                    }
                    self.update_bulk_device();
                    let owns = self.online.owns_output(&self.device_id);
                    if owned && !owns {
                        self.cancel_play_start(None);
                        self.online.claim_pending = None;
                    }
                    // A same-tenure roster rebind has no new player snapshot.
                    // Re-admit only the already-confirmed visit on that binding.
                    self.drive_native(if owns && !owned {
                        NativeEvent::Snapshot
                    } else {
                        NativeEvent::Tick
                    });
                }
            }
            EventKind::Offer(offer) => {
                // Acceptance means we can assume the role, not that audio can
                // start. Native initialization opens devices only after commit.
                if self.network_allowed() && self.audio.is_some() {
                    if self.private_audio() {
                        self.accept_private_picker_offer(generation, offer);
                    } else if let Some(socket) = &self.socket {
                        let _ = socket.accept(generation, offer);
                    }
                }
            }
            EventKind::Result(result) => {
                if result.status.is_terminal() {
                    self.cancel_play_start(Some(&result.id));
                }
                if self
                    .online
                    .claim_pending
                    .as_ref()
                    .is_some_and(|p| p.id == result.id)
                {
                    // The matching or corrective snapshot is the authoritative
                    // response. Do not publish or execute a terminal echo twice.
                    return;
                }
                let is_select = matches!(
                    self.online.projection.pending_action(&result.id),
                    Some(socket::Action::Select { .. })
                );
                let current = self.online.projection.current_result(&result);
                let applied = self.online.projection.apply_result(result.clone());
                if let Some(pending) = self.online.picker_transfer.as_mut()
                    && pending.id == result.id
                    && pending.settled_revision.is_none()
                    && result.revision >= pending.issued_revision
                    && result.status.is_terminal()
                {
                    if applied
                        && matches!(
                            result.status,
                            socket::ResultStatus::Applied | socket::ResultStatus::Satisfied
                        )
                    {
                        pending.settled_revision = Some(result.revision);
                    } else {
                        self.online.picker_transfer = None;
                    }
                }
                if applied && current {
                    self.online.result_status = match result.status {
                        socket::ResultStatus::Failed | socket::ResultStatus::Unavailable
                            if is_select =>
                        {
                            "Could not switch playback output."
                        }
                        socket::ResultStatus::Failed => "Playback could not be changed.",
                        socket::ResultStatus::Unavailable
                            if self.online.reachable_output().is_none() =>
                        {
                            "No playback output is connected."
                        }
                        socket::ResultStatus::Unavailable => "Playback could not be changed.",
                        _ => "",
                    };
                }
                if matches!(
                    result.status,
                    socket::ResultStatus::Stale
                        | socket::ResultStatus::Failed
                        | socket::ResultStatus::Unavailable
                ) && self.online.native.reject_trial_pause(&result.id)
                {
                    self.drive_native(NativeEvent::Tick);
                }
            }
            EventKind::PickerWriteDropped(id) => {
                if let Some(id) = id {
                    if self.online.projection.discard_unsent_select(&id) {
                        self.action_status = "Playback command was not sent.";
                    }
                    if self
                        .online
                        .picker_transfer
                        .as_ref()
                        .is_some_and(|p| p.id == id)
                    {
                        self.online.picker_transfer = None;
                    }
                } else {
                    self.action_status = "Device name was not changed.";
                }
            }
            EventKind::SampleClock(clock) => self.online.clock_offset_ms = clock.offset_ms,
            EventKind::Personal(value) => {
                let Ok(update) = serde_json::from_value::<PersonalUpdate>(value) else {
                    self.personal.gap(self.epoch, generation);
                    self.repair(generation);
                    return;
                };
                let history = matches!(&update, PersonalUpdate::Snapshot(_))
                    || matches!(&update, PersonalUpdate::Change(change) if change.recent.is_some());
                match self
                    .personal
                    .receive_stamped(self.epoch, generation, update, stamp)
                {
                    Ok(command) => {
                        if history {
                            self.personal.access().read(|_, replica| {
                                if let Some(snapshot) = replica.snapshot() {
                                    self.listening.confirmed(&snapshot.recent);
                                }
                            });
                        }
                        if let Some(command) = command {
                            self.send_personal(self.epoch, generation, &command);
                        }
                    }
                    Err(_) => self.repair(generation),
                }
            }
        }
        if let (Some(stamp), Some(socket)) = (stamp, &self.socket) {
            socket.mark_personal_applied(stamp);
        }
    }
    // Never upload a private queue or replay a transport action. Only a
    // continuing run on the original traversal can supply a measured cursor.
    fn advanced_cursor(&self, snapshot: &socket::Snapshot) -> Option<socket::Cursor> {
        let native = &self.online.native;
        let local = native.state()?;
        let shared = &snapshot.player;
        if native.cursor()?.occurrence == shared.cursor.occurrence
            || native.session_id() != Some(snapshot.session_id.as_str())
            || local.queue != shared.queue
            || local.shuffle != shared.shuffle
            || local.repeat != shared.repeat
            || local.collection_first != shared.collection_first
        {
            return None;
        }
        native.measured_cursor(self.audio.as_ref()?)
    }

    fn begin_claim_reconcile(
        &mut self,
        generation: Generation,
        snapshot: &socket::Snapshot,
        cursor: socket::Cursor,
    ) -> bool {
        let basis = socket::ReattachBasis {
            session_id: snapshot.session_id.clone(),
            generation: snapshot.owner.generation,
            revision: snapshot.revision,
            occurrence: snapshot.player.cursor.occurrence.clone(),
        };
        let Some(socket) = &self.socket else {
            return false;
        };
        let Ok(id) = socket.reconcile_claim(generation, basis.clone(), cursor.clone()) else {
            return false;
        };
        if let Some(audio) = &self.audio {
            self.online.native.witness_claim_cursor(&cursor, audio);
        }
        self.online.claim_pending = Some(PendingClaim {
            id,
            deadline: Instant::now() + Duration::from_secs(5),
            target: cursor,
            origin: basis,
        });
        true
    }
    fn retire_saved_claim(&mut self) {
        if self.local_store.is_some() {
            self.stop_local();
            self.cancel_work();
            self.local = LocalQueue::default();
            self.local_store = None;
        }
    }
    fn update_bulk_device(&self) {
        let Some(socket) = &self.socket else {
            return;
        };
        if let Some(device) = self
            .online
            .projection
            .devices()
            .iter()
            .find(|d| d.device_id == self.device_id && d.can_play)
        {
            self.personal
                .set_bulk_device(crate::personal_bridge::BulkDevice {
                    id: device.device_id.clone(),
                    name: device.name.clone(),
                    link: socket.link.clone(),
                    order: socket.bulk_order(),
                });
        }
    }
    pub(super) fn tick_online(&mut self, first: Option<Event>) {
        self.drain_online_events(first);
        match self.link() {
            Link::Expired => {
                self.auth_transport_expired();
                if self.account.is_none() {
                    return;
                }
            }
            Link::Exhausted => self.automatic_fallback(true),
            Link::Unavailable => self.automatic_fallback(false),
            Link::Superseded => {
                self.online.superseded = true;
                self.socket = None;
                if !self.private_audio() {
                    self.retire_private_audio();
                }
                self.publish_access();
            }
            _ => {}
        }
        if self
            .online
            .claim_pending
            .as_ref()
            .is_some_and(|pending| Instant::now() >= pending.deadline)
        {
            self.online.claim_pending = None;
            self.online.gap = true;
            self.online.repair_sent = false;
            self.stop();
        }
        if self.online.claim_pending.is_none() {
            if self.local_store.is_some() {
                self.tick_saved();
            } else {
                self.drive_native(NativeEvent::Tick);
            }
        }
        if let Some(generation) = self.transport_generation() {
            if self.personal.account_refresh_due(self.epoch, generation)
                && let Some(socket) = &self.socket
            {
                let _ = socket.sync(generation);
            }
            if let Some(command) = self.personal.refresh_due(self.epoch, generation) {
                self.send_personal(self.epoch, generation, &command);
            }
        }
        if self.online.gap
            && let Some(generation) = self.transport_generation()
        {
            self.repair(generation);
        }
        if let Some(generation) = self.online_generation()
            && self.online.owns_output(&self.device_id)
        {
            if self.online.refresh_at.is_none_or(|at| Instant::now() >= at)
                && let Some(owner) = self.online.projection.owner()
                && self
                    .socket
                    .as_ref()
                    .is_some_and(|s| s.refresh(generation, owner.generation).is_ok())
            {
                self.online.refresh_at = Some(Instant::now() + REFRESH_INTERVAL);
            }
        }
    }
    fn current_claim(&self) -> Claim {
        if !self.online.detached_owner || self.local_store.is_some() {
            return Claim::default();
        }
        let Some(basis) = &self.online.interrupted_route else {
            return Claim::default();
        };
        let cursor = self
            .audio
            .as_ref()
            .filter(|audio| audio.facts().playing)
            .and_then(|audio| self.online.native.measured_cursor(audio))
            .filter(|cursor| cursor.desired_playing);
        match cursor {
            Some(cursor) => Claim {
                local: None,
                reattach_basis: Some(basis.clone()),
                return_cursor: Some(cursor),
            },
            None => Claim::default(),
        }
    }
    fn device_binding(&self, generation: Generation) -> Option<String> {
        let owner = self.online.projection.owner()?;
        let room = self.online.projection.session_id()?;
        Some(format!(
            "{}:{generation}:{}:{room}",
            self.room_incarnation, owner.generation
        ))
    }

    fn private_picker_visit(&self) -> Option<PrivateVisit> {
        self.private_audio().then(|| PrivateVisit {
            operation: self.operation,
            local_revision: self.local_revision,
            local_queue_instance: self.local_queue_instance,
            saved: self.local_store.is_some(),
            // Position advances normally; a different occurrence, transport
            // intent or saved visit is not the visit the user agreed to leave.
            detached_cursor: self.online.native.cursor().map(|cursor| {
                (
                    cursor.key,
                    cursor.occurrence.clone(),
                    cursor.desired_playing,
                )
            }),
        })
    }

    pub(super) fn invalidate_picker_transfer(&mut self) {
        self.online.picker_transfer = None;
    }

    fn accept_private_picker_offer(&mut self, generation: Generation, offer: socket::Offer) {
        let (Some(pending), Some(owner), Some(socket)) = (
            self.online.picker_transfer.as_ref(),
            self.online.projection.owner(),
            self.socket.as_ref(),
        ) else {
            return;
        };
        // The server identifies the offer by the originating Select command ID.
        // Other controllers cannot replace a private visit through this exception.
        if pending.id != offer.id
            || pending.target != self.device_id
            || pending.transport != generation
            || self.online_generation() != Some(generation)
            || self.online.projection.session_id() != Some(&pending.session_id)
            || pending.owner_generation != offer.generation
            || owner.generation != offer.generation
            || self.private_picker_visit().as_ref() != Some(&pending.visit)
            || pending.accepted_offer.is_some()
            || pending.settled_revision.is_some()
        {
            return;
        }
        let permit = Arc::new(AtomicBool::new(true));
        if socket
            .picker_accept(
                generation,
                offer,
                &pending.session_id,
                owner.clone(),
                &pending.target,
                permit.clone(),
            )
            .is_ok()
            && let Some(pending) = self.online.picker_transfer.as_mut()
        {
            pending.accepted_offer = Some(permit);
        }
    }

    fn finish_picker_transfer(&mut self) {
        let Some(pending) = self.online.picker_transfer.as_ref() else {
            return;
        };
        let owner = self.online.projection.owner();
        let target_owns = owner.is_some_and(|o| {
            // A Select handoff increments the owner generation once. Seeing
            // the same target again after a later handoff isn't this transfer.
            o.generation == pending.owner_generation + 1
                && o.device_id.as_deref() == Some(pending.target.as_str())
        });
        if self.online_generation() != Some(pending.transport)
            || self.online.projection.session_id() != Some(&pending.session_id)
            || self.private_picker_visit().as_ref() != Some(&pending.visit)
            || owner.is_some_and(|o| o.generation > pending.owner_generation && !target_owns)
        {
            self.online.picker_transfer = None;
            return;
        }
        if target_owns
            && self.online.reachable_output().is_some()
            && pending
                .settled_revision
                .is_some_and(|revision| self.online.projection.revision() >= revision)
            && let Some(socket) = &self.socket
            && socket.when_ingress_caught_up(pending.transport, || {
                // Commit routing under the ingress gate like paused rejoin.
                // A later decoded event cannot interleave with this actor's stop.
                self.online.picker_transfer = None;
                self.online.detached = false;
                self.online.detached_owner = false;
            })
        {
            self.retire_private_audio();
            self.drive_native(NativeEvent::Snapshot);
        }
    }

    pub(super) fn picker_device_action(
        &mut self,
        binding: &str,
        id: &str,
        operation: DeviceCommand,
    ) {
        // Scoped dispatch has already drained published roster/ownership events.
        // Do not reinterpret a visible click against a different room or binding.
        let Some(generation) = self.online_generation() else {
            return;
        };
        if self.device_binding(generation).as_deref() != Some(binding) {
            return;
        }
        let mut matches = self
            .online
            .projection
            .devices()
            .iter()
            .filter(|row| row.device_id == id);
        if !matches.next().is_some_and(|row| row.can_play) || matches.next().is_some() {
            return;
        }
        let is_owner = self.online.is_owner(id);
        let (Some(socket), Some(owner), Some(room)) = (
            &self.socket,
            self.online.projection.owner(),
            self.online.projection.session_id(),
        ) else {
            return;
        };
        match operation {
            DeviceCommand::Select if !is_owner => {
                let action = socket::Action::Select {
                    device_id: id.into(),
                };
                let Some(basis) = self.online.projection.basis(&action) else {
                    return;
                };
                let transfer = self.private_picker_visit().map(|visit| PickerTransfer {
                    id: String::new(),
                    target: id.into(),
                    transport: generation,
                    session_id: room.into(),
                    owner_generation: owner.generation,
                    issued_revision: basis.revision,
                    settled_revision: None,
                    visit,
                    accepted_offer: None,
                });
                match socket.device_after_ingress(generation, || {
                    socket.picker_select(generation, basis.clone(), owner.clone(), id)
                }) {
                    Ok(id) => {
                        self.cancel_play_start(None);
                        let registered = self.online.projection.register(id.clone(), basis, action);
                        self.online.picker_transfer =
                            transfer.filter(|_| registered).map(|mut pending| {
                                pending.id = id;
                                pending
                            });
                        self.action_status = "";
                        self.online.result_status = "";
                    }
                    Err(_) => self.action_status = "Playback command was not sent.",
                }
            }
            DeviceCommand::Rename(name) if is_owner => {
                let name = name.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
                if socket
                    .device_after_ingress(generation, || {
                        socket.picker_rename(generation, room, owner.clone(), id, name)
                    })
                    .is_err()
                {
                    self.action_status = "Device name was not changed.";
                }
            }
            _ => {}
        }
    }

    pub(super) fn online_action(&mut self, action: Action) {
        let Some(generation) = self.online_generation() else {
            return;
        };
        let action = if matches!(action, Action::CycleRepeat) {
            let repeat = self
                .online
                .visible()
                .map_or(socket::Repeat::Off, |p| p.repeat);
            Action::Repeat(cycle_repeat(repeat))
        } else {
            action
        };
        let Some(action) = action.wire() else {
            return;
        };
        if matches!(action, socket::Action::Pause) && self.defer_online_trial_pause() {
            return;
        }
        let Some(socket) = &self.socket else {
            return;
        };
        let Some(basis) = self.online.projection.basis(&action) else {
            return;
        };
        if !self.online.projection.can_submit() {
            self.action_status = "Playback controls are busy.";
            return;
        }
        match socket.command(generation, basis.clone(), action.clone()) {
            Ok(id) => {
                if interrupts_play(&action) {
                    self.cancel_play_start(None);
                }
                let start = match &action {
                    socket::Action::Play {
                        shuffle: Some(false),
                        selection: socket::Selection::Track { track, context, .. },
                        ..
                    } if context.as_ref().is_none_or(|context| {
                        context.kind == socket::ContextKind::Playlist
                            && track.entry_id.is_some()
                            && self
                                .personal
                                .access()
                                .can_play_shared_playlist(self.epoch, &context.id)
                    }) =>
                    {
                        Some(socket::PlayStart {
                            generation: basis.generation,
                            revision: basis.revision,
                            command_id: id.clone(),
                            track_id: track.id.clone(),
                        })
                    }
                    _ => None,
                };
                let leave_private =
                    self.private_audio() && matches!(action, socket::Action::Play { .. });
                if self.online.projection.register(id, basis, action) {
                    if leave_private {
                        // A refused write or an enqueue must not stop private audio.
                        self.retire_private_audio();
                        // This Play starts a new visit even for the same recording.
                        // A device handoff, in contrast, continues its existing visit.
                        if let Some(audio) = &mut self.audio {
                            audio.discard_cache();
                        }
                    } else if let Some(start) = start {
                        self.begin_play_start(generation, start, true);
                    }
                }
                self.action_status = "";
                self.online.result_status = "";
            }
            Err(_) => self.action_status = "Playback command was not sent.",
        }
    }

    pub(super) fn defer_online_trial_pause(&mut self) -> bool {
        if self.online_generation().is_some()
            && self.online.owns_output(&self.device_id)
            && !self.private_audio()
            && let Some(audio) = &mut self.audio
            && self.online.native.defer_trial_pause(audio)
        {
            // Pause must not target the old confirmed cursor. Keep both runs
            // silent until the ordered Play echo identifies the actual visit.
            self.action_status = "";
            true
        } else {
            false
        }
    }

    fn submit_trial_pause(&mut self, transport: Generation, play: &socket::Command) {
        let action = socket::Action::Pause;
        let projection = &self.online.projection;
        if self.online_generation() != Some(transport)
            || self.private_audio()
            || !self.online.owns_output(&self.device_id)
        {
            return;
        }
        let (Some(state), Some(socket)) = (projection.confirmed(), &self.socket) else {
            return;
        };
        if !self.online.native.trial_pause_matches(state, play) {
            return;
        }
        // Never reinterpret the Pause against a projected or placeholder visit.
        let Some(basis) = projection.basis(&action).filter(|basis| {
            basis.key == Some(state.cursor.key) && basis.occurrence == state.cursor.occurrence
        }) else {
            self.action_status = "Playback command was not sent.";
            return;
        };
        match socket.command(transport, basis.clone(), action.clone()) {
            Ok(id) => {
                self.online.projection.register(id.clone(), basis, action);
                self.online.native.trial_pause_submitted(id);
            }
            Err(_) => self.action_status = "Playback command was not sent.",
        }
    }

    fn play_start_owner(&self, transport: Generation, start: &socket::PlayStart) -> bool {
        self.online_generation() == Some(transport)
            && self.online.owns_output(&self.device_id)
            && self
                .online
                .projection
                .owner()
                .is_some_and(|owner| owner.generation == start.generation)
            && !self.private_audio()
            && self.online.claim_pending.is_none()
            && self.online.projection.permits_trial(&start.command_id)
    }

    fn begin_play_start(
        &mut self,
        transport: Generation,
        start: socket::PlayStart,
        local_only: bool,
    ) {
        if !self.play_start_owner(transport, &start)
            || self.online.projection.revision() != start.revision
            || self.online.native.trial_id() == Some(start.command_id.as_str())
        {
            return;
        }
        self.cancel_play_start(None);
        let deadline = Instant::now() + PLAY_START_LIMIT;
        if let Some(source) = self.audio.as_ref().and_then(|audio| {
            self.online
                .native
                .prepared_source(&start.track_id, audio, local_only)
        }) {
            self.render_play_start(transport, start, deadline, source);
            return;
        }
        let Some(account) = &self.account else { return };
        let (api, session, slot, replies, epoch) = (
            account.api.clone(),
            account.session.clone(),
            self.local_read_slot.clone(),
            self.results.clone(),
            self.epoch,
        );
        let track_id = start.track_id.clone();
        static TOKENS: AtomicU64 = AtomicU64::new(0);
        let token = TOKENS.fetch_add(1, Ordering::Relaxed);
        let task = tokio::spawn(async move {
            let source = load_media(&api, &session, slot, &track_id, local_only).await;
            let _ = replies
                .send(Reply::PlayStartMedia {
                    epoch,
                    token,
                    source,
                })
                .await;
        });
        self.online.start_load = Some(PlayStartLoad {
            token,
            transport,
            start,
            deadline,
            local_only,
            committing: false,
            task,
        });
    }

    fn confirm_play_start_load(&mut self, command: Option<&socket::Command>) {
        let Some(load) = self.online.start_load.as_ref() else {
            return;
        };
        let state = self.online.projection.confirmed();
        let matches = !load.local_only
            && self.play_start_owner(load.transport, &load.start)
            && state.is_some_and(|state| {
                state.cursor.desired_playing
                    && state.cursor.position_ms == 0
                    && command.zip(state.current()).is_some_and(|(command, row)| {
                        command.id == load.start.command_id
                            && row.id == load.start.track_id
                            && matches_play_selection(&command.action, row)
                    })
            });
        if matches {
            self.online.start_load.as_mut().unwrap().committing = true;
        } else {
            self.online.cancel_start_load(None);
        }
    }

    pub(super) fn complete_play_start(&mut self, token: u64, source: impl Into<native::MediaLoad>) {
        let source = source.into();
        self.drain_online_events(None);
        if self
            .online
            .start_load_adopted
            .as_ref()
            .is_some_and(|(adopted, _)| *adopted == token)
        {
            let (_, request) = self.online.start_load_adopted.take().unwrap();
            self.complete_online(request, source);
            return;
        }
        if self
            .online
            .start_load
            .as_ref()
            .is_some_and(|load| load.token == token)
            && let Some(load) = self.online.start_load.take()
            && let native::MediaLoad::Ready(source) = source
        {
            self.render_play_start(load.transport, load.start, load.deadline, source);
        }
    }

    fn render_play_start(
        &mut self,
        transport: Generation,
        start: socket::PlayStart,
        deadline: Instant,
        source: AudioInput,
    ) {
        if !self.play_start_owner(transport, &start) || Instant::now() >= deadline {
            return;
        }
        let (Some(socket), Some(audio)) = (&self.socket, &mut self.audio) else {
            return;
        };
        if socket.when_ingress_caught_up(transport, || {}) {
            let fence = native::TrialFence::new(
                deadline,
                socket.play_start_live(transport, start.generation),
                socket.play_start_owner_live(transport, start.generation),
            );
            self.online
                .native
                .start_trial(audio, start.command_id, start.track_id, source, fence);
        }
    }

    fn cancel_play_start(&mut self, id: Option<&str>) {
        self.online.cancel_start_load(id);
        if let Some(audio) = &mut self.audio {
            self.online.native.cancel_trial(audio, id);
        }
    }

    pub(super) fn detached_action(&mut self, action: Action) {
        let action = if matches!(action, Action::CycleRepeat) {
            let repeat = self
                .online
                .native
                .state()
                .map_or(socket::Repeat::Off, |state| state.repeat);
            Action::Repeat(cycle_repeat(repeat))
        } else {
            action
        };
        if self.online.detached
            && self.local_transport()
            && let Some(action) = action.wire()
        {
            self.online.detached_owner = true;
            // A fresh private intent supersedes the visit's pending transfer,
            // including edits that leave the same occurrence and cursor key.
            self.online.picker_transfer = None;
            self.abandon_interrupted_route();
            self.drive_native(NativeEvent::Detached(action));
        }
    }
    pub(super) fn complete_online(
        &mut self,
        request: native::MediaRequest,
        source: impl Into<native::MediaLoad>,
    ) {
        self.drain_online_events(None);
        let slot = if request.preview {
            &self.online.preview
        } else {
            &self.online.primary
        };
        if slot
            .as_ref()
            .is_some_and(|(current, _)| *current == request)
        {
            let index = usize::from(request.preview);
            self.online.completed_media[index] = Some((request, source.into()));
            self.apply_completed_media();
        }
    }

    fn apply_completed_media(&mut self) {
        if self.online.claim_pending.is_some() || self.online.gap {
            return;
        }
        for (index, completion) in std::mem::take(&mut self.online.completed_media)
            .into_iter()
            .enumerate()
        {
            let Some((request, source)) = completion else {
                continue;
            };
            let mut ready = None;
            if request.portable_only {
                ready = Some((request, source));
            } else if let (Some(generation), Some(socket)) = (self.online.transport, &self.socket) {
                let mut pending = Some((request, source));
                if !socket.when_ingress_caught_up(generation, || ready = pending.take()) {
                    self.online.completed_media[index] = pending;
                }
            }
            if let Some((request, source)) = ready {
                self.apply_media(request, source);
            }
        }
    }

    fn apply_media(&mut self, request: native::MediaRequest, source: native::MediaLoad) {
        let slot = if request.preview {
            &mut self.online.preview
        } else {
            &mut self.online.primary
        };
        if slot.as_ref().is_none_or(|(r, _)| r != &request) {
            return;
        }
        *slot = None;
        self.drive_native(NativeEvent::Media(&request, source));
        self.restore_shared_transport();
    }
    pub(super) fn drive_native(&mut self, event: NativeEvent<'_>) {
        if matches!(event, NativeEvent::Tick)
            && self
                .online
                .start_load
                .as_ref()
                .is_some_and(|load| Instant::now() >= load.deadline)
        {
            self.online.cancel_start_load(None);
        }
        if self.local_store.is_some() || self.online.claim_pending.is_some() {
            return;
        }
        if self.private_audio()
            && !matches!(
                event,
                NativeEvent::Tick | NativeEvent::Detached(_) | NativeEvent::Media(..)
            )
        {
            return;
        }
        let connected = if self.private_audio() {
            None
        } else {
            self.online_generation()
        };
        let known_demoted = connected
            .and_then(|generation| self.socket.as_ref()?.last_owner(generation))
            == Some(false);
        let mode =
            if connected.is_some() && !known_demoted && self.online.owns_output(&self.device_id) {
                native::Mode::Owner {
                    connection_id: &self.online.connection_id,
                }
            } else if self.online.detached
                && connected.is_none()
                && !self.online.superseded
                && !self.online.gap
            {
                native::Mode::Detached
            } else {
                native::Mode::Follower
            };
        let Some(state) = self.online.projection.confirmed() else {
            return;
        };
        let Some(audio) = &mut self.audio else {
            return;
        };
        let snapshot = matches!(event, NativeEvent::Snapshot | NativeEvent::OpeningState(_));
        if snapshot {
            self.online.deferred_snapshot = false;
        }
        let cx = native::Context {
            mode,
            session_id: self.online.projection.session_id().unwrap_or_default(),
            generation: self.online.projection.owner().map_or(0, |o| o.generation),
            revision: self.online.projection.revision(),
            command: match &event {
                NativeEvent::Snapshot
                | NativeEvent::Tick
                | NativeEvent::Media(..)
                | NativeEvent::Detached(_) => None,
                NativeEvent::State(command) | NativeEvent::OpeningState(command) => *command,
                NativeEvent::Execute(command) => Some(command),
            },
            snapshot,
            sampled_at_ms: now_ms(),
            clock_offset_ms: self.online.clock_offset_ms,
            crossfade: self.crossfade_enabled.load(Ordering::Acquire),
            report: connected.is_some(),
        };
        let work = match event {
            NativeEvent::Tick => self.online.native.tick(state, cx, audio),
            NativeEvent::Snapshot | NativeEvent::State(_) | NativeEvent::OpeningState(_) => {
                self.online.native.reconcile(state, cx, audio)
            }
            NativeEvent::Execute(_) => self.online.native.execute(state, cx, audio),
            NativeEvent::Media(request, source) => self
                .online
                .native
                .complete_load(state, cx, audio, request, source),
            NativeEvent::Detached(action) => {
                self.online.native.act_detached(action, state, cx, audio)
            }
        };
        if let Some(pending) = &self.online.picker_transfer
            && self.private_picker_visit().as_ref() != Some(&pending.visit)
        {
            self.invalidate_picker_transfer();
        }
        self.submit_native(work);
    }
    pub(super) fn submit_native(&mut self, work: Vec<native::Work>) {
        for work in work {
            match work {
                native::Work::Cancel(request) => self.online.cancel(&request),
                native::Work::Prepare(request) => {
                    let connected = self.online_generation().is_some() && !request.portable_only;
                    if connected
                        && !request.preview
                        && self.online.start_load.as_ref().is_some_and(|load| {
                            load.committing && load.start.track_id == request.id
                        })
                        && let Some(load) = self.online.start_load.take()
                    {
                        // The echo won the race with HTTP headers. Reuse that
                        // authenticated request instead of issuing a second GET.
                        self.online.start_load_adopted = Some((load.token, request.clone()));
                        if let Some((_, old)) = self.online.primary.replace((request, load.task)) {
                            old.abort();
                        }
                        continue;
                    }
                    let Some(account) = &self.account else {
                        continue;
                    };
                    let (api, session, replies, epoch) = (
                        account.api.clone(),
                        account.session.clone(),
                        self.results.clone(),
                        self.epoch,
                    );
                    let verify_slot = if request.preview {
                        self.local_preview_slot.clone()
                    } else {
                        self.local_read_slot.clone()
                    };
                    let request_for_task = request.clone();
                    let task = tokio::spawn(async move {
                        let source = load_media(
                            &api,
                            &session,
                            verify_slot,
                            &request_for_task.id,
                            !connected,
                        )
                        .await;
                        let _ = replies
                            .send(Reply::Media {
                                epoch,
                                request: request_for_task,
                                source,
                            })
                            .await;
                    });
                    let slot = if request.preview {
                        &mut self.online.preview
                    } else {
                        &mut self.online.primary
                    };
                    if let Some((_, old)) = slot.replace((request, task)) {
                        old.abort();
                    }
                }
                native::Work::Report(report) => {
                    if let (Some(generation), Some(socket)) =
                        (self.online_generation(), &self.socket)
                        && socket.report(generation, report.clone()).is_ok()
                    {
                        self.online.native.report_sent(&report);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn saved_claim(&self) -> Option<State> {
        let local = &self.local;
        let first = local.entries.first()?;
        let cursor = local.current().map_or_else(
            || socket::Cursor {
                key: first.key,
                occurrence: local.occurrence.clone(),
                position_ms: 0,
                desired_playing: false,
            },
            |current| {
                let elapsed = self
                    .audio
                    .as_ref()
                    .filter(|_| local.desired && self.media.is_none())
                    .map_or(local.elapsed, |a| a.facts().elapsed);
                socket::Cursor {
                    key: current.key,
                    occurrence: local.occurrence.clone(),
                    position_ms: (elapsed.max(0.0) * 1000.0).round() as u64,
                    desired_playing: local.desired,
                }
            },
        );
        let queue = local
            .entries
            .iter()
            .map(|e| {
                let t = &e.track;
                let source = &t.source;
                socket::Track {
                    id: t.id.clone(),
                    name: t.title.clone(),
                    artists: super::local_credits(t)
                        .into_iter()
                        .map(|credit| socket::Artist {
                            id: (!credit.id.is_empty()).then_some(credit.id),
                            name: credit.name,
                        })
                        .collect(),
                    album_artist: None,
                    album_name: t.album_name.clone(),
                    album_id: super::local_album(t),
                    duration: t.duration,
                    key: e.key,
                    order: e.order as u64 + 1,
                    intent: socket::Intent::Low,
                    entry_id: source.as_ref().and_then(|s| s.entry_id.clone()),
                    target_id: source.as_ref().and_then(|s| s.target_id.clone()),
                    occurrence_id: source.as_ref().and_then(|s| s.occurrence_id.clone()),
                    playback_context: t.playback_context.clone(),
                }
            })
            .collect();
        Some(State {
            queue,
            cursor,
            repeat: match local.repeat {
                player::Repeat::Off => socket::Repeat::Off,
                player::Repeat::All => socket::Repeat::All,
                player::Repeat::One => socket::Repeat::One,
            },
            shuffle: local.shuffle,
            collection_first: 0,
        })
    }
    pub(super) fn project_online(&self, p: &mut PlayerView) {
        let generation = self.online_generation();
        let live = generation.is_some();
        p.device_binding = generation
            .and_then(|g| self.device_binding(g))
            .unwrap_or_default();
        let owner = self
            .online
            .projection
            .owner()
            .and_then(|o| o.device_id.as_deref());
        // The picker's accessible description, glyph and selected row all
        // describe the shared output, even while private audio is active.
        let active = self.online.reachable_output().filter(|_| live);
        p.output_glyph = active.map_or("neutral-output", |d| device_kind_glyph(d.device_kind));
        p.output = match active {
            Some(d) => d.name.clone(),
            None if !live => "Output unavailable".into(),
            None if owner.is_some() => "Output disconnected".into(),
            None => "No output selected".into(),
        };
        p.devices = self
            .online
            .projection
            .devices()
            .iter()
            .filter(|_| live)
            .map(|d| DeviceRow {
                id: d.device_id.clone().into(),
                name: d.name.clone().into(),
                glyph: device_kind_glyph(d.device_kind).into(),
                selected: active.is_some_and(|active| active.device_id == d.device_id),
                available: true,
                can_play: d.can_play,
            })
            .collect();
        if !live && !self.online.detached {
            return;
        }
        let Some(state) = (if self.online.detached {
            self.online.native.state()
        } else {
            self.online.visible()
        }) else {
            return;
        };
        let cursor = if let Some(pending) = &self.online.claim_pending {
            &pending.target
        } else if self.online.detached {
            self.online.native.cursor().unwrap_or(&state.cursor)
        } else {
            &state.cursor
        };
        let pos = state.queue.iter().position(|t| t.key == cursor.key);
        p.shuffle = state.shuffle;
        p.repeat = match state.repeat {
            socket::Repeat::Off => "off",
            socket::Repeat::All => "all",
            socket::Repeat::One => "one",
        };
        p.wants_pause = self.wants_pause();
        p.transport = !self.online.reconciling_claim()
            && (live || self.online.detached)
            && pos.is_some()
            && self.room_token().is_some();
        p.control = p.transport;
        // A private queue can be active while shared commands still arrive.
        p.hold_position = !p.local_playback
            && !self.online.detached
            && self.online.claim_pending.is_none()
            && self
                .online
                .projection
                .hold_position(!self.online.owns_output(&self.device_id));
        p.elapsed = cursor.position_ms as f64 / 1000.0;
        if let Some(track) = pos.and_then(|i| state.queue.get(i)) {
            p.track = track.id.clone();
            p.title = track.name.clone();
            p.credits = online_credit_views(track);
            p.detail = artist_subtitle(&p.credits);
            p.album = metadata_id(&track.album_id).into();
            p.album_name = track.album_name.clone();
            p.duration = track.duration;
            if let Some(c) = &track.playback_context
                && !(matches!(c.kind, socket::ContextKind::Artist)
                    && p.credits.iter().any(|a| !a.id.is_empty() && a.id == c.id))
            {
                p.context_kind = context_kind(c.kind);
                p.context_id = c.id.clone();
                p.context_name = c.name.clone();
            }
            if let Some(occurrence) = cursor.occurrence.as_ref() {
                p.media_track_token = format!("online:{}:{occurrence}", self.room_incarnation);
                if live
                    && !self.online.detached
                    && self.online.claim_pending.is_none()
                    && let Some(owner) = self.online.projection.owner()
                {
                    p.loudness_source_token = format!(
                        "{}:{}:{}:{}",
                        p.media_track_token, self.online.connection_id, owner.generation, track.id,
                    );
                }
            }
        }
        if self.online.detached || self.online.owns_output(&self.device_id) {
            // The projected cursor can move before the native pause/seek echo.
            // A confirmed live input or failed admission ends the handover.
            let failure = self.online.native.failure(cursor);
            p.awaiting_input = self.online.claim_pending.is_none()
                && failure.is_none()
                && self
                    .audio
                    .as_ref()
                    .is_some_and(|audio| !self.online.native.matches_playback(cursor, audio));
            if let Some(failure) = failure
                && (self.online.detached || !self.online.projection.transport_pending())
            {
                p.status = match failure {
                    native::LoadFailure::Output => "Audio output is unavailable on this desktop.",
                    native::LoadFailure::Media => "Audio could not be loaded.",
                    native::LoadFailure::Offline => "This track is not downloaded.",
                    native::LoadFailure::Interrupted => "Playback was interrupted.",
                    native::LoadFailure::Playback => "Playback could not start.",
                };
            }
            if let Some(audio) = &self.audio
                && self.online.native.cursor().is_some_and(|actual| {
                    actual.occurrence == cursor.occurrence
                        && actual.desired_playing == cursor.desired_playing
                        && actual.position_ms == cursor.position_ms
                })
            {
                if self.online.claim_pending.is_none()
                    && self.online.native.matches_playback(cursor, audio)
                {
                    p.saved_playback = audio.saved_playback(&p.track, None);
                }
                let facts = audio.facts();
                p.elapsed = facts.elapsed;
                p.playing = failure.is_none() && facts.playing;
                if facts.duration > 0.0 {
                    p.duration = facts.duration;
                }
            }
        } else if live {
            let time = self.online.server_time_ms();
            if let Some(actual) = self.online.projection.remote_playback(time) {
                p.playing = actual.playing();
                p.elapsed = actual.position_ms as f64 / 1000.0;
                if cursor.desired_playing
                    && p.status.is_empty()
                    && actual.status == Some(socket::ObservationStatus::Failed)
                {
                    p.status = "Playback could not start on the selected device.";
                }
            }
        }
        p.queue = state
            .queue
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let credits = online_credit_views(t);
                QueueEntryView {
                    key: t.key.to_string(),
                    track_id: t.id.clone(),
                    title: t.name.clone(),
                    subtitle: artist_subtitle(&credits),
                    album_name: t.album_name.clone(),
                    album_id: metadata_id(&t.album_id).into(),
                    credits,
                    current: pos == Some(i),
                    upcoming: pos.is_some_and(|p| i > p),
                }
            })
            .collect();
    }
}

pub(super) enum NativeEvent<'a> {
    Tick,
    Snapshot,
    State(Option<&'a socket::Command>),
    OpeningState(Option<&'a socket::Command>),
    Execute(&'a socket::Command),
    Media(&'a native::MediaRequest, native::MediaLoad),
    Detached(socket::Action),
}

use crate::offline::OfflineStore;

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{
        audio::Audio,
        engine::{Account, connection},
        player::{Authority, Change, LocalTrack, Status},
    };
    use std::{os::unix::fs::DirBuilderExt, path::PathBuf, sync::Arc};

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn wav() -> Arc<[u8]> {
        wav_seconds(1)
    }

    fn wav_seconds(seconds: usize) -> Arc<[u8]> {
        let samples = vec![1500_i16; 8000 * seconds];
        let len = samples.len() as u32 * 2;
        let mut data = b"RIFF".to_vec();
        data.extend((len + 36).to_le_bytes());
        data.extend(b"WAVEfmt ");
        data.extend(16_u32.to_le_bytes());
        data.extend(1_u16.to_le_bytes()); // PCM
        data.extend(1_u16.to_le_bytes()); // mono
        data.extend(8000_u32.to_le_bytes());
        data.extend(16000_u32.to_le_bytes());
        data.extend(2_u16.to_le_bytes());
        data.extend(16_u16.to_le_bytes());
        data.extend(b"data");
        data.extend(len.to_le_bytes());
        for sample in samples {
            data.extend(sample.to_le_bytes());
        }
        data.into()
    }

    fn test_output(device: &str) -> socket::Device {
        socket::Device {
            device_id: device.into(),
            name: device.into(),
            can_play: true,
            device_kind: socket::DeviceKind::Desktop,
        }
    }

    const START_TRANSPORT: Generation = 11;

    fn start_event(kind: EventKind) -> Event {
        Event {
            generation: START_TRANSPORT,
            kind,
            personal_stamp: None,
        }
    }

    fn start_fixture() -> (Engine, socket::TestPeer, rodio::mixer::MixerSource) {
        start_fixture_with_api(connection("http://127.0.0.1:1").unwrap())
    }

    fn start_fixture_with_api(
        api: crate::api::Api,
    ) -> (Engine, socket::TestPeer, rodio::mixer::MixerSource) {
        let mut e = crate::engine::tests::engine();
        let api = Arc::new(api);
        let session = api.test_session();
        e.device_id = "owner".into();
        e.account = Some(Account {
            api,
            session: session.clone(),
        });
        let (mixer, pcm) = rodio::mixer::mixer(1, 8000);
        let mut audio = Audio::new_account_scoped(
            session.clone(),
            e.shared_epoch.clone(),
            e.epoch,
            e.master_gain.clone(),
        );
        audio.use_test_output(mixer, "cached".into(), wav());
        e.audio = Some(audio);
        let (socket, mut peer) = socket::Socket::test_peer_with_capacity(
            session,
            START_TRANSPORT,
            EVENT_DRAIN_LIMIT + 1,
        );
        e.socket = Some(socket);
        e.recovery.initial_connection = true;
        let snap = socket::Snapshot {
            session_id: "room".into(),
            connection_id: "binding".into(),
            ordered_track_play: false,
            revision: 1,
            owner: socket::Owner {
                generation: 1,
                device_id: Some("owner".into()),
            },
            devices: vec![socket::Device {
                device_id: "owner".into(),
                name: "Owner".into(),
                can_play: true,
                device_kind: socket::DeviceKind::Desktop,
            }],
            player: State::default(),
            observation: None,
            server_time_ms: now_ms(),
        };
        peer.set_opening_snapshot(&snap, true);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(snap))));
        while peer.read().is_some() {}
        (e, peer, pcm)
    }

    #[tokio::test]
    async fn losing_the_first_connection_shows_recovery_even_before_a_track_plays() {
        let (mut e, peer, _pcm) = start_fixture();
        let view = e.player_view();
        assert!(!view.initial_connection && !view.reconnecting);
        peer.link.send_replace(Link::Disconnected);
        e.tick();
        let view = e.player_view();
        assert!(view.reconnecting && !view.initial_connection && !view.offline);
    }

    #[tokio::test]
    async fn active_desktop_starts_cached_play_before_any_server_response() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        e.online_action(Action::Play {
            selection: player::Selection::Track {
                track: player::TrackRef {
                    id: "cached".into(),
                    ..Default::default()
                },
                context: None,
                ordered_track_ids: None,
            },
            shuffle: false,
        });
        let play = peer
            .read()
            .expect("Play must be submitted before starting PCM");
        assert_eq!(play["type"], "command");
        assert_eq!(play["action"]["type"], "play");
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
        e.tick();
        assert!(e.online.projection.confirmed().unwrap().queue.is_empty());
        assert!(!std::iter::from_fn(|| peer.read()).any(|message| message["type"] == "report"));
        e.tick_with_event(Some(start_event(EventKind::Result(
            socket::CommandResult {
                id: play["id"].as_str().unwrap().into(),
                revision: 1,
                status: socket::ResultStatus::Unavailable,
            },
        ))));
        assert!(e.online.native.trial_id().is_none());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
    }

    fn play_echo(id: &str, occurrence: &str, key: u64, revision: u64) -> socket::StateUpdate {
        serde_json::from_value(serde_json::json!({
            "generation": 1, "revision": revision,
            "delta": {
                "queue": {"kind": "replace", "rows": [{"id":"cached", "key":key, "order":1, "intent":"low"}]},
                "cursor": {"key":key, "occurrence":occurrence, "positionMs":0, "desiredPlaying":true}
            },
            "command": {"type":"command", "id":id, "issuedAtMs":1,
                "basis":{"sessionId":"room", "generation":1, "revision":revision - 1},
                "action":{"type":"play", "selection":{"kind":"track", "track":{"id":"cached"}}}}
        })).unwrap()
    }

    fn roster_snapshot(e: &Engine, owner: Option<&str>, generation: u64) -> socket::Snapshot {
        socket::Snapshot {
            session_id: "room".into(),
            connection_id: "binding".into(),
            ordered_track_play: false,
            revision: 2,
            owner: socket::Owner {
                generation,
                device_id: owner.map(str::to_owned),
            },
            devices: vec![
                test_output(&e.device_id),
                test_output("phone"),
                test_output("laptop"),
            ],
            player: serde_json::from_value(serde_json::json!({
                "queue":[{"id":"same", "key":1, "order":1, "intent":"low"},
                         {"id":"same", "key":2, "order":2, "intent":"low"}],
                "cursor":{"key":1, "occurrence":"original", "positionMs":0, "desiredPlaying":false},
                "repeat":"off", "shuffle":false, "collectionFirst":0
            }))
            .unwrap(),
            observation: None,
            server_time_ms: 1,
        }
    }

    fn next_command(peer: &mut socket::TestPeer) -> Option<serde_json::Value> {
        std::iter::from_fn(|| peer.read()).find(|frame| frame["type"] == "command")
    }

    #[tokio::test]
    async fn first_online_play_of_the_same_saved_track_opens_on_the_echoed_visit() {
        use crate::engine::Command;

        async fn hear_audio(pcm: &mut rodio::mixer::MixerSource) {
            tokio::time::timeout(Duration::from_secs(3), async {
                while !pcm.by_ref().take(80).any(|s| s != 0.0) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the verified file must produce PCM");
        }

        let dir = Fixture(
            std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(uuid::Uuid::new_v4().to_string()),
        );
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir.0)
            .unwrap();
        let store = OfflineStore::open(&dir.0).unwrap();
        let (mut e, _old, mut pcm) = start_fixture();
        let account = e.account.as_ref().unwrap();
        let (api, session) = (account.api.clone(), account.session.clone());
        store.test_install(&api, &session, "cached", &wav());
        e.set_offline(true);
        let input = store.read(&api, &session, "cached").unwrap();
        let track = LocalTrack {
            id: input.item.id.clone(),
            recording: Some(input.recording),
            duration: 1.0,
            ..Default::default()
        };
        let mode_stamp = *session.network_changes().borrow();
        e.command(
            Command::PlaySaved {
                mode_stamp,
                queue: vec![track.clone(), track],
                index: 1,
                input,
                store: store.clone(),
            }
            .scoped(e.epoch),
        );
        hear_audio(&mut pcm).await;
        let run = e.audio.as_ref().unwrap().run_identity().unwrap();
        let private = e.room_token().unwrap();
        e.command(Command::toggle(private.clone(), true).scoped(e.epoch));

        // The socket knows this desktop already owns a playing room. Neither
        // reconnect nor an enqueue may start that stale intent over our pause.
        let (socket, mut peer) = socket::Socket::test_peer(session.clone(), START_TRANSPORT);
        e.socket = Some(socket);
        e.set_offline(false);
        e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
        let mut room = roster_snapshot(&e, Some("owner"), 1);
        room.connection_id = "returned".into();
        room.player.cursor.desired_playing = true;
        peer.set_opening_snapshot(&room, true);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room))));
        let selection: player::Selection = crate::pages::track_selection("cached", None).into();
        e.command(
            Command::Playback(Action::Enqueue {
                selection: selection.clone(),
            })
            .scoped(e.epoch),
        );
        assert_eq!(next_command(&mut peer).unwrap()["action"]["type"], "add");
        assert_eq!(e.room_token(), Some(private));
        assert_eq!(e.local.entries.len(), 2);
        assert!(!e.wants_pause());

        e.command(
            Command::Playback(Action::Play {
                selection,
                shuffle: false,
            })
            .scoped(e.epoch),
        );
        let sent = next_command(&mut peer).unwrap();
        assert_eq!(sent["action"]["type"], "play");
        assert!(!e.private_audio());
        assert!(e.online.primary.is_none());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        let mut echo = play_echo(sent["id"].as_str().unwrap(), "new-visit", 9, 3);
        echo.command = Some(serde_json::from_value(sent.clone()).unwrap());
        e.tick_with_event(Some(start_event(EventKind::State(echo))));
        let (request, task) = e
            .online
            .primary
            .as_ref()
            .expect("Play must not need another snapshot");
        task.abort();
        assert_eq!(request.id, "cached");
        assert!(!request.portable_only);
        e.complete_online(
            request.clone(),
            Some(store.read(&api, &session, "cached").unwrap().source),
        );
        hear_audio(&mut pcm).await;
        e.tick();
        assert_ne!(e.audio.as_ref().unwrap().run_identity(), Some(run));
        assert_eq!(
            e.online.native.cursor().unwrap().occurrence.as_deref(),
            Some("new-visit")
        );
        let view = e.player_view();
        assert!(view.playing && !view.local_playback && view.saved_playback.is_some());
        assert_eq!(view.queue.len(), 1);
        assert_eq!(view.queue[0].key, "9");
        assert!(
            std::iter::from_fn(|| peer.read()).any(|f| f["settlements"][0]["id"] == sent["id"]
                && f["settlements"][0]["status"] == "applied")
        );
    }

    #[tokio::test]
    async fn same_track_play_leaves_detached_audio_only_on_admission_and_rechecks_ownership() {
        use crate::engine::Command;

        let (mut e, _old, mut pcm) = start_fixture();
        e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
        let mut room = roster_snapshot(&e, Some("owner"), 1);
        room.player.queue.truncate(1);
        room.player.queue[0].id = "cached".into();
        room.player.cursor.desired_playing = true;
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        let request = e.online.primary.as_ref().unwrap().0.clone();
        e.complete_online(request, Some(wav().into()));
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
        let run = e.audio.as_ref().unwrap().run_identity();
        e.set_offline(true);
        e.tick();
        let session = e.account.as_ref().unwrap().session.clone();
        let (socket, mut peer) = socket::Socket::test_peer(session, START_TRANSPORT);
        e.socket = Some(socket);
        e.set_offline(false);
        room.connection_id = "returned".into();
        peer.set_opening_snapshot(&room, true);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room))));

        let play = || {
            Command::Playback(Action::Play {
                selection: crate::pages::track_selection("cached", None).into(),
                shuffle: false,
            })
        };
        while e.socket.as_ref().unwrap().sync(START_TRANSPORT).is_ok() {}
        e.command(play().scoped(e.epoch));
        assert!(next_command(&mut peer).is_none());
        assert!(e.private_audio());
        assert_eq!(e.audio.as_ref().unwrap().run_identity(), run);
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));

        e.command(play().scoped(e.epoch));
        let sent = next_command(&mut peer).unwrap();
        let mut echo = play_echo(sent["id"].as_str().unwrap(), "new-visit", 9, 3);
        echo.command = Some(serde_json::from_value(sent).unwrap());
        e.tick_with_event(Some(start_event(EventKind::State(echo))));
        // Even a cacheable completed input belongs to the retired occurrence.
        let request = e.online.primary.as_ref().unwrap().0.clone();
        assert!(!request.portable_only);
        assert!(e.audio.as_ref().unwrap().cached("cached").is_none());
        peer.set_owner_generation(None);
        e.complete_online(request, Some(wav().into()));
        assert!(e.audio.as_ref().unwrap().run_identity().is_none());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
    }

    #[tokio::test]
    async fn rejected_first_online_play_still_allows_conditional_next_and_seek() {
        for (action, key, position_ms) in [(Action::Next, 2, 0), (Action::Seek(4.0), 1, 4000)] {
            let (mut e, _old, _pcm) = start_fixture();
            e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
            let mut room = roster_snapshot(&e, Some("owner"), 1);
            e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
            e.set_offline(true);
            e.detached_action(Action::Seek(1.0));

            let session = e.account.as_ref().unwrap().session.clone();
            let (socket, mut peer) = socket::Socket::test_peer(session, START_TRANSPORT);
            e.socket = Some(socket);
            e.set_offline(false);
            room.connection_id = "returned".into();
            peer.set_opening_snapshot(&room, true);
            e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));

            // A peer's command cannot consume the opening while still private.
            e.tick_with_event(Some(start_event(EventKind::Execute(socket::Execute {
                generation: room.owner.generation,
                revision: room.revision,
                command: socket::Command {
                    id: "peer:1".into(),
                    issued_at_ms: 1,
                    basis: e.online.projection.basis(&socket::Action::Next).unwrap(),
                    action: socket::Action::Next,
                },
            }))));
            assert!(e.private_audio());
            assert_eq!(e.online.native.cursor().unwrap().position_ms, 1000);

            e.online_action(Action::Play {
                selection: crate::pages::track_selection("cached", None).into(),
                shuffle: false,
            });
            let play = next_command(&mut peer).unwrap();
            e.tick_with_event(Some(receipt(
                &play,
                room.revision,
                socket::ResultStatus::Failed,
            )));
            assert!(!e.private_audio());
            assert!(e.online.native.cursor().is_none());

            e.online_action(action);
            let sent = next_command(&mut peer).unwrap();
            e.tick_with_event(Some(start_event(EventKind::Execute(socket::Execute {
                generation: room.owner.generation,
                revision: room.revision,
                command: serde_json::from_value(sent.clone()).unwrap(),
            }))));
            let cursor = e.online.native.cursor().unwrap();
            assert_eq!((cursor.key, cursor.position_ms), (key, position_ms));
            assert_eq!(
                e.online.projection.confirmed().unwrap().cursor,
                room.player.cursor
            );
            assert!(std::iter::from_fn(|| peer.read()).any(|frame| {
                let settlement = &frame["settlements"][0];
                settlement["id"] == sent["id"]
                    && settlement["status"] == "applied"
                    && settlement["cursor"] == serde_json::json!(cursor)
            }));
        }
    }

    #[tokio::test]
    async fn only_a_continuing_owner_can_rejoin_the_room_without_restarting_pcm() {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Case {
            Rebind,
            Expired,
            DroppedReply,
            PeerClaimed,
            ManualOffline,
            PrivateEdit,
        }
        for case in [
            Case::Rebind,
            Case::Expired,
            Case::DroppedReply,
            Case::PeerClaimed,
            Case::ManualOffline,
            Case::PrivateEdit,
        ] {
            let (mut e, old, mut output) = start_fixture();
            e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
            let mut snapshot = roster_snapshot(&e, Some("owner"), 1);
            snapshot.player.cursor.desired_playing = true;
            old.set_opening_snapshot(&snapshot, true);
            e.tick_with_event(Some(start_event(EventKind::Snapshot(snapshot.clone()))));
            let request = e.online.primary.as_ref().unwrap().0.clone();
            e.complete_online(request, Some(wav().into()));
            assert!(output.nth(319).unwrap() > 0.0);
            let run = e.audio.as_ref().unwrap().run_identity().unwrap();
            let basis = e.online.projection.reattach_basis().unwrap();
            if case == Case::ManualOffline {
                e.set_offline(true);
                assert_eq!(e.current_claim(), Claim::default());
                continue;
            }
            old.link.send_replace(Link::Disconnected);
            e.tick();
            if case == Case::PrivateEdit {
                e.action(Action::Repeat(player::Repeat::One));
            }
            assert!(output.nth(319).unwrap() > 0.0);
            for generation in 12..=13 {
                let (socket, mut peer) = socket::Socket::test_peer(
                    e.account.as_ref().unwrap().session.clone(),
                    generation,
                );
                e.socket = Some(socket);
                let event = |kind| Event {
                    generation,
                    kind,
                    personal_stamp: None,
                };
                let (tx, rx) = tokio::sync::oneshot::channel();
                e.tick_with_event(Some(event(EventKind::ClaimRequested(tx))));
                let hello = rx.await.unwrap();
                assert!(hello.local.is_none());
                if case == Case::PrivateEdit {
                    assert!(hello.reattach_basis.is_none());
                    break;
                }
                assert_eq!(hello.reattach_basis.as_ref(), Some(&basis));
                let cursor = hello.return_cursor.expect("measured shared cursor");
                assert_eq!(cursor.position_ms, if generation == 12 { 80 } else { 120 });
                assert!(cursor.desired_playing);
                assert!(output.nth(319).unwrap() > 0.0);
                if case == Case::DroppedReply && generation == 12 {
                    peer.link.send_replace(Link::Disconnected);
                    e.tick();
                    continue;
                }
                snapshot.connection_id = format!("reconnected-{generation}");
                if case != Case::Rebind {
                    snapshot.owner.generation = 6;
                    snapshot.revision += 1;
                }
                if case == Case::PeerClaimed {
                    snapshot.owner.device_id = Some("phone".into());
                    snapshot.player.cursor.desired_playing = false;
                } else {
                    snapshot.revision += 1;
                    snapshot.player.cursor = cursor;
                }
                peer.set_opening_snapshot(&snapshot, case != Case::PeerClaimed);
                e.tick_with_event(Some(event(EventKind::Snapshot(snapshot.clone()))));
                assert!(!e.private_audio());
                assert!(
                    !std::iter::from_fn(|| peer.read())
                        .any(|f| f["type"] == "command" || f["type"] == "reconcileClaim")
                );
                if case == Case::PeerClaimed {
                    assert!(!e.audio.as_ref().unwrap().facts().playing);
                    break;
                }
                assert!(!e.online.reconciling_claim());
                assert_eq!(e.audio.as_ref().unwrap().run_identity(), Some(run));
                assert!(output.nth(319).unwrap() > 0.0);
                break;
            }
        }
    }

    fn receipt(command: &serde_json::Value, revision: u64, status: socket::ResultStatus) -> Event {
        start_event(EventKind::Result(socket::CommandResult {
            id: command["id"].as_str().unwrap().into(),
            revision,
            status,
        }))
    }

    #[tokio::test]
    async fn exact_queue_jump_waits_for_the_recovery_grant_and_is_not_replayed() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
        let mut snapshot = roster_snapshot(&e, Some("phone"), 2);
        snapshot
            .devices
            .retain(|device| device.device_id != "phone");
        peer.set_opening_snapshot(&snapshot, false);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(snapshot.clone()))));
        e.online_action(Action::Jump(2));
        let jump = next_command(&mut peer).unwrap();
        assert_eq!(jump["action"], serde_json::json!({"type":"jump", "key":2}));
        assert_eq!(e.online.visible().unwrap().cursor.key, 2);
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));

        let reflection = socket::StateUpdate {
            generation: 2,
            revision: 3,
            delta: socket::PlayerDelta {
                repeat: Some(snapshot.player.repeat),
                ..Default::default()
            },
            command: Some(serde_json::from_value(jump.clone()).unwrap()),
        };
        e.tick_with_event(Some(start_event(EventKind::State(reflection.clone()))));
        assert_eq!(e.online.projection.confirmed().unwrap().cursor.key, 1);
        assert!(e.online.primary.is_none());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));

        snapshot.owner = socket::Owner {
            generation: 3,
            device_id: Some(e.device_id.clone()),
        };
        snapshot.revision = 4;
        snapshot.player.cursor = socket::Cursor {
            key: 2,
            occurrence: Some("recovered".into()),
            desired_playing: true,
            position_ms: 0,
        };
        peer.set_owner_generation(Some(3));
        e.tick_with_event(Some(start_event(EventKind::Snapshot(snapshot.clone()))));
        let request = e.online.primary.as_ref().unwrap().0.clone();
        e.complete_online(request, Some(wav().into()));
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
        let run = e.audio.as_ref().unwrap().run_identity();
        e.tick_with_event(Some(receipt(&jump, 4, socket::ResultStatus::Applied)));
        e.tick_with_event(Some(start_event(EventKind::State(reflection))));
        e.tick_with_event(Some(start_event(EventKind::Snapshot(snapshot))));
        e.tick_with_event(Some(receipt(&jump, 4, socket::ResultStatus::Applied)));
        assert_eq!(e.online.native.cursor().unwrap().key, 2);
        assert_eq!(e.audio.as_ref().unwrap().run_identity(), run);
        assert!(next_command(&mut peer).is_none());
        assert!(e.player_view().status.is_empty());
    }

    #[tokio::test]
    async fn pause_cancels_pending_play_even_when_the_selected_output_left_during_dispatch() {
        check_pending_play_pause(false);
    }

    #[tokio::test]
    async fn pause_on_the_natural_successor_cancels_a_play_admitted_before_eof() {
        check_pending_play_pause(true);
    }

    fn check_pending_play_pause(advance: bool) {
        let (mut e, mut peer, mut pcm) = start_fixture();
        let mut room = roster_snapshot(&e, Some("phone"), 2);
        room.player.cursor.desired_playing = true;
        peer.set_opening_snapshot(&room, false);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        e.action(Action::Play {
            selection: player::Selection::Track {
                track: player::TrackRef {
                    id: "cached".into(),
                    ..Default::default()
                },
                context: None,
                ordered_track_ids: None,
            },
            shuffle: false,
        });
        let play = next_command(&mut peer).unwrap();
        e.tick_with_event(Some(receipt(&play, 2, socket::ResultStatus::Accepted)));
        let original = e.player_view();
        if advance {
            // Natural EOF updates the displayed visit without reflecting or
            // superseding the unresolved catalog lookup.
            room.revision += 1;
            room.player.cursor.key = 2;
            room.player.cursor.occurrence = Some("successor".into());
            e.tick_with_event(Some(start_event(EventKind::State(socket::StateUpdate {
                generation: room.owner.generation,
                revision: room.revision,
                delta: socket::PlayerDelta {
                    cursor: Some(room.player.cursor.clone()),
                    ..Default::default()
                },
                command: None,
            }))));
        }
        let view = e.player_view();
        assert!(view.wants_pause);
        if advance {
            assert_ne!(original.room_token, view.room_token);
            e.command(crate::engine::Command::toggle(original.room_token, true).scoped(e.epoch));
            assert!(
                next_command(&mut peer).is_none(),
                "late Pause must not retarget"
            );
        }
        room.devices.retain(|d| d.device_id != "phone");
        peer.events
            .try_send(start_event(EventKind::Ownership(socket::Ownership {
                owner: room.owner,
                devices: room.devices,
            })))
            .unwrap();
        e.command(
            crate::engine::Command::toggle(view.room_token, view.wants_pause).scoped(e.epoch),
        );
        let cancel = next_command(&mut peer).expect("cancel unresolved Play on the detached lease");
        assert_eq!(cancel["action"]["type"], "pause");
        let mut basis = play["basis"].clone();
        basis["revision"] = room.revision.into();
        basis["key"] = room.player.cursor.key.into();
        basis["occurrence"] = room.player.cursor.occurrence.unwrap().into();
        assert_eq!(cancel["basis"], basis);
        e.tick_with_event(Some(receipt(
            &play,
            room.revision,
            socket::ResultStatus::Stale,
        )));
        e.tick_with_event(Some(receipt(
            &cancel,
            room.revision,
            socket::ResultStatus::Unavailable,
        )));
        assert!(next_command(&mut peer).is_none());
        assert!(!e.player_view().wants_pause);
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
    }

    #[tokio::test]
    async fn cached_play_does_not_preview_on_an_ineligible_owner_or_race_a_handoff() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        let mut room = roster_snapshot(&e, Some("phone"), 2);
        room.devices[1].can_play = false;
        peer.set_opening_snapshot(&room, false);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        assert!(e.player_view().devices.iter().all(|d| !d.selected));
        e.action(Action::Play {
            selection: player::Selection::Track {
                track: player::TrackRef {
                    id: "cached".into(),
                    ..Default::default()
                },
                context: None,
                ordered_track_ids: None,
            },
            shuffle: false,
        });
        let play = next_command(&mut peer).unwrap();
        assert_eq!(play["action"]["type"], "play");
        assert_eq!(play["action"]["selection"]["track"]["id"], "cached");
        assert!(e.online.native.trial_id().is_none());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        room.owner.device_id = Some("laptop".into());
        room.owner.generation = 3;
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room))));
        e.tick_with_event(Some(receipt(&play, 2, socket::ResultStatus::Unavailable)));
        let view = e.player_view();
        assert_eq!(view.output, "laptop");
        assert!(!view.playing && !view.wants_pause && view.status.is_empty());
        assert!(next_command(&mut peer).is_none());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
    }

    #[tokio::test]
    async fn ambiguous_unavailable_and_disconnect_do_not_replay_over_handoff() {
        for status in [None, Some(socket::ResultStatus::Unavailable)] {
            let (mut e, mut peer, mut pcm) = start_fixture();
            let old = roster_snapshot(&e, Some("phone"), 2);
            e.tick_with_event(Some(start_event(EventKind::Snapshot(old))));
            e.online_action(Action::Jump(2));
            let first = next_command(&mut peer).unwrap();
            if let Some(status) = status {
                e.tick_with_event(Some(receipt(&first, 2, status)));
            } else {
                peer.link.send_replace(Link::Disconnected);
                e.tick();
                peer.link.send_replace(Link::Connected(START_TRANSPORT));
            }
            let handoff = roster_snapshot(&e, Some("laptop"), 3);
            e.tick_with_event(Some(start_event(EventKind::Snapshot(handoff))));
            assert!(next_command(&mut peer).is_none());
            assert!(e.player_view().status.is_empty());
            assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        }
    }

    #[tokio::test]
    async fn roster_loss_revokes_local_output_and_same_tenure_rebind_restores_the_visit() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
        let mut snapshot = roster_snapshot(&e, Some("owner"), 1);
        snapshot.player.cursor.desired_playing = true;
        e.tick_with_event(Some(start_event(EventKind::Snapshot(snapshot.clone()))));
        let old = e.online.primary.as_ref().unwrap().0.clone();
        for _ in 0..EVENT_DRAIN_LIMIT {
            peer.events
                .try_send(start_event(EventKind::SampleClock(Default::default())))
                .unwrap();
        }
        let mut ineligible = test_output("owner");
        ineligible.can_play = false;
        peer.events
            .try_send(start_event(EventKind::Ownership(socket::Ownership {
                owner: snapshot.owner.clone(),
                devices: vec![ineligible, test_output("phone")],
            })))
            .unwrap();
        e.complete_online(
            old.clone(),
            native::MediaLoad::Failed(native::LoadFailure::Media),
        );
        assert_eq!(
            e.online.primary.as_ref().unwrap().0,
            old,
            "completion waits behind socket ingress"
        );
        assert!(e.player_view().status.is_empty());
        e.tick();
        assert!(e.online.primary.is_none());
        assert!(e.player_view().devices.iter().all(|row| !row.selected));
        assert!(e.player_view().status.is_empty());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        assert!(
            next_command(&mut peer).is_none(),
            "never auto-Select a different device"
        );

        e.tick_with_event(Some(start_event(EventKind::Ownership(socket::Ownership {
            owner: snapshot.owner,
            devices: snapshot.devices,
        }))));
        let fresh = e.online.primary.as_ref().unwrap().0.clone();
        assert_ne!(fresh, old);
        assert_eq!(
            e.online.native.cursor().unwrap().occurrence.as_deref(),
            Some("original")
        );
        e.complete_online(
            old,
            native::MediaLoad::Failed(native::LoadFailure::Interrupted),
        );
        e.complete_online(fresh, Some(wav().into()));
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
        assert!(e.player_view().status.is_empty());
    }

    #[tokio::test]
    async fn saved_display_survives_owned_pause_but_not_remote_ownership_or_failure() {
        let (mut e, peer, _pcm) = start_fixture();
        e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
        let mut state = roster_snapshot(&e, Some("owner"), 2);
        peer.set_opening_snapshot(&state, true);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(state.clone()))));
        let paused = e.player_view();
        assert!(paused.awaiting_input && !paused.media_track_token.is_empty());
        e.online_action(Action::Resume);
        let resuming = e.player_view();
        assert!(resuming.awaiting_input && resuming.hold_position);
        assert_eq!(paused.media_track_token, resuming.media_track_token);
        assert_eq!(paused.loudness_source_token, resuming.loudness_source_token);
        let mut private = PlayerView {
            local_playback: true,
            ..Default::default()
        };
        e.project_online(&mut private);
        assert!(!private.hold_position);
        state.player.cursor.desired_playing = true;
        state.revision += 1;
        peer.set_opening_snapshot(&state, true);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(state.clone()))));
        let request = e.online.primary.as_ref().unwrap().0.clone();
        assert!(e.player_view().awaiting_input);
        e.complete_online(
            request,
            native::MediaLoad::Failed(native::LoadFailure::Media),
        );
        assert!(!e.player_view().awaiting_input);
        state.player.cursor.desired_playing = false;
        state.revision += 1;
        state.owner = socket::Owner {
            generation: 3,
            device_id: Some("phone".into()),
        };
        e.tick_with_event(Some(start_event(EventKind::Snapshot(state))));
        assert!(!e.player_view().awaiting_input);
    }

    #[tokio::test]
    async fn reports_media_evidence_but_keeps_output_network_and_remote_failures_distinct() {
        use native::{LoadFailure, MediaLoad};
        let (mut e, mut peer, _) = start_fixture();
        e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
        let mut remote = roster_snapshot(&e, Some("phone"), 2);
        remote.player.cursor.desired_playing = true;
        remote.observation = Some(socket::Observation {
            key: remote.player.cursor.key,
            occurrence: remote.player.cursor.occurrence.clone(),
            position_ms: 0,
            status: socket::ObservationStatus::Failed,
            sampled_at_ms: now_ms(),
        });
        e.tick_with_event(Some(start_event(EventKind::Snapshot(remote.clone()))));
        e.tick_with_event(Some(start_event(EventKind::SampleClock(
            socket::SampleClock {
                offset_ms: Some(0),
                rtt_ms: None,
            },
        ))));
        assert_eq!(
            e.player_view().status,
            "Playback could not start on the selected device."
        );
        let binding = e.player_view().device_binding;
        e.picker_device_action(&binding, "laptop", DeviceCommand::Select);
        let select = next_command(&mut peer).unwrap();
        e.tick_with_event(Some(receipt(&select, 2, socket::ResultStatus::Unavailable)));
        assert_eq!(e.player_view().status, "Could not switch playback output.");
        e.online_action(Action::Jump(2));
        let jump = next_command(&mut peer).unwrap();
        e.tick_with_event(Some(receipt(&jump, 2, socket::ResultStatus::Failed)));
        assert_eq!(e.player_view().status, "Playback could not be changed.");
        assert!(next_command(&mut peer).is_none());

        remote.owner = socket::Owner {
            generation: 3,
            device_id: Some(e.device_id.clone()),
        };
        remote.player.cursor.desired_playing = true;
        peer.set_opening_snapshot(&remote, true);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(remote.clone()))));
        let request = e.online.primary.as_ref().unwrap().0.clone();
        e.complete_online(request, MediaLoad::Failed(LoadFailure::Interrupted));
        assert_eq!(e.player_view().status, "Playback was interrupted.");
        assert!(
            std::iter::from_fn(|| peer.read())
                .all(|frame| frame["observation"]["status"] != "failed")
        );

        for (generation, source, expected) in [
            (
                4,
                MediaLoad::Ready(Arc::<[u8]>::from([0; 24]).into()),
                "Audio could not be loaded.",
            ),
            (
                5,
                MediaLoad::Failed(LoadFailure::Output),
                "Audio output is unavailable on this desktop.",
            ),
            (
                6,
                MediaLoad::Failed(LoadFailure::Playback),
                "Playback could not start.",
            ),
            (
                7,
                MediaLoad::Ready(AudioInput::failed_stream(
                    std::fs::File::open("/dev/null").unwrap(),
                    10,
                    0,
                )),
                "Playback could not start.",
            ),
        ] {
            remote.owner.generation = generation;
            remote.player.cursor.occurrence = Some(format!("visit-{generation}"));
            remote.revision += 1;
            peer.set_opening_snapshot(&remote, true);
            e.tick_with_event(Some(start_event(EventKind::Snapshot(remote.clone()))));
            let request = e.online.primary.as_ref().unwrap().0.clone();
            e.complete_online(request, source);
            assert_eq!(e.player_view().status, expected);
            assert!(!e.player_view().wants_pause && !e.player_view().playing);
            assert!(
                std::iter::from_fn(|| peer.read()).any(|frame| frame["generation"] == generation
                    && frame["observation"]["status"] == "failed")
            );
        }
    }

    #[tokio::test]
    async fn exhausted_media_read_fails_the_owner_execution_instead_of_buffering_forever() {
        let busy = b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let wire = crate::api::tests::Wire::new(vec![busy; 2]);
        let (mut e, mut peer, mut pcm) = start_fixture_with_api(wire.api());
        let (results, mut replies) = tokio::sync::mpsc::channel(1);
        e.results = results;
        let mut room = roster_snapshot(&e, Some("owner"), 1);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        e.online_action(Action::Resume);
        let resume = next_command(&mut peer).unwrap();
        room.player.cursor.desired_playing = true;
        let echo = socket::StateUpdate {
            generation: 1,
            revision: 3,
            delta: socket::PlayerDelta {
                cursor: Some(room.player.cursor),
                ..Default::default()
            },
            command: Some(serde_json::from_value(resume.clone()).unwrap()),
        };
        e.tick_with_event(Some(start_event(EventKind::State(echo))));
        let reply = tokio::time::timeout(Duration::from_secs(5), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(wire.request_count(), 2);
        e.reply(reply);
        let report = std::iter::from_fn(|| peer.read())
            .filter(|f| f["type"] == "report")
            .last()
            .unwrap();
        assert_eq!(report["observation"]["status"], "failed");
        assert_eq!(report["settlements"][0]["id"], resume["id"]);
        assert_eq!(report["settlements"][0]["status"], "failed");
        assert!(!e.wants_pause());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
    }

    #[test]
    fn online_read_only_calls_known_missing_http_audio_a_media_failure() {
        use crate::api::ApiError;
        use native::LoadFailure;
        for (status, expired, expected) in [
            (404, false, LoadFailure::Media),
            (410, false, LoadFailure::Media),
            (401, true, LoadFailure::Interrupted),
            (503, false, LoadFailure::Playback),
            (403, false, LoadFailure::Playback),
            (429, false, LoadFailure::Playback),
            (0, false, LoadFailure::Playback),
        ] {
            assert_eq!(
                online_load_failure(ApiError {
                    status,
                    expired,
                    message: "fixture"
                }),
                expected
            );
        }
        assert_eq!(
            online_load_failure(ApiError {
                status: 0,
                expired: false,
                message: "The server returned an unsupported audio response.",
            }),
            LoadFailure::Playback
        );
    }

    fn audible_trial(
        e: &mut Engine,
        peer: &mut socket::TestPeer,
        pcm: &mut rodio::mixer::MixerSource,
    ) -> String {
        e.online_action(Action::Play {
            selection: player::Selection::Track {
                track: player::TrackRef {
                    id: "cached".into(),
                    ..Default::default()
                },
                context: None,
                ordered_track_ids: None,
            },
            shuffle: false,
        });
        let play = peer.read().unwrap();
        assert_eq!(play["action"]["type"], "play");
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
        play["id"].as_str().unwrap().into()
    }

    #[tokio::test]
    async fn pause_holds_provisional_pcm_and_targets_only_the_committed_visit() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        e.tick_with_event(Some(start_event(EventKind::State(play_echo(
            "controller:1",
            "old-visit",
            1,
            2,
        )))));
        let old = e.online.primary.as_ref().unwrap().0.clone();
        e.complete_online(old, Some(wav().into()));
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
        while peer.read().is_some() {}
        let play = audible_trial(&mut e, &mut peer, &mut pcm);
        assert!(e.wants_pause());
        let token = e.room_token().unwrap();
        e.command(crate::engine::Command::Guarded(token, Action::Pause).scoped(e.epoch));
        e.online_action(Action::Pause);
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        assert!(peer.read().is_none(), "never Pause the parked occurrence");

        e.tick_with_event(Some(start_event(EventKind::State(play_echo(
            &play,
            "new-visit",
            2,
            3,
        )))));
        let pause = peer.read().unwrap();
        assert_eq!(pause["action"]["type"], "pause");
        assert_eq!(pause["basis"]["occurrence"], "new-visit");
        assert_eq!(pause["basis"]["key"], 2);
        assert_eq!(pause["basis"]["revision"], 3);
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        e.tick();
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        let echo: socket::Command = serde_json::from_value(pause).unwrap();
        let mut cursor = e.online.projection.confirmed().unwrap().cursor.clone();
        cursor.desired_playing = false;
        e.tick_with_event(Some(start_event(EventKind::State(socket::StateUpdate {
            generation: 1,
            revision: 4,
            delta: socket::PlayerDelta {
                cursor: Some(cursor),
                ..Default::default()
            },
            command: Some(echo),
        }))));
        assert!(!e.wants_pause());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
    }

    #[tokio::test]
    async fn guarded_pause_still_fences_a_play_echo_already_in_ingress() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        let play = audible_trial(&mut e, &mut peer, &mut pcm);
        let old_token = e.room_token().unwrap();
        peer.events
            .try_send(start_event(EventKind::State(play_echo(
                &play,
                "real-visit",
                1,
                2,
            ))))
            .unwrap();
        e.command(crate::engine::Command::toggle(old_token, true).scoped(e.epoch));
        let pause = peer.read().unwrap();
        assert_eq!(pause["action"]["type"], "pause");
        assert_eq!(pause["basis"]["occurrence"], "real-visit");
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
    }

    #[tokio::test]
    async fn rejected_deferred_pause_falls_back_to_the_matching_play() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        let play = audible_trial(&mut e, &mut peer, &mut pcm);
        let run = e.audio.as_ref().unwrap().run_identity();
        e.online_action(Action::Pause);
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        let socket = e.socket.as_ref().unwrap();
        while socket.sync(START_TRANSPORT).is_ok() {}
        e.tick_with_event(Some(start_event(EventKind::State(play_echo(
            &play,
            "real-visit",
            1,
            2,
        )))));
        assert_eq!(e.action_status, "Playback command was not sent.");
        assert_eq!(e.audio.as_ref().unwrap().run_identity(), run);
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
        assert!(
            !std::iter::from_fn(|| peer.read()).any(|message| message["action"]["type"] == "pause")
        );
    }

    #[tokio::test]
    async fn unrelated_play_is_not_paused_even_when_it_selects_the_same_recording() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        let _ = audible_trial(&mut e, &mut peer, &mut pcm);
        e.online_action(Action::Pause);
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        e.tick_with_event(Some(start_event(EventKind::State(play_echo(
            "controller:1",
            "other-visit",
            1,
            2,
        )))));
        assert!(
            !std::iter::from_fn(|| peer.read()).any(|message| message["action"]["type"] == "pause")
        );
        let current = e.online.primary.as_ref().unwrap().0.clone();
        e.complete_online(current, Some(wav().into()));
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
    }

    #[tokio::test]
    async fn queued_echo_adopts_pending_stream_instead_of_starting_another_get() {
        use serde_json::json;
        let (mut e, peer, mut pcm) = start_fixture();
        let id = "controller:1";
        let token = 1337;
        e.online.start_load = Some(PlayStartLoad {
            token,
            transport: START_TRANSPORT,
            start: socket::PlayStart {
                generation: 1,
                revision: 1,
                command_id: id.into(),
                track_id: "cold".into(),
            },
            deadline: Instant::now() + PLAY_START_LIMIT,
            local_only: false,
            committing: false,
            task: tokio::spawn(std::future::pending()),
        });
        let echo: socket::StateUpdate = serde_json::from_value(json!({
            "generation": 1, "revision": 2,
            "delta": {
                "queue": {"kind": "replace", "rows": [{"id":"cold", "key":1, "order":1, "intent":"low"}]},
                "cursor": {"key":1, "occurrence":"real-visit", "positionMs":0, "desiredPlaying":true}
            },
            "command": {"type":"command", "id":id, "issuedAtMs":1, "basis":{"sessionId":"room", "generation":1, "revision":1},
                "action":{"type":"play", "selection":{"kind":"track", "track":{"id":"cold"}}}}
        })).unwrap();
        peer.events
            .try_send(start_event(EventKind::State(echo)))
            .unwrap();
        e.complete_play_start(token, Some(wav().into()));
        assert!(e.online.primary.is_none() && e.online.start_load_adopted.is_none());
        assert!(e.online.native.trial_id().is_none());
        assert_eq!(
            e.online.native.cursor().unwrap().occurrence.as_deref(),
            Some("real-visit")
        );
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
    }

    #[tokio::test]
    async fn picker_device_commands_use_the_drained_binding_and_live_roster() {
        use crate::engine::Command;

        let mut e = crate::engine::tests::engine();
        let api = Arc::new(connection("http://127.0.0.1:19433").unwrap());
        let session = api.test_session();
        e.account = Some(Account {
            api,
            session: session.clone(),
        });
        e.publish_access();
        let generation = 11;
        let (socket, mut peer) =
            socket::Socket::test_peer_with_capacity(session, generation, EVENT_DRAIN_LIMIT + 2);
        e.socket = Some(socket);
        let device = |id: &str, can_play| socket::Device {
            device_id: id.into(),
            name: "Same name".into(),
            can_play,
            device_kind: socket::DeviceKind::Neutral,
        };
        let owner = socket::Owner {
            generation: 1,
            device_id: Some("owner".into()),
        };
        let mut snap = socket::Snapshot {
            session_id: "room".into(),
            connection_id: "binding".into(),
            ordered_track_play: false,
            revision: 1,
            owner: owner.clone(),
            devices: vec![device("owner", true), device("other", true)],
            player: State::default(),
            observation: None,
            server_time_ms: now_ms(),
        };
        let event = |kind| Event {
            generation,
            kind,
            personal_stamp: None,
        };
        peer.set_opening_snapshot(&snap, false);
        e.tick_with_event(Some(event(EventKind::Snapshot(snap.clone()))));
        while peer.read().is_some() {}
        let binding = e.player_view().device_binding;
        assert!(!binding.is_empty());
        let send = |e: &mut Engine, binding: &str, id: &str, operation| {
            e.command(
                Command::PickerDevice {
                    binding: binding.into(),
                    id: id.into(),
                    operation,
                }
                .scoped(e.epoch),
            );
        };
        let enqueue_roster = |peer: &socket::TestPeer, devices| {
            peer.events
                .try_send(event(EventKind::Ownership(socket::Ownership {
                    owner: owner.clone(),
                    devices,
                })))
                .unwrap();
        };
        e.online.detached = true;
        e.online.detached_owner = true;

        // The displayed target was eligible but the command's drain takes it offline.
        enqueue_roster(&peer, vec![device("owner", true), device("other", false)]);
        send(&mut e, &binding, "other", DeviceCommand::Select);
        assert!(peer.read().is_none() && e.private_audio());
        for roster in [vec![device("other", true)], vec![device("owner", false)]] {
            enqueue_roster(&peer, roster);
            send(
                &mut e,
                &binding,
                "owner",
                DeviceCommand::Rename("Changed".into()),
            );
            assert!(peer.read().is_none() && e.private_audio());
        }

        enqueue_roster(&peer, snap.devices.clone());
        e.drain_online_events(None);
        for _ in 0..EVENT_DRAIN_LIMIT {
            peer.events
                .try_send(event(EventKind::SampleClock(Default::default())))
                .unwrap();
        }
        enqueue_roster(&peer, vec![device("owner", true)]);
        send(&mut e, &binding, "other", DeviceCommand::Select);
        assert!(peer.read().is_none() && e.private_audio());

        // A new room/binding could contain exactly the same presentation IDs.
        snap.session_id = "new-room".into();
        snap.connection_id = "new-binding".into();
        peer.set_opening_snapshot(&snap, false);
        peer.events
            .try_send(event(EventKind::Snapshot(snap)))
            .unwrap();
        send(&mut e, &binding, "other", DeviceCommand::Select);
        assert!(peer.read().is_none() && e.private_audio());
        let binding = e.player_view().device_binding;
        send(
            &mut e,
            &binding,
            "other",
            DeviceCommand::Rename("Wrong owner".into()),
        );
        send(&mut e, &binding, "owner", DeviceCommand::Select);
        assert!(peer.read().is_none() && e.private_audio());
        send(
            &mut e,
            &binding,
            "owner",
            DeviceCommand::Rename("Changed".into()),
        );
        assert_eq!(peer.read().expect("admitted rename")["deviceId"], "owner");
        assert!(e.private_audio(), "rename does not release playback");
        send(&mut e, &binding, "other", DeviceCommand::Select);
        assert_eq!(
            peer.read().expect("admitted select")["action"]["deviceId"],
            "other"
        );
        assert!(e.private_audio(), "FIFO admission does not retire playback");
    }

    #[tokio::test]
    async fn picker_transfers_only_the_settled_detached_visit() {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        enum Case {
            ResultFirst,
            SnapshotFirst,
            Failed,
            Dropped,
            LaterPrivatePlay,
            QueuedNewOwner,
            NewOwnerPastDrainLimit,
        }
        for case in [
            Case::ResultFirst,
            Case::SnapshotFirst,
            Case::Failed,
            Case::Dropped,
            Case::LaterPrivatePlay,
            Case::QueuedNewOwner,
            Case::NewOwnerPastDrainLimit,
        ] {
            let mut e = crate::engine::tests::engine();
            let api = Arc::new(connection("http://127.0.0.1:19433").unwrap());
            let session = api.test_session();
            e.account = Some(Account {
                api,
                session: session.clone(),
            });
            e.publish_access();
            let generation = 11;
            let (socket, mut peer) =
                socket::Socket::test_peer_with_capacity(session, generation, EVENT_DRAIN_LIMIT + 2);
            e.socket = Some(socket);
            let mut snapshot = socket::Snapshot {
                session_id: "room".into(),
                connection_id: "binding".into(),
                ordered_track_play: false,
                revision: 1,
                owner: socket::Owner {
                    generation: 1,
                    device_id: Some("owner".into()),
                },
                devices: vec![socket::Device {
                    device_id: "target".into(),
                    name: "Fixture".into(),
                    can_play: true,
                    device_kind: socket::DeviceKind::Neutral,
                }],
                player: State::default(),
                observation: None,
                server_time_ms: now_ms(),
            };
            let event = |kind| Event {
                generation,
                kind,
                personal_stamp: None,
            };
            peer.set_opening_snapshot(&snapshot, false);
            e.tick_with_event(Some(event(EventKind::Snapshot(snapshot.clone()))));
            while peer.read().is_some() {}
            e.online.detached = true;
            e.online.detached_owner = true;
            e.picker_device_action(
                &e.device_binding(generation).unwrap(),
                "target",
                DeviceCommand::Select,
            );
            let id = peer.read().expect("queued select")["id"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(e.private_audio());
            let result = |command: &str, status| {
                event(EventKind::Result(socket::CommandResult {
                    id: command.into(),
                    status,
                    revision: 2,
                }))
            };
            e.drain_online_events(Some(result(
                "other-command:1",
                socket::ResultStatus::Applied,
            )));
            e.drain_online_events(Some(result(&id, socket::ResultStatus::Accepted)));
            assert!(e.private_audio());
            snapshot.owner = socket::Owner {
                generation: 2,
                device_id: Some("target".into()),
            };
            snapshot.revision = 2;
            match case {
                Case::ResultFirst => {
                    e.drain_online_events(Some(result(&id, socket::ResultStatus::Applied)));
                    assert!(e.private_audio(), "result alone does not confirm the owner");
                    e.drain_online_events(Some(event(EventKind::Snapshot(snapshot))));
                    assert!(!e.private_audio());
                }
                Case::SnapshotFirst | Case::LaterPrivatePlay => {
                    e.drain_online_events(Some(event(EventKind::Snapshot(snapshot))));
                    assert!(
                        e.private_audio(),
                        "owner change alone does not settle the command"
                    );
                    if case == Case::LaterPrivatePlay {
                        e.detached_action(Action::Resume);
                    }
                    e.drain_online_events(Some(result(&id, socket::ResultStatus::Applied)));
                    assert_eq!(e.private_audio(), case == Case::LaterPrivatePlay);
                }
                Case::Failed | Case::Dropped => {
                    e.drain_online_events(Some(if case == Case::Failed {
                        result(&id, socket::ResultStatus::Unavailable)
                    } else {
                        event(EventKind::PickerWriteDropped(Some(id)))
                    }));
                    e.drain_online_events(Some(event(EventKind::Snapshot(snapshot))));
                    assert!(
                        e.private_audio(),
                        "{case:?} must not retire private playback"
                    );
                    assert!(e.online.picker_transfer.is_none());
                }
                Case::QueuedNewOwner | Case::NewOwnerPastDrainLimit => {
                    peer.events
                        .try_send(event(EventKind::Snapshot(snapshot.clone())))
                        .unwrap();
                    peer.events
                        .try_send(result(&id, socket::ResultStatus::Applied))
                        .unwrap();
                    if case == Case::NewOwnerPastDrainLimit {
                        for _ in 2..EVENT_DRAIN_LIMIT {
                            peer.events
                                .try_send(event(EventKind::SampleClock(Default::default())))
                                .unwrap();
                        }
                    }
                    snapshot.owner.generation = 3;
                    snapshot.owner.device_id = Some("new-owner".into());
                    peer.events
                        .try_send(event(EventKind::Snapshot(snapshot)))
                        .unwrap();
                    e.drain_online_events(None);
                    assert!(
                        e.private_audio(),
                        "newer queued ownership must precede retirement"
                    );
                    if case == Case::NewOwnerPastDrainLimit {
                        assert!(
                            e.online.is_owner("target"),
                            "first bounded drain left newer ownership queued"
                        );
                        e.drain_online_events(None);
                    }
                    assert!(e.online.is_owner("new-owner") && e.private_audio());
                    assert!(e.online.picker_transfer.is_none());
                }
            }
        }
    }

    #[tokio::test]
    async fn picker_self_offer_completes_the_select_accept_snapshot_result_order() {
        let mut e = crate::engine::tests::engine();
        let api = Arc::new(connection("http://127.0.0.1:19433").unwrap());
        let session = api.test_session();
        e.audio = Some(Audio::new_account_scoped(
            session.clone(),
            e.shared_epoch.clone(),
            e.epoch,
            e.master_gain.clone(),
        ));
        e.account = Some(Account {
            api,
            session: session.clone(),
        });
        e.publish_access();
        let (socket, mut peer) = socket::Socket::test_peer(session, 11);
        let target = e.device_id.clone();
        let mut snapshot = socket::Snapshot {
            session_id: "room".into(),
            connection_id: "binding".into(),
            ordered_track_play: false,
            revision: 12,
            owner: socket::Owner {
                generation: 1,
                device_id: Some("owner".into()),
            },
            devices: vec![socket::Device {
                device_id: target.clone(),
                name: "Fixture".into(),
                can_play: true,
                device_kind: socket::DeviceKind::Desktop,
            }],
            player: serde_json::from_value(serde_json::json!({
                "queue":[{"key":1,"order":1,"id":"picker-song","name":"Synthetic picker song","intent":"low","duration":4.0}],
                "cursor":{"key":1,"occurrence":"picker-visit","positionMs":0,"desiredPlaying":true},
                "repeat":"off","shuffle":false
            })).unwrap(),
            observation: None,
            server_time_ms: now_ms(),
        };
        let mut receive = peer.begin_receive(&socket, snapshot.clone(), &target);
        let generation = receive.generation();
        e.socket = Some(socket);
        let event = |kind| Event {
            generation,
            kind,
            personal_stamp: None,
        };
        let old_owner = snapshot.owner.clone();
        e.tick_with_event(None);
        while peer.read().is_some() {}
        // Follower setup clears cached media. Stage synthetic PCM only after
        // that setup so the new native owner can start without network or hardware.
        let (mixer, mut samples) = rodio::mixer::mixer(1, 8000);
        e.audio
            .as_mut()
            .unwrap()
            .use_test_output(mixer, "picker-song".into(), wav_seconds(4));
        e.online.detached = true;
        e.online.detached_owner = true;
        let binding = e.device_binding(generation).unwrap();
        let offer = |command: &str, owner_generation| {
            event(EventKind::Offer(socket::Offer {
                id: command.into(),
                generation: owner_generation,
            }))
        };

        e.picker_device_action(&binding, &target, DeviceCommand::Select);
        let cancelled = peer.read().expect("queued Select")["id"]
            .as_str()
            .unwrap()
            .to_owned();
        e.detached_action(Action::Resume);
        e.drain_online_events(Some(offer(&cancelled, 1)));
        assert!(peer.read().is_none() && e.private_audio());

        e.picker_device_action(&binding, &target, DeviceCommand::Select);
        let select = peer.read().expect("queued Select");
        let id = select["id"].as_str().unwrap();
        assert_eq!(select["action"]["deviceId"], target);
        let result = |status| {
            event(EventKind::Result(socket::CommandResult {
                id: id.into(),
                status,
                revision: 12,
            }))
        };
        // Mirror v3Admit then v3Receive(accept): accepted result, matching
        // offer, accept, owner snapshot (ordinary handoff keeps the revision), applied result.
        e.drain_online_events(Some(result(socket::ResultStatus::Accepted)));
        e.drain_online_events(Some(offer("different-controller:1", 1)));
        e.drain_online_events(Some(offer(id, 2)));
        assert!(peer.read().is_none() && e.private_audio());
        e.drain_online_events(Some(offer(id, 1)));
        assert_eq!(
            peer.read(),
            Some(serde_json::json!({"type":"accept","id":id,"generation":1}))
        );
        e.drain_online_events(Some(offer(id, 1)));
        assert!(peer.read().is_none() && e.private_audio());
        snapshot.owner = socket::Owner {
            generation: 2,
            device_id: Some(target.clone()),
        };
        receive.snapshot(snapshot.clone());
        e.drain_online_events(None);
        assert!(e.online.is_owner(&target) && e.private_audio());
        e.drain_online_events(Some(result(socket::ResultStatus::Applied)));
        assert!(e.online.is_owner(&target) && !e.private_audio());
        let native_run = e
            .audio
            .as_ref()
            .unwrap()
            .run_identity()
            .expect("native starts after settlement");
        assert!(samples.by_ref().take(320).any(|s| s != 0.0));

        let mut stale = snapshot.clone();
        stale.revision = 11;
        stale.owner = old_owner;
        receive.snapshot(stale.clone());
        // A lower revision cannot publish authority even if it claims a
        // higher owner generation. A fresh snapshot may use that generation later.
        stale.owner.generation = 3;
        receive.snapshot(stale);
        assert_eq!(
            e.socket.as_ref().unwrap().last_owner(generation),
            Some(true)
        );
        assert!(e.socket.as_ref().unwrap().events.is_empty());
        e.drive_native(NativeEvent::Tick);
        assert_eq!(e.audio.as_ref().unwrap().run_identity(), Some(native_run));

        // Legitimate ownership changes need not advance the player's revision.
        snapshot.owner = socket::Owner {
            generation: 3,
            device_id: Some("new-owner".into()),
        };
        receive.snapshot(snapshot);
        assert_eq!(
            e.socket.as_ref().unwrap().last_owner(generation),
            Some(false)
        );
        assert!(
            e.online.is_owner(&target),
            "actor has not drained the valid demotion"
        );
        e.drive_native(NativeEvent::Tick);
        assert_eq!(e.audio.as_ref().unwrap().run_identity(), None);
        e.drain_online_events(None);
        assert!(e.online.is_owner("new-owner"));
    }

    #[tokio::test]
    async fn captured_derived_play_and_queue_intents_cannot_send_while_detail_is_stale() {
        use crate::personal::PersonalUpdate;
        let mut e = crate::engine::tests::engine();
        let api = Arc::new(connection("http://127.0.0.1:19433").unwrap());
        let session = api.test_session();
        e.account = Some(Account {
            api,
            session: session.clone(),
        });
        e.publish_access(); // Bind the local account cache before the socket opens.
        let generation = 11;
        let (socket, mut peer) = socket::Socket::test_peer(session, generation);
        e.socket = Some(socket);
        let snap = socket::Snapshot {
            session_id: "room".into(),
            connection_id: "binding".into(),
            ordered_track_play: false,
            revision: 1,
            owner: socket::Owner {
                generation,
                device_id: Some("other".into()),
            },
            devices: vec![],
            player: State::default(),
            observation: None,
            server_time_ms: now_ms(),
        };
        peer.set_opening_snapshot(&snap, false);
        e.tick_with_event(Some(Event {
            generation,
            kind: EventKind::Snapshot(snap),
            personal_stamp: None,
        }));
        let personal = e.personal.access();
        let ready = serde_json::json!({"id":"rules","name":"Rules","description":"","kind":"derived",
            "countState":"exact","evaluationState":"ready","trackCount":1,"availableCount":1,"revision":1,
            "createdAt":"2026-08-03T00:00:00Z","updatedAt":"2026-08-03T00:00:00Z",
            "capabilities":{"editMetadata":true,"editEntries":false,"editDefinition":true,"play":true,
                "copyToManual":true,"delete":true,"addTracks":false}});
        let receive = |e: &Engine, update| {
            e.personal
                .receive(
                    e.epoch,
                    generation,
                    serde_json::from_value::<PersonalUpdate>(update).unwrap(),
                )
                .unwrap()
        };
        receive(
            &e,
            serde_json::json!({"snapshot":{"playlists":[ready.clone()],"recent":[]}}),
        );
        personal
            .watch_playlist(e.epoch, Some("rules".into()))
            .unwrap();
        let complete = |summary| {
            serde_json::json!({"part":{"summary":summary,"token":"ready","offset":0,"more":false,
            "definition":{"version":1,"sources":[{"kind":"allSaved","slotId":"root"}],"duplicates":"keep","sort":"sourceOrder"},
            "rows":[{"id":"o1_ready","position":0,"track":{"kind":"track","id":"song","name":"Song","hasAudio":true,
                "coverage":{"tracks":1,"inLibrary":1,"albums":1}}}]}})
        };
        receive(&e, complete(ready.clone()));
        let selection = crate::player::Selection::collection(crate::player::Context::new(
            "derived", "rules", "Rules",
        ));
        let play = || Action::Play {
            selection: selection.clone(),
            shuffle: false,
        };
        let queue = || Action::Enqueue {
            selection: selection.clone(),
        };
        assert!(e.admits_shared_selection(&play()) && e.admits_shared_selection(&queue()));

        let mut stale = ready.clone();
        stale["evaluationState"] = "error".into();
        stale["countState"] = "stale".into();
        receive(
            &e,
            serde_json::json!({"change":{"playlist":stale,"rowsInvalid":true}}),
        );
        assert!(!e.admits_shared_selection(&play()) && !e.admits_shared_selection(&queue()));
        while peer.read().is_some() {}
        e.action(play());
        e.action(queue());
        assert!(peer.read().is_none());

        receive(&e, serde_json::json!({"change":{"playlist":ready.clone()}}));
        assert!(!e.admits_shared_selection(&play()));
        receive(&e, complete(ready));
        assert!(e.admits_shared_selection(&play()) && e.admits_shared_selection(&queue()));
    }

    #[tokio::test]
    async fn automatic_cutover_on_exact_pcm_eof_credits_the_same_visit() {
        use crate::{desk::Access, pages::Route};
        let mut e = crate::engine::tests::engine();
        let wire = crate::api::tests::Wire::new(vec![]);
        let api = Arc::new(wire.api());
        let session = api.test_session();
        let personal = e.personal.access();
        let access = Access {
            epoch: e.epoch,
            api: api.clone(),
            session: session.clone(),
            offline: false,
            personal: personal.clone(),
        };
        let scope = crate::personal_cache::Scope::new(&access).unwrap();
        e.personal.bind_cache(Some(&access), &e.shared_epoch);
        let (mixer, mut samples) = rodio::mixer::mixer(1, 8000);
        let mut audio = Audio::new_account_scoped(
            session.clone(),
            e.shared_epoch.clone(),
            e.epoch,
            e.master_gain.clone(),
        );
        audio.use_test_output(mixer, "song".into(), wav_seconds(31));
        e.audio = Some(audio);
        e.account = Some(Account {
            api,
            session: session.clone(),
        });
        let generation = 11;
        let (socket, peer) = socket::Socket::test_peer(session.clone(), generation);
        e.socket = Some(socket);
        let state: State = serde_json::from_value(serde_json::json!({
            "queue":[{"key":1,"order":1,"id":"song","name":"Cutover","intent":"low","duration":31.0}],
            "cursor":{"key":1,"occurrence":"same-visit","positionMs":0,"desiredPlaying":true},
            "repeat":"off","shuffle":false
        })).unwrap();
        let snap = socket::Snapshot {
            session_id: "eof-room".into(),
            connection_id: "eof-binding".into(),
            ordered_track_play: false,
            revision: 1,
            owner: socket::Owner {
                generation,
                device_id: Some(e.device_id.clone()),
            },
            devices: vec![test_output(&e.device_id)],
            player: state,
            observation: None,
            server_time_ms: now_ms(),
        };
        peer.set_opening_snapshot(&snap, true);
        e.tick_with_event(Some(Event {
            generation,
            kind: EventKind::Snapshot(snap),
            personal_stamp: None,
        }));
        e.tick();
        assert_eq!(samples.by_ref().take(8000).count(), 8000);
        e.tick();
        for _ in 0..28 * 8000 {
            let _ = samples.next();
        }
        e.tick();
        assert!(personal.cached_page(e.epoch, &Route::History).is_none());
        for _ in 0..3 * 8000 {
            let _ = samples.next();
            if e.audio.as_ref().unwrap().facts().ended {
                break;
            }
        }
        assert!(e.audio.as_ref().unwrap().facts().ended);
        assert!(e.audio.as_ref().unwrap().facts().elapsed > 30.0);
        peer.link.send_replace(Link::Disconnected);
        e.tick();
        assert!(e.online.detached_owner);
        assert_eq!(
            e.audio.as_ref().unwrap().run_identity(),
            None,
            "the same tick consumed EOF"
        );
        e.tick();
        let page = personal.cached_page(e.epoch, &Route::History).unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].title, "Cutover");
        let digest = ring::digest::digest(&ring::digest::SHA256, b"eof-room\0same-visit");
        let id: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            page.rows[0].key,
            crate::pages::RowKey::HistoryEvent(format!("online:v3:{id}"))
        );
        let pending = scope.pending();
        assert_eq!(pending.len(), 1);
        let payload = serde_json::to_value(&pending[0].receipt).unwrap();
        assert_eq!(payload["eventId"], format!("v3:{id}"));
        assert_eq!(payload["origin"], "online");
        assert_eq!(payload["trackId"], "song");
        assert_eq!(payload["progressedMs"], payload["elapsedMs"]);
        assert!((30_001..=31_000).contains(&payload["progressedMs"].as_u64().unwrap()));
        assert_eq!(wire.request_count(), 0);
        let root = crate::personal_cache::Scope::play_directory().unwrap();
        scope.unlink_play(&root, &pending[0].receipt).unwrap();
    }

    #[tokio::test]
    async fn same_account_reducer_reset_rejects_queued_reply_for_the_same_media_slot() {
        let mut e = crate::engine::tests::engine();
        let api = Arc::new(connection("http://127.0.0.1:1").unwrap());
        let session = api.test_session();
        let mut audio = Audio::new_account_scoped(
            session.clone(),
            e.shared_epoch.clone(),
            e.epoch,
            e.master_gain.clone(),
        );
        let (mixer, _) = rodio::mixer::mixer(1, 8000);
        audio.use_test_output(mixer, "unrelated".into(), wav());
        e.audio = Some(audio);
        e.account = Some(Account {
            api,
            session: session.clone(),
        });
        let state: State = serde_json::from_value(serde_json::json!({
            "queue":[{"key":1,"order":1,"id":"x","name":"X","intent":"low","duration":1.0}],
            "cursor":{"key":1,"occurrence":"visit","positionMs":0,"desiredPlaying":true},
            "repeat":"off","shuffle":false
        }))
        .unwrap();
        let opening = |e: &mut Engine, generation: u64| {
            let (socket, peer) = socket::Socket::test_peer(session.clone(), generation);
            e.socket = Some(socket);
            let snap = socket::Snapshot {
                session_id: format!("room-{generation}"),
                connection_id: format!("connection-{generation}"),
                ordered_track_play: false,
                revision: 1,
                owner: socket::Owner {
                    generation,
                    device_id: Some(e.device_id.clone()),
                },
                devices: vec![test_output(&e.device_id)],
                player: state.clone(),
                observation: None,
                server_time_ms: now_ms(),
            };
            peer.set_opening_snapshot(&snap, true);
            e.tick_with_event(Some(Event {
                generation,
                kind: EventKind::Snapshot(snap),
                personal_stamp: None,
            }));
            peer
        };
        let _old_peer = opening(&mut e, 11);
        let old = e.online.primary.as_ref().unwrap().0.clone();
        let epoch = e.epoch;
        e.stop();
        let _new_peer = opening(&mut e, 12);
        let new = e.online.primary.as_ref().unwrap().0.clone();
        assert_eq!(e.epoch, epoch);
        assert_eq!(
            (&old.id, old.preview, old.portable_only),
            (&new.id, new.preview, new.portable_only)
        );
        assert_ne!(old, new);
        e.reply(crate::engine::Reply::Media {
            epoch,
            request: old,
            source: native::MediaLoad::Ready(wav().into()),
        });
        assert_eq!(e.online.primary.as_ref().unwrap().0, new);
        assert!(e.audio.as_ref().unwrap().run_identity().is_none());
        e.online.primary.as_ref().unwrap().1.abort();
        e.reply(crate::engine::Reply::Media {
            epoch,
            request: new,
            source: native::MediaLoad::Ready(wav().into()),
        });
        assert!(e.online.primary.is_none());
        assert!(e.audio.as_ref().unwrap().run_identity().is_some());
    }

    async fn hello_then_local_pause(wins: bool, drops: bool) {
        let dir = Fixture(
            std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("spofify-claim-{}", uuid::Uuid::new_v4())),
        );
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir.0)
            .unwrap();
        let store = OfflineStore::open(&dir.0).unwrap();
        let mut e = crate::engine::tests::engine();
        let api = Arc::new(connection("http://127.0.0.1:1").unwrap());
        let session = api.test_session();
        let (mut audio, (mixer, mut samples)) = (
            Audio::new_account_scoped(
                session.clone(),
                e.shared_epoch.clone(),
                e.epoch,
                e.master_gain.clone(),
            ),
            rodio::mixer::mixer(1, 8000),
        );
        let bytes = wav();
        audio.use_test_output(mixer, "song".into(), bytes.clone());
        assert_eq!(
            audio.play("song".into(), bytes, 0.0, 1.0, Authority::offline()),
            Status::Ok
        );
        assert!(samples.by_ref().take(320).any(|s| s != 0.0));
        assert!(audio.facts().playing);
        e.audio = Some(audio);
        e.account = Some(Account {
            api,
            session: session.clone(),
        });
        e.local_store = Some(store);
        assert_eq!(
            e.local.replace(
                vec![LocalTrack {
                    id: "song".into(),
                    title: "Song".into(),
                    duration: 1.0,
                    ..Default::default()
                }],
                0,
                false
            ),
            Change::Start
        );
        let (socket, mut peer) = socket::Socket::test_peer(session, 11);
        e.socket = Some(socket);

        let (tx, rx) = tokio::sync::oneshot::channel();
        e.tick_with_event(Some(Event {
            generation: 0,
            kind: EventKind::ClaimRequested(tx),
            personal_stamp: None,
        }));
        let hello = rx.await.unwrap();
        assert!(hello.local.is_none() && hello.reattach_basis.is_none());
        let room = e.room_token().unwrap();
        let run = e.audio.as_ref().unwrap().run_identity();
        let mut snapshot = socket::Snapshot {
            session_id: "room".into(),
            connection_id: "test-connection".into(),
            ordered_track_play: false,
            revision: 1,
            owner: socket::Owner {
                generation: 7,
                device_id: Some(if wins {
                    e.device_id.clone()
                } else {
                    "other".into()
                }),
            },
            devices: vec![test_output(if wins { &e.device_id } else { "other" })],
            player: e.saved_claim().unwrap(),
            observation: None,
            server_time_ms: 100,
        };
        if !wins {
            snapshot.player.cursor.occurrence = Some("other-visit".into());
        }
        peer.set_opening_snapshot(&snapshot, wins);
        if drops {
            peer.link.send_replace(Link::Disconnected);
        }
        e.tick_with_event(Some(Event {
            generation: 11,
            kind: EventKind::Snapshot(snapshot),
            personal_stamp: None,
        }));
        assert_eq!(e.audio.as_ref().unwrap().run_identity(), run);
        assert!(e.audio.as_ref().unwrap().facts().playing);
        assert!(e.local_store.is_some() && e.online.claim_pending.is_none());
        if !drops {
            assert!(e.online_generation().is_some());
        }
        e.command(crate::engine::Command::toggle(room, true).scoped(e.epoch));
        assert!(!e.audio.as_ref().unwrap().facts().playing);
        assert!(!e.wants_pause());
        assert!(samples.by_ref().take(320).all(|v| v == 0.0));
        assert!(
            !std::iter::from_fn(|| peer.read())
                .any(|f| f["type"] == "reconcileClaim" || f["action"]["type"] == "pause")
        );
    }

    #[tokio::test]
    async fn shared_owner_snapshot_does_not_restart_private_pcm_or_replay_pause() {
        hello_then_local_pause(true, false).await;
    }

    #[tokio::test]
    async fn remote_owner_snapshot_does_not_retire_private_playback() {
        hello_then_local_pause(false, false).await;
    }

    #[tokio::test]
    async fn disconnected_opening_snapshot_does_not_retire_private_playback() {
        hello_then_local_pause(false, true).await;
    }

    #[tokio::test]
    async fn failed_native_visit_restarts_only_after_one_explicit_resume_echo() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
        let mut room = roster_snapshot(&e, Some("owner"), 1);
        room.player.cursor.desired_playing = true;
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        let failed = e.online.primary.as_ref().unwrap().0.clone();
        e.complete_online(
            failed.clone(),
            native::MediaLoad::Failed(native::LoadFailure::Output),
        );
        let view = e.player_view();
        assert!(!view.wants_pause && !view.status.is_empty());
        e.command(
            crate::engine::Command::toggle(view.room_token, view.wants_pause).scoped(e.epoch),
        );
        let resume = next_command(&mut peer).unwrap();
        assert_eq!(resume["action"]["type"], "resume");
        assert!(e.player_view().status.is_empty());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        let echo = socket::StateUpdate {
            generation: 1,
            revision: 3,
            delta: socket::PlayerDelta {
                cursor: Some(room.player.cursor),
                ..Default::default()
            },
            command: Some(serde_json::from_value(resume).unwrap()),
        };
        e.tick_with_event(Some(start_event(EventKind::State(echo.clone()))));
        let fresh = e.online.primary.as_ref().unwrap().0.clone();
        assert_ne!(fresh, failed);
        e.complete_online(fresh, Some(wav().into()));
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
        let run = e.audio.as_ref().unwrap().run_identity();
        e.tick_with_event(Some(start_event(EventKind::State(echo))));
        assert_eq!(e.audio.as_ref().unwrap().run_identity(), run);
        assert!(next_command(&mut peer).is_none());
        let view = e.player_view();
        assert!(view.playing && view.wants_pause && view.status.is_empty());
    }

    #[tokio::test]
    async fn failed_remote_visit_offers_resume_without_taking_a_live_output() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        let mut room = roster_snapshot(&e, Some("phone"), 2);
        room.player.cursor.desired_playing = true;
        room.player.cursor.position_ms = 84_000;
        room.observation = Some(socket::Observation {
            key: 1,
            occurrence: Some("original".into()),
            position_ms: 84_000,
            status: socket::ObservationStatus::Failed,
            sampled_at_ms: now_ms(),
        });
        peer.set_opening_snapshot(&room, false);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        e.tick_with_event(Some(start_event(EventKind::SampleClock(
            socket::SampleClock {
                offset_ms: Some(0),
                rtt_ms: None,
            },
        ))));
        let view = e.player_view();
        assert_eq!(view.output, "phone");
        e.online.clock_offset_ms = None;
        assert!(!e.player_view().wants_pause && e.player_view().status.is_empty());
        assert!(view.devices.iter().any(|d| d.id == "phone" && d.selected));
        assert_eq!(view.elapsed, 84.0);
        assert_eq!(
            view.status,
            "Playback could not start on the selected device."
        );
        assert!(!view.playing && !view.wants_pause && view.control);
        // Failure text expires. It is not evidence that the visit resumed.
        e.online.clock_offset_ms = Some(11_000);
        assert!(e.player_view().status.is_empty());
        assert!(!e.wants_pause());
        e.command(
            crate::engine::Command::toggle(view.room_token, view.wants_pause).scoped(e.epoch),
        );
        let resume = next_command(&mut peer).unwrap();
        assert_eq!(resume["action"]["type"], "resume");
        assert_eq!(resume["basis"]["occurrence"], "original");
        assert!(e.player_view().wants_pause && !e.player_view().playing);
        assert_eq!(e.player_view().output, "phone");
        assert!(next_command(&mut peer).is_none());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
    }

    #[tokio::test]
    async fn follower_visit_retains_its_original_room_across_an_unrelated_opening_snapshot() {
        let (mut e, peer, _pcm) = start_fixture();
        let room = roster_snapshot(&e, Some("phone"), 2);
        peer.set_opening_snapshot(&room, false);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        peer.link.send_replace(Link::Disconnected);
        e.tick();
        e.detached_action(Action::CycleRepeat);
        assert!(e.online.detached_owner);
        assert_eq!(e.online.native.listening_session_id(), Some("room"));
        assert!(
            e.online.native.session_id().is_none(),
            "not an execution grant"
        );
        let mut other = room;
        other.session_id = "new-room".into();
        other.connection_id = "new-binding".into();
        let generation = START_TRANSPORT + 1;
        let session = e.account.as_ref().unwrap().session.clone();
        let (socket, peer) = socket::Socket::test_peer(session, generation);
        peer.set_opening_snapshot(&other, false);
        e.socket = Some(socket);
        e.tick_with_event(Some(Event {
            generation,
            kind: EventKind::Snapshot(other),
            personal_stamp: None,
        }));
        assert_eq!(e.online.projection.session_id(), Some("new-room"));
        assert_eq!(e.online.native.listening_session_id(), Some("room"));
    }

    #[tokio::test]
    async fn failed_sync_and_omitted_sample_keep_progress_through_follower_isolation() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        let mut room = roster_snapshot(&e, Some("phone"), 2);
        room.player.cursor.desired_playing = true;
        room.observation = Some(socket::Observation {
            key: 1,
            occurrence: Some("original".into()),
            position_ms: 84_000,
            sampled_at_ms: now_ms(),
            status: socket::ObservationStatus::Playing,
        });
        peer.set_opening_snapshot(&room, false);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        e.online.clock_offset_ms = Some(11_000);
        let stale = e.player_view();
        assert!(!stale.wants_pause);
        for _ in 0..2 {
            e.command(
                crate::engine::Command::toggle(stale.room_token.clone(), false).scoped(e.epoch),
            );
            assert!(e.wants_pause());
        }
        let resume = next_command(&mut peer).unwrap();
        assert_eq!(resume["action"]["type"], "resume");
        assert!(next_command(&mut peer).is_none());
        e.tick_with_event(Some(receipt(&resume, 2, socket::ResultStatus::Failed)));
        let obs = room.observation.as_mut().unwrap();
        obs.status = socket::ObservationStatus::Failed;
        obs.position_ms = 0;
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        room.observation = None;
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room))));
        let view = e.player_view();
        assert!(!view.wants_pause && !view.playing && view.status.is_empty());
        assert_eq!(view.elapsed, 84.0);
        peer.link.send_replace(Link::Disconnected);
        e.tick();
        assert!(e.online.detached && !e.online.detached_owner);
        assert_eq!(e.player_view().elapsed, 84.0);
        assert!(!e.wants_pause());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
    }

    #[tokio::test]
    async fn dropped_mobile_keeps_only_the_checkpoint_until_the_explicit_resume_grant() {
        let (mut e, mut peer, mut pcm) = start_fixture();
        e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
        let mut room = roster_snapshot(&e, Some("phone"), 2);
        room.player.cursor.desired_playing = true;
        room.observation = Some(socket::Observation {
            key: 1,
            occurrence: Some("original".into()),
            position_ms: 400,
            sampled_at_ms: now_ms(),
            status: socket::ObservationStatus::Playing,
        });
        peer.set_opening_snapshot(&room, false);
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        e.online.clock_offset_ms = Some(0);
        assert!(e.player_view().playing);
        e.online.clock_offset_ms = Some(11_000);
        let stale = e.player_view();
        assert!(!stale.playing && !stale.wants_pause);
        assert_eq!(stale.output, "phone", "staleness does not revoke a lease");
        e.online.clock_offset_ms = Some(0);
        let mut failed = socket::ObservationUpdate {
            generation: 2,
            revision: 2,
            observation: room.observation.take().unwrap(),
        };
        failed.observation.status = socket::ObservationStatus::Failed;
        failed.observation.position_ms = 0;
        e.tick_with_event(Some(start_event(EventKind::Observation(failed.clone()))));
        room.devices.retain(|d| d.device_id != "phone");
        e.tick_with_event(Some(start_event(EventKind::Ownership(socket::Ownership {
            owner: room.owner.clone(),
            devices: room.devices.clone(),
        }))));
        e.tick_with_event(Some(start_event(EventKind::Observation(failed))));
        let view = e.player_view();
        assert!(view.status.is_empty() && !view.playing && !view.wants_pause);
        assert_eq!(view.elapsed, 0.4);
        assert_eq!(view.output, "Output disconnected");
        assert_eq!(view.output_glyph, "neutral-output");
        assert!(view.devices.iter().all(|d| !d.selected));
        assert_eq!(e.online.projection.confirmed(), Some(&room.player));
        assert!(next_command(&mut peer).is_none());
        e.command(
            crate::engine::Command::toggle(view.room_token, view.wants_pause).scoped(e.epoch),
        );
        let resume = next_command(&mut peer).unwrap();
        assert_eq!(resume["action"]["type"], "resume");
        assert_eq!(resume["basis"]["generation"], 2);
        assert!(e.online.primary.is_none());
        assert!(pcm.by_ref().take(80).all(|s| s == 0.0));
        room.owner.generation = 3;
        room.owner.device_id = Some(e.device_id.clone());
        room.revision += 1;
        room.player.cursor.position_ms = 400;
        peer.set_owner_generation(Some(3));
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room.clone()))));
        let request = e.online.primary.as_ref().unwrap().0.clone();
        e.complete_online(request, Some(wav().into()));
        assert!(pcm.by_ref().take(80).any(|s| s != 0.0));
        let run = e.audio.as_ref().unwrap().run_identity();
        assert!(e.player_view().elapsed >= 0.4);
        e.tick_with_event(Some(receipt(&resume, 3, socket::ResultStatus::Applied)));
        e.tick_with_event(Some(start_event(EventKind::Snapshot(room))));
        assert_eq!(e.audio.as_ref().unwrap().run_identity(), run);
        assert!(next_command(&mut peer).is_none());
    }

    #[tokio::test]
    async fn transport_offers_resume_before_the_disconnected_output_lease_expires() {
        let mut e = crate::engine::tests::engine();
        let api = Arc::new(connection("http://127.0.0.1:1").unwrap());
        let session = api.test_session();
        e.account = Some(Account {
            api,
            session: session.clone(),
        });
        let binding = 12;
        let (socket, mut peer) = socket::Socket::test_peer(session, binding);
        e.socket = Some(socket);
        let snap: socket::Snapshot = serde_json::from_value(serde_json::json!({
            "sessionId": "room", "connectionId": "test-connection", "revision": 7,
            "owner": {"deviceId": "phone", "generation": 8},
            "devices": [
                {"deviceId": "phone", "name": "Phone", "canPlay": true},
                {"deviceId": e.device_id, "name": "Desktop", "canPlay": true}
            ],
            "player": {"queue": [{"id": "song", "key": 1, "order": 1, "intent": "low", "duration": 30.0}],
                "cursor": {"key": 1, "occurrence": "visit", "positionMs": 120, "desiredPlaying": true},
                "repeat": "off", "shuffle": false, "collectionFirst": 0},
            "serverTimeMs": now_ms(),
        })).unwrap();
        peer.set_opening_snapshot(&snap, false);
        let event = |kind| {
            Some(Event {
                generation: binding,
                kind,
                personal_stamp: None,
            })
        };
        e.tick_with_event(event(EventKind::Snapshot(snap.clone())));
        assert!(
            e.player_view().wants_pause,
            "a reachable output can still be paused while loading"
        );
        let ownership = |connected| {
            event(EventKind::Ownership(socket::Ownership {
                owner: snap.owner.clone(),
                devices: if connected {
                    snap.devices.clone()
                } else {
                    snap.devices[1..].to_vec()
                },
            }))
        };
        let loading = e.player_view();
        peer.events.try_send(ownership(false).unwrap()).unwrap();
        e.command(
            crate::engine::Command::toggle(loading.room_token, loading.wants_pause).scoped(e.epoch),
        );
        assert!(
            next_command(&mut peer).is_none(),
            "queued Pause must not become Resume"
        );
        let view = e.player_view();
        assert!(view.control && !view.wants_pause && !view.playing);
        assert_eq!(e.online.projection.confirmed(), Some(&snap.player));
        peer.events.try_send(ownership(true).unwrap()).unwrap();
        e.command(
            crate::engine::Command::toggle(view.room_token, view.wants_pause).scoped(e.epoch),
        );
        assert!(
            next_command(&mut peer).is_none(),
            "queued Resume must not pause a rebind"
        );
        assert!(
            e.player_view().wants_pause,
            "same-generation rebind restores Pause"
        );
        e.tick_with_event(ownership(false));
        assert!(std::iter::from_fn(|| peer.read()).all(|frame| frame.get("action").is_none()));

        let token = e.player_view().room_token;
        e.command(crate::engine::Command::toggle(token, false).scoped(e.epoch));
        let sent: Vec<_> = std::iter::from_fn(|| peer.read())
            .filter(|f| f.get("action").is_some())
            .collect();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["action"]["type"], "resume");
        assert_eq!(sent[0]["basis"]["generation"], 8);
        assert_eq!(sent[0]["basis"]["occurrence"], "visit");
        assert_eq!(e.online.projection.confirmed(), Some(&snap.player));
    }

    async fn follower_takes_confirmed_queue_offline(manual: bool) {
        let dir = Fixture(
            std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("spofify-single-queue-{}", uuid::Uuid::new_v4())),
        );
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir.0)
            .unwrap();
        let mut e = crate::engine::tests::engine();
        let api = Arc::new(connection("http://127.0.0.1:1").unwrap());
        let session = api.test_session();
        let mut audio = Audio::new_account_scoped(
            session.clone(),
            e.shared_epoch.clone(),
            e.epoch,
            e.master_gain.clone(),
        );
        let (mixer, mut samples) = rodio::mixer::mixer(1, 8000);
        audio.use_test_output(mixer, "offline-a".into(), wav());
        e.audio = Some(audio);
        e.account = Some(Account {
            api,
            session: session.clone(),
        });
        let (socket, mut peer) = socket::Socket::test_peer(session, 12);
        e.socket = Some(socket);
        let state = State {
            queue: vec![socket::Track {
                id: "shared-b".into(),
                name: "Shared B".into(),
                key: 4,
                order: 1,
                duration: 1.0,
                artists: vec![],
                album_artist: None,
                album_name: String::new(),
                album_id: String::new(),
                intent: socket::Intent::Low,
                entry_id: None,
                target_id: None,
                occurrence_id: None,
                playback_context: None,
            }],
            cursor: socket::Cursor {
                key: 4,
                occurrence: Some("shared-b-visit".into()),
                position_ms: 120,
                desired_playing: true,
            },
            repeat: socket::Repeat::One,
            shuffle: true,
            collection_first: 0,
        };
        let snap = socket::Snapshot {
            session_id: "room".into(),
            connection_id: "test-connection".into(),
            ordered_track_play: false,
            revision: 7,
            owner: socket::Owner {
                device_id: Some("producer".into()),
                generation: 8,
            },
            devices: vec![socket::Device {
                device_id: "producer".into(),
                name: "Producer".into(),
                device_kind: socket::DeviceKind::default(),
                can_play: true,
            }],
            player: state,
            observation: Some(socket::Observation {
                key: 4,
                occurrence: Some("shared-b-visit".into()),
                position_ms: 350,
                sampled_at_ms: now_ms(),
                status: socket::ObservationStatus::Playing,
            }),
            server_time_ms: now_ms(),
        };
        peer.set_opening_snapshot(&snap, false);
        e.tick_with_event(Some(Event {
            generation: 12,
            kind: EventKind::Snapshot(snap),
            personal_stamp: None,
        }));
        assert!(e.local.entries.is_empty());
        assert!(!e.audio.as_ref().unwrap().facts().playing);
        e.action(Action::Seek(0.8)); // unconfirmed; must not become the offline position
        assert!(std::iter::from_fn(|| peer.read()).any(|frame| frame["action"]["type"] == "seek"));
        if manual {
            e.set_offline(true);
        } else {
            peer.link.send_replace(Link::Disconnected);
            e.tick();
        }
        let mut view = PlayerView::default();
        e.project_online(&mut view);
        assert_eq!(view.track, "shared-b");
        assert_eq!(view.elapsed, 0.35);
        assert!(!view.playing && !view.wants_pause);
        assert!(view.shuffle);
        assert_eq!(view.repeat, "one");
        assert!(!e.online.detached_owner);
        let claim = e.current_claim();
        assert!(claim.reattach_basis.is_none());
        assert!(claim.local.is_none());
        assert!(samples.by_ref().take(80).all(|sample| sample == 0.0));
        e.action(Action::Resume);
        let (request, task) = e.online.primary.as_ref().unwrap();
        let request = request.clone();
        assert_eq!(request.id, "shared-b");
        assert!(request.portable_only);
        task.abort();
        e.complete_online(request, Some(wav().into()));
        assert!(samples.by_ref().take(320).any(|s| s != 0.0));
        assert!(e.audio.as_ref().unwrap().facts().playing);
    }

    #[tokio::test]
    async fn follower_keeps_confirmed_b_paused_when_transport_drops_then_can_play_it() {
        follower_takes_confirmed_queue_offline(false).await;
    }

    #[tokio::test]
    async fn follower_keeps_confirmed_b_paused_in_manual_offline_then_can_play_it() {
        follower_takes_confirmed_queue_offline(true).await;
    }

    #[derive(PartialEq, Eq)]
    enum RecoveryCase {
        Failed,
        StillLoading,
        Idle,
        WorkOffline,
        SharedPlaying,
        QueuedPlaying,
        QueuedPlayingOnCompletion,
        PrivateEdit,
        MeasuredPause,
        InterruptedOwner,
        InterruptedHandoff,
    }

    async fn undownloaded_at_recovery(case: RecoveryCase) {
        let interrupted = matches!(
            case,
            RecoveryCase::InterruptedOwner | RecoveryCase::InterruptedHandoff
        );
        let loading = matches!(
            case,
            RecoveryCase::StillLoading | RecoveryCase::QueuedPlayingOnCompletion
        );
        let idle = matches!(case, RecoveryCase::Idle | RecoveryCase::MeasuredPause);
        let mut e = crate::engine::tests::engine();
        let api = Arc::new(connection("http://127.0.0.1:1").unwrap());
        let session = api.test_session();
        // Stop workers before either media path can access disk or HTTP. This
        // fixture drives the actor's real completion path with generated audio.
        e.local_read_slot = Arc::new(tokio::sync::Semaphore::new(0));
        e.account = Some(Account {
            api,
            session: session.clone(),
        });
        let mut audio = Audio::new_account_scoped(
            session.clone(),
            e.shared_epoch.clone(),
            e.epoch,
            e.master_gain.clone(),
        );
        let (mixer, mut samples) = rodio::mixer::mixer(1, 8000);
        audio.use_test_output(mixer, "unrelated".into(), wav());
        e.audio = Some(audio);
        let mut snapshot = socket::Snapshot {
            session_id: "room".into(),
            connection_id: "before".into(),
            ordered_track_play: false,
            revision: 1,
            owner: socket::Owner {
                generation: 1,
                device_id: Some(e.device_id.clone()),
            },
            devices: vec![socket::Device {
                device_id: e.device_id.clone(),
                name: "Desktop".into(),
                device_kind: socket::DeviceKind::default(),
                can_play: true,
            }],
            player: State {
                queue: vec![socket::Track {
                    id: "undownloaded".into(),
                    name: "Undownloaded".into(),
                    duration: 1.0,
                    key: 1,
                    order: 1,
                    intent: socket::Intent::Low,
                    artists: vec![],
                    album_artist: None,
                    album_name: String::new(),
                    album_id: String::new(),
                    entry_id: None,
                    target_id: None,
                    occurrence_id: None,
                    playback_context: None,
                }],
                cursor: socket::Cursor {
                    key: 1,
                    occurrence: Some("visit".into()),
                    desired_playing: interrupted || case == RecoveryCase::MeasuredPause,
                    ..Default::default()
                },
                ..Default::default()
            },
            observation: None,
            server_time_ms: 100,
        };
        let (socket, peer) = socket::Socket::test_peer(session.clone(), 11);
        peer.set_opening_snapshot(&snapshot, true);
        e.socket = Some(socket);
        e.tick_with_event(Some(Event {
            generation: 11,
            kind: EventKind::Snapshot(snapshot.clone()),
            personal_stamp: None,
        }));
        assert!(!e.online.primary.as_ref().unwrap().0.portable_only);
        if case == RecoveryCase::MeasuredPause {
            // Supply measured progress without pinning a stable source (which
            // independently blocks yielding). Confirm Pause at the old cursor.
            e.audio.as_mut().unwrap().anchor(0.4, 1.0);
            snapshot.revision += 1;
            snapshot.player.cursor.desired_playing = false;
            let basis = e.online.projection.basis(&socket::Action::Pause).unwrap();
            e.tick_with_event(Some(Event {
                generation: 11,
                kind: EventKind::State(socket::StateUpdate {
                    generation: 1,
                    revision: snapshot.revision,
                    delta: socket::PlayerDelta {
                        cursor: Some(snapshot.player.cursor.clone()),
                        ..Default::default()
                    },
                    command: Some(socket::Command {
                        id: "before:1".into(),
                        issued_at_ms: 100,
                        basis,
                        action: socket::Action::Pause,
                    }),
                }),
                personal_stamp: None,
            }));
            assert_eq!(e.online.native.cursor(), Some(&snapshot.player.cursor));
            assert_eq!(e.player_view().elapsed, 0.4);
        }
        if case == RecoveryCase::WorkOffline {
            e.mode.request(e.access.borrow().as_ref().unwrap(), true);
        } else {
            peer.link.send_replace(Link::Disconnected);
        }
        e.tick();
        let detached_room = e.player_view().room_token;
        if !idle && !interrupted {
            e.command(crate::engine::Command::toggle(detached_room.clone(), false).scoped(e.epoch));
        }
        let (portable, task) = e.online.primary.as_ref().unwrap();
        let portable = portable.clone();
        assert!(portable.portable_only);
        task.abort();
        if !loading && !idle {
            e.complete_online(
                portable.clone(),
                native::MediaLoad::Failed(native::LoadFailure::Offline),
            );
            let view = e.player_view();
            assert_eq!(view.status, "This track is not downloaded.");
            assert_eq!(view.track, "undownloaded");
            assert_eq!(view.elapsed, 0.0);
            assert!(view.control && !view.wants_pause && !view.playing);
            if case == RecoveryCase::WorkOffline {
                assert!(view.offline && !view.reconnecting && e.socket.is_none());
                return;
            }
            assert!(!view.offline && view.reconnecting);
        }

        if case == RecoveryCase::PrivateEdit {
            e.action(Action::Repeat(crate::player::Repeat::One));
        }
        // A live producer can refill the small channel during each drain.
        // Preload the equivalent burst to avoid scheduling-dependent tests.
        let (socket, mut peer) =
            socket::Socket::test_peer_with_capacity(session, 12, EVENT_DRAIN_LIMIT + 1);
        e.socket = Some(socket);
        let (tx, rx) = tokio::sync::oneshot::channel();
        e.tick_with_event(Some(Event {
            generation: 12,
            kind: EventKind::ClaimRequested(tx),
            personal_stamp: None,
        }));
        let claim = rx.await.unwrap();
        assert!(claim.local.is_none() && claim.reattach_basis.is_none());
        snapshot.connection_id = "after".into();
        snapshot.player.cursor.desired_playing = interrupted || case == RecoveryCase::SharedPlaying;
        let remote_handoff = case == RecoveryCase::InterruptedHandoff;
        if remote_handoff {
            snapshot.owner.generation += 1;
            snapshot.owner.device_id = Some("new-output".into());
            snapshot.devices.push(test_output("new-output"));
        }
        peer.set_opening_snapshot(&snapshot, !remote_handoff);
        let queue_playing = || {
            // One full drain batch precedes the newer cursor. The recovery
            // check must not treat that batch as the end of socket ingress.
            for _ in 0..EVENT_DRAIN_LIMIT {
                peer.events
                    .try_send(Event {
                        generation: 11, // A delayed event from the previous binding.
                        kind: EventKind::Snapshot(snapshot.clone()),
                        personal_stamp: None,
                    })
                    .unwrap();
            }
            peer.events
                .try_send(Event {
                    generation: 12,
                    kind: EventKind::State(socket::StateUpdate {
                        generation: 1,
                        revision: snapshot.revision + 1,
                        delta: socket::PlayerDelta {
                            cursor: Some(socket::Cursor {
                                desired_playing: true,
                                ..snapshot.player.cursor.clone()
                            }),
                            ..Default::default()
                        },
                        command: None,
                    }),
                    personal_stamp: None,
                })
                .unwrap();
        };
        if case == RecoveryCase::QueuedPlaying {
            queue_playing();
        }
        e.tick_with_event(Some(Event {
            generation: 12,
            kind: EventKind::Snapshot(snapshot.clone()),
            personal_stamp: None,
        }));
        if loading {
            assert!(e.player_view().local_playback);
            if case == RecoveryCase::QueuedPlayingOnCompletion {
                queue_playing();
            }
            e.complete_online(
                portable.clone(),
                native::MediaLoad::Failed(native::LoadFailure::Offline),
            );
        }
        if matches!(
            case,
            RecoveryCase::QueuedPlaying | RecoveryCase::QueuedPlayingOnCompletion
        ) {
            assert!(e.player_view().local_playback, "newer cursor still queued");
            assert_eq!(e.socket.as_ref().unwrap().events.len(), 1);
            e.tick();
            assert!(
                e.online
                    .projection
                    .confirmed()
                    .unwrap()
                    .cursor
                    .desired_playing
            );
            assert!(e.online.primary.is_none(), "must not request shared audio");
        }
        let view = e.player_view();
        // These are the production player flags that Settings maps to
        // “Online” and “Work offline”, independent of the playback route.
        assert!(!view.offline && !view.reconnecting && !view.connection_unavailable);
        if interrupted {
            assert!(!view.local_playback && view.status.is_empty());
            assert!(
                next_command(&mut peer).is_none(),
                "never replay or request a handoff"
            );
            if remote_handoff {
                assert_eq!(view.output, "new-output");
                assert!(e.online.primary.is_none());
                assert!(samples.by_ref().take(80).all(|s| s == 0.0));
            } else {
                let resumed = e.online.primary.as_ref().unwrap().0.clone();
                assert!(!resumed.portable_only);
                e.complete_online(resumed, Some(wav().into()));
                assert!(samples.by_ref().take(320).any(|s| s != 0.0));
                assert!(e.player_view().status.is_empty());
            }
            return;
        }
        assert!(!view.playing && !view.wants_pause);
        assert!(std::iter::from_fn(|| peer.read()).all(|frame| frame.get("action").is_none()));
        assert!(samples.by_ref().take(80).all(|s| s == 0.0));
        if case == RecoveryCase::MeasuredPause {
            assert!(view.local_playback && view.status.is_empty());
            assert_eq!(view.room_token, detached_room);
            assert_eq!(view.elapsed, 0.4);
            assert_eq!(
                e.online.projection.confirmed().unwrap().cursor.position_ms,
                0
            );
            return;
        }
        if matches!(
            case,
            RecoveryCase::SharedPlaying
                | RecoveryCase::QueuedPlaying
                | RecoveryCase::QueuedPlayingOnCompletion
                | RecoveryCase::PrivateEdit
        ) {
            // Never auto-start shared playback or discard private edits.
            assert!(view.local_playback);
            assert_eq!(view.status, "This track is not downloaded.");
            if case == RecoveryCase::PrivateEdit {
                assert_eq!(view.repeat, "one");
            }
            return;
        }
        assert!(
            !view.local_playback,
            "Online with detached status {:?}",
            view.status
        );
        assert!(view.status.is_empty() && view.control);
        assert_eq!(view.track, "undownloaded");
        assert_ne!(view.room_token, detached_room);

        let (online, task) = e.online.primary.as_ref().unwrap();
        let online = online.clone();
        assert!(!online.portable_only);
        assert_ne!(online, portable);
        task.abort();
        e.complete_online(portable, None); // The local-only reply cannot poison the replacement.
        let dir =
            Fixture(std::env::temp_dir().join(format!("spofify-stream-{}", uuid::Uuid::new_v4())));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir.0)
            .unwrap();
        let path = dir.0.join("audio");
        let bytes = wav();
        std::fs::write(&path, &bytes).unwrap();
        let stream =
            AudioInput::completed_stream(std::fs::File::open(path).unwrap(), bytes.len() as u64);
        e.complete_online(online, Some(stream));
        e.command(crate::engine::Command::toggle(detached_room, false).scoped(e.epoch));
        assert!(std::iter::from_fn(|| peer.read()).all(|frame| frame.get("action").is_none()));
        e.command(
            crate::engine::Command::toggle(view.room_token, view.wants_pause).scoped(e.epoch),
        );
        let frame = std::iter::from_fn(|| peer.read())
            .find(|frame| frame["action"]["type"] == "resume")
            .unwrap();
        assert!(samples.by_ref().take(80).all(|s| s == 0.0)); // Optimism isn't native authority.
        snapshot.player.cursor.desired_playing = true;
        let command = socket::Command {
            id: frame["id"].as_str().unwrap().into(),
            issued_at_ms: 100,
            basis: serde_json::from_value(frame["basis"].clone()).unwrap(),
            action: socket::Action::Resume,
        };
        e.tick_with_event(Some(Event {
            generation: 12,
            kind: EventKind::State(socket::StateUpdate {
                generation: 1,
                revision: 2,
                delta: socket::PlayerDelta {
                    cursor: Some(snapshot.player.cursor),
                    ..Default::default()
                },
                command: Some(command),
            }),
            personal_stamp: None,
        }));
        assert!(samples.by_ref().take(320).any(|s| s != 0.0));
        let view = e.player_view();
        assert!(view.playing && view.status.is_empty());
    }

    #[tokio::test]
    async fn online_recovery_releases_failed_or_idle_identical_paused_queue() {
        for case in [
            RecoveryCase::Failed,
            RecoveryCase::StillLoading,
            RecoveryCase::Idle,
        ] {
            undownloaded_at_recovery(case).await;
        }
    }

    #[tokio::test]
    async fn work_offline_retains_real_missing_download_failure() {
        undownloaded_at_recovery(RecoveryCase::WorkOffline).await;
    }

    #[tokio::test]
    async fn reconnect_preserves_private_pause_and_edits() {
        undownloaded_at_recovery(RecoveryCase::SharedPlaying).await;
        undownloaded_at_recovery(RecoveryCase::PrivateEdit).await;
    }

    #[tokio::test]
    async fn reconnect_waits_for_playing_cursor_beyond_socket_drain_limit() {
        undownloaded_at_recovery(RecoveryCase::QueuedPlaying).await;
    }

    #[tokio::test]
    async fn no_source_completion_waits_for_playing_cursor_beyond_socket_drain_limit() {
        undownloaded_at_recovery(RecoveryCase::QueuedPlayingOnCompletion).await;
    }

    #[tokio::test]
    async fn passive_disconnect_rejoins_the_confirmed_owner_or_handoff_without_a_write() {
        undownloaded_at_recovery(RecoveryCase::InterruptedOwner).await;
        undownloaded_at_recovery(RecoveryCase::InterruptedHandoff).await;
    }

    #[tokio::test]
    async fn reconnect_preserves_measured_pause_position_when_cursor_matches() {
        undownloaded_at_recovery(RecoveryCase::MeasuredPause).await;
    }
}
