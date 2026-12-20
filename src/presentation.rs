//! Media for the current dock track and on-demand lyrics. Keep the `install`
//! guard alive through `ui.run()`. Access owns the account and offline fence.

use crate::{
    AppWindow, DockWaveform, LyricPosition, TimedLyricLine,
    api::{Api, ApiError, Session},
    desk::Access,
    media::{self, DisplayWaveform},
    offline::SavedContent,
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fd::OwnedFd,
    io::Errno,
};
use slint::{ComponentHandle, Model, ModelRc, SharedPixelBuffer, Timer, TimerMode, VecModel};
use std::{
    future::{Future, pending},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    sync::{Semaphore, oneshot, watch},
};

#[path = "lyric_seek.rs"]
mod lyric_seek;
#[path = "seekbar.rs"]
pub(crate) mod seekbar;
use seekbar::DISPLAY_BINS;

pub(crate) type AccessRx = watch::Receiver<Option<Access>>;
type PlaybackRx = watch::Receiver<PlaybackSlot>;

/// The decoder run that supplied this verified display source. A pause or
/// seek can stop the decoder without retiring the source's lifetime watch.
#[derive(Clone, Debug)]
pub(crate) struct SavedPlayback {
    pub(crate) run: u64,
    pub(crate) content: SavedContent,
    pub(crate) duration: Option<Duration>,
}

impl PartialEq for SavedPlayback {
    fn eq(&self, other: &Self) -> bool {
        self.run == other.run && self.duration == other.duration
    }
}
impl Eq for SavedPlayback {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PlaybackSlot {
    revision: u64,
    pub(crate) saved: Option<SavedPlayback>,
}

impl PlaybackSlot {
    /// Called only on the UI thread, before publishing a frame. Keep the
    /// original descriptor and watch through transport-only changes. This
    /// slot cannot supply input or authorization to a decoder.
    pub(crate) fn update(
        &mut self,
        next: Option<SavedPlayback>,
        same_visit: bool,
        awaiting_input: bool,
    ) -> bool {
        if self.saved == next {
            return false;
        }
        if same_visit && let Some(previous) = &self.saved {
            match &next {
                None if awaiting_input => return false,
                Some(input)
                    if previous.content.same_publication(&input.content)
                        && (input.duration.is_none() || input.duration == previous.duration) =>
                {
                    return false;
                }
                _ => {}
            }
        }
        self.revision = self.revision.wrapping_add(1);
        self.saved = next;
        true
    }
}

#[derive(Clone)]
pub(crate) struct Account {
    pub(crate) epoch: u64,
    pub(crate) api: Arc<Api>,
    pub(crate) session: Session,
    pub(crate) offline: bool,
    id: String,
    network: u64,
}

impl Account {
    pub(crate) fn current(rx: &AccessRx) -> Option<Self> {
        Self::from_access(rx.borrow().as_ref()?)
    }

    fn from_access(access: &Access) -> Option<Self> {
        let (_, id) = access.api.authenticated_account(&access.session).ok()?;
        let network = *access.session.network_changes().borrow();
        Some(Self {
            epoch: access.epoch,
            api: access.api.clone(),
            session: access.session.clone(),
            offline: access.offline || network & 1 != 0,
            id: id.to_owned(),
            network,
        })
    }

    // An offline transition does not change account identity. Re-authentication
    // always does, even when it happens to the same account in the same origin.
    pub(crate) fn same(&self, other: &Self) -> bool {
        self.epoch == other.epoch && Arc::ptr_eq(&self.api, &other.api) && self.id == other.id
    }

    fn same_network(&self, other: &Self) -> bool {
        self.same(other) && self.offline == other.offline && self.network == other.network
    }

    pub(crate) fn matches(&self, rx: &AccessRx) -> bool {
        rx.has_changed().is_ok() && Self::current(rx).is_some_and(|a| self.same_network(&a))
    }
}

// Recent-list notifications share Access but must not invalidate unrelated requests.
pub(crate) async fn scope_changed(rx: &mut AccessRx, previous: Option<&Account>) -> bool {
    let updated = rx.wait_for(|value| {
        let account = value.as_ref().and_then(Account::from_access);
        match (previous, account) {
            (Some(a), Some(b)) => !a.same_network(&b),
            (None, None) => false,
            _ => true,
        }
    });
    if let Some(a) = previous {
        let mut net = a.session.network_changes();
        tokio::select! {
            result = updated => result.is_ok(),
            _ = net.wait_for(|n| *n != a.network) => true,
            // A cold grant has no live network credential. It can still read
            // local media until revocation, just like a session that expired
            // while manually offline. Network changes are fenced above.
            _ = async {
                while a.session.can_access_local() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            } => true,
        }
    } else {
        updated.await.is_ok()
    }
}

pub(crate) struct Worker {
    stop: Option<oneshot::Sender<()>>,
    join: Option<thread::JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn start<F>(name: &str, make: impl FnOnce() -> F + Send + 'static) -> Self
    where
        F: Future<Output = ()> + 'static,
    {
        let (stop, cancel) = oneshot::channel();
        let join = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .max_blocking_threads(2)
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    tokio::select! { biased; _ = cancel => {}, _ = make() => {} }
                });
            })
            .ok();
        Self {
            stop: Some(stop),
            join,
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

pub(crate) async fn session_ended(session: &Session) {
    while !session.is_expired() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(crate) const TIMEOUT: ApiError = ApiError {
    message: "The request timed out.",
    expired: false,
    status: 0,
};

async fn read_with_backoff<T>(
    mut read: impl AsyncFnMut() -> Result<T, ApiError>,
    should_retry: impl Fn(ApiError) -> bool,
) -> Result<T, ApiError> {
    for delay in [250, 750] {
        match tokio::time::timeout(Duration::from_secs(5), read())
            .await
            .unwrap_or(Err(TIMEOUT))
        {
            Err(e) if !e.expired && should_retry(e) => {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            outcome => return outcome,
        }
    }
    tokio::time::timeout(Duration::from_secs(5), read())
        .await
        .unwrap_or(Err(TIMEOUT))
}

fn retry_artwork_or_waveform(error: ApiError) -> bool {
    matches!(error.status, 0 | 408) || error.status >= 500
}

fn retry_lyrics_read(error: ApiError) -> bool {
    // Status zero also covers permanent local failures and invalid responses.
    // HTTP 429 already had its own retry budget in the authenticated transport.
    error == TIMEOUT
        || error.is_retryable_lyric_transport_failure()
        || crate::api_transport::is_transient_status(error.status)
}

pub(crate) struct Presentation {
    _observer: Timer,
    _worker: Worker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Demand {
    track: String,
    display_revision: u64,
    loudness_binding: String,
    live_details: bool,
    saved_visible: bool,
    playback: PlaybackSlot,
}

impl Demand {
    fn current(&self, ui: &AppWindow, playback: &PlaybackRx) -> bool {
        self.live_details == live_details(ui)
            && self.playback.saved.is_some() == ui.get_saved_playback()
            && self.playback == *playback.borrow()
            && self.saved_visible == saved_visible(ui, self.live_details, &self.playback)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LyricDemand {
    view: Demand,
    visible: bool,
    occurrence: String,
    open_generation: i32,
    available: bool,
}

impl LyricDemand {
    fn from_ui(ui: &AppWindow, view: Demand) -> Self {
        let available = ui.get_lyrics_track_id() == view.track
            && (!ui.get_lyrics_text().is_empty() || ui.get_lyrics_lines().row_count() != 0);
        Self {
            view,
            visible: ui.get_page_kind() == "now",
            occurrence: ui.get_media_track_token().to_string(),
            open_generation: ui.get_lyrics_open_generation(),
            available,
        }
    }

    fn needs_read(&self) -> bool {
        self.visible
            && self.view.live_details
            && self.view.playback.saved.is_none()
            && !self.view.track.is_empty()
            && !self.available
    }

    fn matches(&self, ui: &AppWindow) -> bool {
        ui.get_page_kind() == "now"
            && ui.get_now_track_id() == self.view.track
            && ui.get_media_track_token() == self.occurrence
            && ui.get_lyrics_open_generation() == self.open_generation
    }
}

pub(crate) fn live_details(ui: &AppWindow) -> bool {
    // A selected private queue can be paused or verifying a saved input while
    // the account is online. Track-ID network details are not proof for it.
    !ui.get_local_mode() && !ui.get_local_playback()
}

fn saved_visible(ui: &AppWindow, live: bool, playback: &PlaybackSlot) -> bool {
    // The verified trailer already decodes all three assets together. Keep
    // that one projection even when Now Playing closes. Live lyric requests
    // remain strictly on demand.
    playback.saved.is_some() || (!live && ui.get_page_kind() == "now")
}

fn demand(ui: &AppWindow, display_revision: u64, playback: &PlaybackRx) -> Demand {
    let live_details = live_details(ui);
    let playback = playback.borrow().clone();
    Demand {
        track: ui.get_now_track_id().to_string(),
        display_revision,
        loudness_binding: ui.get_loudness_source_token().to_string(),
        live_details,
        saved_visible: saved_visible(ui, live_details, &playback),
        playback,
    }
}

fn update_demand<T: PartialEq>(tx: &watch::Sender<T>, next: T) -> bool {
    tx.send_if_modified(|current| {
        if *current == next {
            return false;
        }
        *current = next;
        true
    })
}

pub(crate) fn clear(ui: &AppWindow) {
    ui.invoke_renew_lyric_snapshot(false);
    ui.set_cover_art(Default::default());
    ui.set_lyrics_track_id(Default::default());
    ui.set_lyrics_text(Default::default());
    ui.set_lyrics_lines(Default::default());
    ui.set_lyrics_attribution(Default::default());
    ui.set_lyrics_status(Default::default());
    ui.set_dock_waveform(Default::default());
    ui.set_download_rail(Default::default());
    ui.set_media_status(Default::default());
}

/// UI-thread install. The timer observes local Slint state only; it does not
/// poll the server. A result also checks live Slint state at delivery, so the
/// observation interval can never let data from a different track publish.
pub(crate) fn install(
    ui: &AppWindow,
    access: AccessRx,
    playback: PlaybackRx,
    covers: crate::artwork::Requests,
    epoch: Arc<AtomicU64>,
    seek: impl Fn(&AppWindow, String, LyricSnapshot, i32) + 'static,
) -> Presentation {
    let revision = Arc::new(AtomicU64::new(0));
    {
        let (weak, revision) = (ui.as_weak(), revision.clone());
        ui.on_renew_lyric_snapshot(move |ready| {
            let next = revision.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if let Some(ui) = weak.upgrade() {
                ui.set_lyrics_snapshot(if ready {
                    next.to_string().into()
                } else {
                    Default::default()
                });
            }
        });
    }
    let weak = ui.as_weak();
    ui.on_seek_lyric(move |index, room, snapshot| {
        let Some(ui) = weak.upgrade() else { return };
        if room.is_empty()
            || room != ui.get_room_token()
            || snapshot != ui.get_lyrics_snapshot()
            || !ui.get_can_seek_lyrics()
            || ui.get_lyrics_track_id() != ui.get_now_track_id()
        {
            return;
        }
        let Ok(observed) = snapshot.parse() else {
            return;
        };
        let Some(line) = usize::try_from(index)
            .ok()
            .and_then(|i| ui.get_lyrics_lines().row_data(i))
        else {
            return;
        };
        if lyric_seek::seekable_line(&line, ui.get_lyric_seek_before_ms()) {
            seek(
                &ui,
                room.into(),
                LyricSnapshot::capture(&revision, observed),
                line.start_ms,
            );
        }
    });
    clear(ui);
    lyric_seek::install(ui);
    ui.on_resolve_lyric_position(displayed_lyric_position);
    let initial = demand(ui, 0, &playback);
    let (tx, rx) = watch::channel(initial.clone());
    let (lyrics_tx, lyrics_rx) = watch::channel(LyricDemand::from_ui(ui, initial.clone()));
    let weak = ui.as_weak();
    let observer = Timer::default();
    let shown = Arc::new(Mutex::new(DisplayedScope {
        account: Account::current(&access),
        track: initial.track.clone(),
        revision: initial.display_revision,
    }));
    {
        let (access, shown, playback) = (access.clone(), shown.clone(), playback.clone());
        ui.on_refresh_playback_media(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut next = demand(&ui, 0, &playback);
            next.display_revision =
                bind_display(&ui, &shown, Account::current(&access), &next.track);
            let lyrics = LyricDemand::from_ui(&ui, next.clone());
            let reading = lyrics.needs_read();
            if update_demand(&lyrics_tx, lyrics) && reading {
                ui.set_lyrics_status(Default::default());
            }
            if update_demand(&tx, next) {
                crate::artwork::preview_current(&ui, &access, &covers);
                ui.set_download_rail(Default::default());
            }
        });
        // Page and account changes can happen without a playback update.
        let weak = ui.as_weak();
        observer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_refresh_playback_media();
            }
        });
    }
    let weak = ui.as_weak();
    let worker = Worker::start("desktop-presentation", move || async move {
        tokio::join!(
            run_media(
                weak.clone(),
                access.clone(),
                rx,
                lyrics_rx.clone(),
                shown.clone(),
                playback.clone(),
                epoch.clone()
            ),
            run_lyrics(weak, access, lyrics_rx, shown, playback, epoch),
        );
    });
    Presentation {
        _observer: observer,
        _worker: worker,
    }
}

struct DisplayedScope {
    account: Option<Account>,
    track: String,
    revision: u64,
}

type DisplayBinding = Arc<Mutex<DisplayedScope>>;

impl DisplayedScope {
    fn rebind(&mut self, account: Option<Account>, track: &str) -> bool {
        let same_scope = match (&self.account, &account) {
            (Some(a), Some(b)) => a.same_network(b),
            (None, None) => true,
            _ => false,
        };
        if same_scope && self.track == track {
            return false;
        }
        self.account = account;
        self.track = track.to_owned();
        self.revision = self.revision.wrapping_add(1);
        true
    }
}

// A worker waking on Access must not start reads under a new scope using
// demand that the UI published for the preceding account or network.
fn demand_is_bound(shown: &DisplayBinding, request: &Demand, account: &Account) -> bool {
    let shown = shown.lock().unwrap();
    shown.revision == request.display_revision
        && shown
            .account
            .as_ref()
            .is_some_and(|a| a.same_network(account))
}

fn bind_display(
    ui: &AppWindow,
    shown: &DisplayBinding,
    account: Option<Account>,
    track: &str,
) -> u64 {
    let mut shown = shown.lock().unwrap();
    let changed = shown.rebind(account, track);
    let revision = shown.revision;
    drop(shown);
    if changed {
        clear(ui);
    }
    revision
}

struct Projection {
    art: Option<media::Artwork>,
    waveform: DisplayWaveform,
    lyrics: Option<LyricProjection>,
    status: &'static str,
}

/// Exact publication's one-way display fence, independent of PCM authority.
/// Never drain its event: both a delayed UI delivery and the async observer
/// must see retirement, regardless of which runs first.
struct SavedWatch(AsyncFd<OwnedFd>);

/// Timeout or transient setup error. `Ok(None)` is terminal for this run:
/// absent/retired content or an unsupported watch, not a retry signal.
#[derive(Debug)]
struct RetryWatch;

fn transient_watch_setup(errno: Errno) -> bool {
    matches!(
        errno,
        Errno::AGAIN
            | Errno::INTR
            | Errno::NOSPC
            | Errno::NOMEM
            | Errno::NFILE
            | Errno::MFILE
            | Errno::BUSY
            | Errno::IO
            | Errno::STALE
            | Errno::TIMEDOUT
    )
}

async fn retry_saved_watch<T>(
    mut attempt: impl AsyncFnMut() -> Result<Option<T>, RetryWatch>,
) -> Result<Option<T>, RetryWatch> {
    for delay_ms in [100, 400] {
        if let Ok(result) = attempt().await {
            return Ok(result);
        }
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
    attempt().await
}

impl SavedWatch {
    async fn open(content: SavedContent) -> Result<Option<Arc<Self>>, RetryWatch> {
        retry_saved_watch(async || Self::try_open(content.clone()).await).await
    }

    async fn try_open(content: SavedContent) -> Result<Option<Arc<Self>>, RetryWatch> {
        let events = match saved_disk(move || content.retirement_events())
            .await
            .ok_or(RetryWatch)?
        {
            Ok(Some(events)) => events,
            Err(error) if transient_watch_setup(error) => return Err(RetryWatch),
            _ => return Ok(None),
        };
        // SAFETY: AsyncFd owns this private OwnedFd for its whole lifetime;
        // nothing swaps, closes or repurposes it while registered.
        match unsafe { AsyncFd::register_with_interest(events, Interest::READABLE) } {
            Ok(events) => Ok(Some(Arc::new(Self(events)))),
            Err(error) => {
                let (_, cause) = error.into_parts();
                if cause
                    .raw_os_error()
                    .map(Errno::from_raw_os_error)
                    .is_none_or(transient_watch_setup)
                {
                    Err(RetryWatch)
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn current(&self) -> bool {
        // Only check when preparing/delivering a projection, never on a clock
        // tick. This is a nonblocking check of a kernel event, not file I/O.
        let mut fds = [PollFd::new(self.0.get_ref(), PollFlags::IN)];
        matches!(
            poll(
                &mut fds,
                Some(&Timespec {
                    tv_sec: 0,
                    tv_nsec: 0
                })
            ),
            Ok(0)
        )
    }

    async fn retired(watched: Option<&Self>) {
        let Some(watched) = watched else {
            return pending().await;
        };
        while let Ok(mut ready) = watched.0.readable().await {
            if !watched.current() {
                return;
            }
            // Tokio readiness can be spurious. Do not clear the actual event.
            ready.clear_ready();
        }
    }
}

async fn saved_disk<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    static SLOT: Semaphore = Semaphore::const_new(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        let permit = SLOT.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .ok()
    })
    .await
    .ok()
    .flatten()
}

struct DisplayRead {
    proof: std::sync::Weak<crate::offline::SavedProof>,
    binding: String,
    display_revision: u64,
    duration: Duration,
    waveform: DisplayWaveform,
}

async fn load_saved(
    media: &MediaDelivery,
    saved: SavedPlayback,
    watch: &Arc<SavedWatch>,
    fallback: &mut Option<DisplayRead>,
) {
    let account = &media.delivery.account;
    let duration = saved.duration;
    let reader = account.clone();
    let track = media.request.track.clone();
    let content = saved.content.clone();
    let extras = saved_disk(move || {
        let mut extras = content.read(&reader.api, &reader.session);
        if extras.artwork.is_none() {
            extras.artwork = crate::artwork::saved_fallback(&reader, &track);
        }
        extras
    })
    .await
    .unwrap_or_default();
    let missing = extras.waveform.is_none()
        && media.request.live_details
        && !account.offline
        && duration.is_some_and(|d| !d.is_zero())
        && saved.content.matches(&media.request.track, None);
    let proof = Arc::downgrade(&saved.content.proof);
    let cached = fallback
        .as_ref()
        .filter(|read| read.proof.ptr_eq(&proof) && Some(read.duration) == duration);
    // A verified absence is final only for local playback. Online the
    // recording-bound display read must settle before we choose a fallback.
    let online_absence = extras.waveform_absent && media.request.live_details && !account.offline;
    let mut data = project_saved(
        extras,
        duration,
        media.request.saved_visible,
        account.offline,
    );
    if online_absence {
        data.waveform = DisplayWaveform::Unknown;
    }
    if missing && let Some(read) = cached {
        data.waveform = read.waveform.clone();
    }
    // Keep saved art and lyrics independent of a slow or unavailable waveform.
    media.saved(data, Some(watch.clone()));
    if missing
        && cached.is_none()
        && let Some(duration) = duration
    {
        media.downloading();
        let result = read_with_backoff(
            async || {
                if !watch.current() || !account.matches(&media.delivery.access) {
                    return Ok(DisplayWaveform::Unknown);
                }
                saved
                    .content
                    .display_waveform(&account.api, &account.session, duration)
                    .await
            },
            |error| error == TIMEOUT || error.can_retry_offline_read(),
        )
        .await
        .unwrap_or_default();
        *fallback = Some(DisplayRead {
            proof,
            binding: media.request.loudness_binding.clone(),
            display_revision: media.request.display_revision,
            duration,
            waveform: result.clone(),
        });
        media.waveform(result, Some(watch.clone()));
    }
}

fn project_saved(
    extras: media::saved::SavedExtras,
    duration: Option<Duration>,
    visible: bool,
    offline: bool,
) -> Projection {
    let waveform = match extras.waveform {
        Some(wave) => DisplayWaveform::from(wave).for_decoder(duration),
        None if extras.waveform_absent => DisplayWaveform::Unavailable,
        None => DisplayWaveform::Unknown,
    };
    let lyrics = visible.then(|| {
        extras
            .lyrics
            .filter(|lyrics| {
                // Never use the catalog's fallback duration for a saved timeline.
                lyrics.state != media::LyricsState::Timed
                    || lyrics
                        .lines
                        .last()
                        .zip(duration)
                        .is_some_and(|(line, duration)| {
                            Duration::from_millis(line.start_ms) <= duration
                        })
            })
            .map_or_else(
                || LyricProjection {
                    status: "Lyrics unavailable.",
                    ..Default::default()
                },
                |lyrics| project_lyrics(Ok(lyrics)),
            )
    });
    Projection {
        status: if visible
            && extras.artwork.is_none()
            && !matches!(waveform, DisplayWaveform::Ready(_))
            && offline
        {
            "Offline"
        } else {
            ""
        },
        art: extras.artwork,
        waveform,
        lyrics,
    }
}

async fn load_media(media: &MediaDelivery) -> &'static str {
    let account = &media.delivery.account;
    let id = media.request.track.as_str();
    // Publish either result as soon as it arrives; a delayed artwork request
    // must not stall the dock waveform, and a delayed waveform must not hide art.
    let (art, waveform) = tokio::join!(
        async {
            read_with_backoff(
                async || crate::artwork::player(account, id).await,
                retry_artwork_or_waveform,
            )
            .await
            .map(|art| {
                let available = art.is_some();
                if let Some(art) = art {
                    media.artwork(art);
                }
                available
            })
        },
        async {
            media.downloading();
            read_with_backoff(
                async || media::waveform(&account.api, &account.session, id).await,
                retry_artwork_or_waveform,
            )
            .await
            .inspect_err(|_| media.apply(|ui| ui.set_download_rail(Default::default())))
            .map(|waveform| {
                let display = DisplayWaveform::from(waveform);
                let available = matches!(display, DisplayWaveform::Ready(_));
                let settled = display != DisplayWaveform::Unknown;
                media.waveform(display, None);
                (available, settled)
            })
        },
    );
    match (art, waveform) {
        (Ok(true), Ok((true, _))) => "",
        (Ok(false), Ok((false, true))) => "No cover art or waveform is available.",
        (Ok(true), _) | (_, Ok((true, _))) => "Some Now Playing media is unavailable.",
        _ => "Now Playing media is unavailable.",
    }
}

#[derive(Default)]
struct LyricProjection {
    text: Option<String>,
    lines: Vec<media::LyricLine>,
    attribution: String,
    status: &'static str,
}

fn project_lyrics(result: Result<media::Lyrics, ApiError>) -> LyricProjection {
    use media::LyricsState::*;
    let mut projected = LyricProjection::default();
    projected.status = match result.as_ref().map(|lyrics| lyrics.state) {
        Ok(NotFound) | Err(ApiError { status: 404, .. }) => "No lyrics for this track.",
        Ok(Pending) => "Lyrics aren’t ready.",
        Ok(Plain | Timed | Instrumental) => "",
        Ok(Unavailable | Error) | Err(_) => "Lyrics unavailable.",
    };
    if let Ok(lyrics) = result {
        match lyrics.state {
            Timed => projected.lines = lyrics.lines,
            Plain => projected.text = lyrics.plain_text.map(lyric_display_text),
            Instrumental => projected.text = Some("Instrumental".into()),
            _ => return projected,
        }
        if let Some(attribution) = lyrics.attribution {
            projected.attribution = format!("Lyrics source: {}", attribution.name);
        }
    }
    projected
}

// Unpainted trailing spaces must not widen the viewport or erase hard breaks.
fn lyric_display_text(text: String) -> String {
    fn trim_padding(line: &str) -> &str {
        line.trim_end_matches(|ch: char| {
            ch.is_whitespace() && !matches!(ch, '\u{85}' | '\u{2028}' | '\u{2029}')
        })
    }
    if text
        .split('\n')
        .any(|line| trim_padding(line).len() != line.len())
    {
        text.split('\n')
            .map(trim_padding)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        text
    }
}

fn lyric_model(lines: Vec<media::LyricLine>) -> ModelRc<TimedLyricLine> {
    let lines = lines
        .into_iter()
        .map(|line| TimedLyricLine {
            start_ms: line.start_ms as i32, // bounded by parse_lyrics
            sung: !line.text.trim().is_empty(),
            text: lyric_display_text(line.text).into(),
        })
        .collect::<Vec<_>>();
    ModelRc::new(VecModel::from(lines))
}

/// Recheck the immutable timed model at async engine admission as well as at
/// gesture release. It is retired before a clear or replacement.
pub(crate) struct LyricSnapshot {
    revision: Arc<AtomicU64>,
    observed: u64,
}

impl LyricSnapshot {
    pub(crate) fn capture(revision: &Arc<AtomicU64>, observed: u64) -> Self {
        Self {
            revision: revision.clone(),
            observed,
        }
    }

    pub(crate) fn is_current(&self) -> bool {
        self.revision.load(Ordering::SeqCst) == self.observed
    }
}

// Called from the reader's binding with the same projection as the seek bar.
// The immutable row model is constructed only on delivery, not on clock ticks.
fn displayed_lyric_position(
    lines: ModelRc<TimedLyricLine>,
    elapsed: f32,
    duration: f32,
) -> LyricPosition {
    let mut position = LyricPosition {
        current: -1,
        played: -1,
    };
    let Some(last) = media::active_lyric_line(
        lines.row_count(),
        |i| u64::try_from(lines.row_data(i)?.start_ms).ok(),
        elapsed,
        duration,
    ) else {
        return position;
    };
    let Some(latest) = lines.row_data(last) else {
        return position;
    };
    // During a stanza break the played position stays at the last sung cue,
    // but no row is highlighted. Keep real lyrics with a shared timestamp.
    let timestamp = latest.start_ms;
    for (offset, line) in std::iter::once(latest)
        .chain((0..last).rev().map_while(|i| lines.row_data(i)))
        .enumerate()
    {
        if line.sung {
            position.played = (last - offset) as i32;
            if line.start_ms == timestamp {
                position.current = position.played;
            }
            break;
        }
    }
    position
}

async fn run_lyrics(
    ui: slint::Weak<AppWindow>,
    mut access: AccessRx,
    mut wanted: watch::Receiver<LyricDemand>,
    shown: DisplayBinding,
    playback: PlaybackRx,
    epoch: Arc<AtomicU64>,
) {
    loop {
        access.mark_unchanged();
        let account = Account::current(&access);
        let request = wanted.borrow_and_update().clone();
        if let Some(account) = account.as_ref().filter(|a| {
            !a.offline && request.needs_read() && demand_is_bound(&shown, &request.view, a)
        }) {
            let authority = access.clone();
            let result = tokio::select! {
                biased;
                change = scope_changed(&mut access, Some(account)) => { if !change { break } continue; }
                change = wanted.changed() => { if change.is_err() { break } continue; }
                result = read_with_backoff(
                    async || {
                        // The observer may not yet have seen a route or occurrence
                        // change right before this backoff elapsed. Check live UI
                        // state before issuing each GET, not just when publishing.
                        let (tx, live) = oneshot::channel();
                        let (demand, playback) = (request.clone(), playback.clone());
                        let _ = ui.upgrade_in_event_loop(move |ui| {
                            let _ = tx.send(demand.matches(&ui) && demand.view.current(&ui, &playback));
                        });
                        if live.await != Ok(true)
                            || epoch.load(Ordering::SeqCst) != account.epoch
                            || !account.matches(&authority)
                        {
                            return Ok(None);
                        }
                        media::lyrics(&account.api, &account.session, &request.view.track)
                            .await
                            .map(Some)
                    },
                    retry_lyrics_read,
                ) => result,
            };
            if let Some(result) = result.transpose() {
                Delivery {
                    ui: ui.clone(),
                    access: access.clone(),
                    account: account.clone(),
                    shown: shown.clone(),
                    playback: playback.clone(),
                    epoch: epoch.clone(),
                }
                .lyrics(request, project_lyrics(result));
            }
        }
        // A bounded read per demand, not polling. Valid DTOs (including pending
        // and error) are snapshots, not progress signals for a client-owned job.
        tokio::select! {
            change = scope_changed(&mut access, account.as_ref()) => { if !change { break } }
            change = wanted.changed() => { if change.is_err() { break } }
        }
    }
}

async fn run_media(
    ui: slint::Weak<AppWindow>,
    mut access: AccessRx,
    mut wanted: watch::Receiver<Demand>,
    mut lyrics: watch::Receiver<LyricDemand>,
    shown: DisplayBinding,
    playback: PlaybackRx,
    epoch: Arc<AtomicU64>,
) {
    let mut watched_run = None;
    let mut watch = None;
    // A new display source needs its own lifetime watch. Reusing an exact
    // publication through a pause or seek leaves the original watch armed.
    let mut fallback: Option<DisplayRead> = None;
    let mut watch_setup_failed = false;
    let mut retry_setup = false;
    loop {
        access.mark_unchanged();
        let account = Account::current(&access);
        let request = wanted.borrow_and_update().clone();
        let saved = request.playback.saved.clone();
        let selected = saved.as_ref().map(|s| s.run);
        let visible = request.saved_visible;
        if fallback.as_ref().is_some_and(|read| {
            read.display_revision != request.display_revision
                || !request.live_details
                || ((watched_run != selected || read.binding != request.loudness_binding)
                    && !matches!(read.waveform, DisplayWaveform::Ready(_)))
        }) {
            fallback = None;
        }
        // Only a new run or reopening Now Playing can restart an exhausted
        // temporary setup budget.
        if watched_run != selected || retry_setup {
            let opened = if let Some(saved) = &saved {
                tokio::select! {
                    biased;
                    change = scope_changed(&mut access, account.as_ref()) => { if !change { break } continue; }
                    change = wanted.changed() => { if change.is_err() { break } continue; }
                    opened = SavedWatch::open(saved.content.clone()) => opened,
                }
            } else {
                Ok(None)
            };
            watch_setup_failed = opened.is_err();
            retry_setup = false;
            watch = opened.ok().flatten();
            watched_run = selected;
        }
        if watch.as_ref().is_some_and(|w| !w.current()) {
            watch = None;
        }
        let active_watch = watch.as_ref();
        if let Some(account) = account
            .as_ref()
            .filter(|a| !request.track.is_empty() && demand_is_bound(&shown, &request, a))
        {
            let media = MediaDelivery {
                delivery: Delivery {
                    ui: ui.clone(),
                    access: access.clone(),
                    account: account.clone(),
                    shown: shown.clone(),
                    playback: playback.clone(),
                    epoch: epoch.clone(),
                },
                request,
                wanted: wanted.clone(),
            };
            if let (Some(saved), Some(active)) = (saved, active_watch) {
                tokio::select! {
                    biased;
                    change = scope_changed(&mut access, Some(account)) => { if !change { break } continue; }
                    change = wanted.changed() => { if change.is_err() { break } continue; }
                    _ = SavedWatch::retired(active_watch.map(Arc::as_ref)) => continue,
                    _ = load_saved(&media, saved, active, &mut fallback) => (),
                }
            } else if media.request.playback.saved.is_some()
                || !media.request.live_details
                || account.offline
            {
                // A missing/retired watch fails closed for extras only. This
                // path must not issue a track-ID request for a private input.
                media.saved(no_saved_projection(visible, account.offline), None);
            } else {
                let status = tokio::select! {
                    biased;
                    change = scope_changed(&mut access, Some(account)) => { if !change { break } continue; }
                    change = wanted.changed() => { if change.is_err() { break } continue; }
                    status = load_media(&media) => status,
                };
                media.apply(move |ui| ui.set_media_status(status.into()));
            }
        }
        let opened = lyrics.borrow_and_update().open_generation;
        tokio::select! {
            change = scope_changed(&mut access, account.as_ref()) => { if !change { break } }
            change = wanted.changed() => { if change.is_err() { break } }
            _ = SavedWatch::retired(active_watch.map(Arc::as_ref)) => (),
            result = lyrics.wait_for(|q| q.visible && q.open_generation != opened), if watch_setup_failed => {
                if result.is_err() { break; }
                retry_setup = true;
            }
        }
    }
}

#[derive(Clone)]
struct Delivery {
    ui: slint::Weak<AppWindow>,
    access: AccessRx,
    account: Account,
    shown: DisplayBinding,
    playback: PlaybackRx,
    epoch: Arc<AtomicU64>,
}

impl Delivery {
    fn update(
        self,
        request: Demand,
        current: impl FnOnce(&AppWindow) -> bool + Send + 'static,
        apply: impl FnOnce(AppWindow, String) + Send + 'static,
    ) {
        let Self {
            ui,
            access,
            account,
            shown,
            playback,
            epoch,
        } = self;
        let _ = ui.upgrade_in_event_loop(move |ui| {
            if epoch.load(Ordering::SeqCst) != account.epoch
                || !account.matches(&access)
                || !request.current(&ui, &playback)
            {
                return;
            }
            // Record a live track change even if the timer hasn't observed it.
            let live = ui.get_now_track_id();
            let revision = bind_display(&ui, &shown, Some(account), live.as_str());
            if live.as_str() == request.track
                && revision == request.display_revision
                && current(&ui)
            {
                apply(ui, request.track);
            }
        });
    }

    fn lyrics(self, request: LyricDemand, lyrics: LyricProjection) {
        self.update(
            request.view.clone(),
            move |ui| request.matches(ui),
            move |ui, track| apply_lyrics(&ui, track, lyrics),
        );
    }
}

struct MediaDelivery {
    delivery: Delivery,
    request: Demand,
    wanted: watch::Receiver<Demand>,
}

impl MediaDelivery {
    fn apply(&self, apply: impl FnOnce(AppWindow) + Send + 'static) {
        let binding = self.request.loudness_binding.clone();
        let wanted = self.wanted.clone();
        self.delivery.clone().update(
            self.request.clone(),
            move |ui| {
                matches!(wanted.has_changed(), Ok(false))
                    && ui.get_loudness_source_token() == binding
            },
            move |ui, _| apply(ui),
        );
    }

    fn artwork(&self, art: media::Artwork) {
        self.apply(move |ui| ui.set_cover_art(artwork_image(art)));
    }

    fn downloading(&self) {
        // Paint only. A matching measured waveform always takes precedence.
        self.apply(|ui| {
            ui.set_download_rail(ModelRc::new(VecModel::from(vec![0.5; DISPLAY_BINS])))
        });
    }

    fn waveform(&self, display: DisplayWaveform, watch: Option<Arc<SavedWatch>>) {
        let track = self.request.track.clone();
        let binding = self.request.loudness_binding.clone();
        self.apply(move |ui| {
            ui.set_download_rail(Default::default());
            let samples = waveform_model(&track, &binding, &display);
            // The dock checks identity and duration at paint time. Reports can
            // arrive after analysis, or become incompatible after it loads.
            if watch.as_ref().is_none_or(|watch| watch.current()) {
                ui.set_dock_waveform(samples);
            }
        });
    }

    fn saved(&self, data: Projection, watch: Option<Arc<SavedWatch>>) {
        let track = self.request.track.clone();
        let binding = self.request.loudness_binding.clone();
        let visible = self.request.saved_visible;
        let offline = self.delivery.account.offline;
        let selected = self.request.playback.saved.is_some();
        self.apply(move |ui| {
            let live = || !selected || watch.as_ref().is_some_and(|watch| watch.current());
            let art = if live() {
                data.art.map(artwork_image)
            } else {
                None
            };
            let samples = waveform_model(&track, &binding, &data.waveform);
            // Recheck the exact inode after building the display models. A
            // queued result must not repaint an already-unlinked publication.
            if live() {
                ui.set_cover_art(art.unwrap_or_default());
                ui.set_dock_waveform(samples);
                ui.set_media_status(data.status.into());
                if let Some(lyrics) = data.lyrics {
                    apply_lyrics(&ui, track, lyrics);
                }
            } else {
                clear(&ui);
                let empty = no_saved_projection(visible, offline);
                ui.set_media_status(empty.status.into());
                if let Some(lyrics) = empty.lyrics {
                    apply_lyrics(&ui, track, lyrics);
                }
            }
        });
    }
}

fn artwork_image(art: media::Artwork) -> slint::Image {
    slint::Image::from_rgba8(SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        &art.rgba, art.width, art.height,
    ))
}

fn waveform_model(track: &str, binding: &str, display: &DisplayWaveform) -> DockWaveform {
    let mut model = DockWaveform {
        track_id: track.into(),
        binding: binding.into(),
        unavailable: *display == DisplayWaveform::Unavailable,
        ..Default::default()
    };
    if let DisplayWaveform::Ready(envelope) = display {
        let duration = envelope.duration.as_secs_f32();
        let tolerance = envelope.duration_tolerance().as_secs_f32();
        model.min_seconds = duration - tolerance;
        model.max_seconds = duration + tolerance;
        model.samples = ModelRc::new(VecModel::from(seekbar::timeline_levels(&envelope.bins)));
    }
    model
}

fn no_saved_projection(visible: bool, offline: bool) -> Projection {
    Projection {
        status: if offline { "Offline" } else { "" },
        ..project_saved(media::saved::SavedExtras::default(), None, visible, offline)
    }
}

fn apply_lyrics(ui: &AppWindow, track: String, lyrics: LyricProjection) {
    ui.invoke_renew_lyric_snapshot(!lyrics.lines.is_empty());
    ui.set_lyrics_text(lyrics.text.unwrap_or_default().into());
    ui.set_lyrics_lines(lyric_model(lyrics.lines));
    ui.set_lyrics_attribution(lyrics.attribution.into());
    ui.set_lyrics_status(lyrics.status.into());
    ui.set_lyrics_track_id(track.into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Origin;

    #[tokio::test]
    async fn saved_watch_setup_retries_only_temporary_failures_with_a_fixed_budget() {
        let mut attempts = 0;
        let recovered = retry_saved_watch(async || {
            attempts += 1;
            if attempts == 1 {
                Err(RetryWatch)
            } else {
                Ok(Some(()))
            }
        })
        .await
        .unwrap();
        assert_eq!((attempts, recovered), (2, Some(())));

        let mut attempts = 0;
        let terminal = retry_saved_watch(async || {
            attempts += 1;
            Ok::<_, RetryWatch>(None::<()>)
        })
        .await
        .unwrap();
        assert_eq!((attempts, terminal), (1, None));

        let mut attempts = 0;
        let exhausted = retry_saved_watch::<()>(async || {
            attempts += 1;
            Err(RetryWatch)
        })
        .await;
        assert!(exhausted.is_err());
        assert_eq!(attempts, 3);
        assert!(transient_watch_setup(Errno::NOSPC));
        assert!(!transient_watch_setup(Errno::ACCESS));
    }

    #[tokio::test]
    async fn held_saved_projection_retires_on_remove_or_replacement_while_pcm_drains() {
        use crate::{
            audio::Audio,
            offline::OfflineStore,
            player::{Authority, Status},
        };
        use std::{fs, os::unix::fs::DirBuilderExt};

        let api = Api::new(Origin::parse("https://synthetic.invalid").unwrap()).unwrap();
        let session = api.test_session();
        session.set_offline(true);
        let wav = {
            let samples = 16_000_u32;
            let data = 2 * samples;
            let mut wav = b"RIFF".to_vec();
            wav.extend((36 + data).to_le_bytes());
            wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data");
            wav.extend(data.to_le_bytes());
            wav.extend((0..samples).flat_map(|_| 14_000_i16.to_le_bytes()));
            wav
        };
        for replace in [false, true] {
            struct Fixture(std::path::PathBuf);
            impl Drop for Fixture {
                fn drop(&mut self) {
                    let _ = fs::remove_dir_all(&self.0);
                }
            }
            let root = Fixture(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
            fs::DirBuilder::new().mode(0o700).create(&root.0).unwrap();
            let store = OfflineStore::open(&root.0).unwrap();
            let id = "track";
            store.test_install_content(&api, &session, id, &wav);
            let input = store.read(&api, &session, id).unwrap();
            let (mixer, mut samples) = rodio::mixer::mixer(1, 8000);
            let mut audio = Audio::new(
                None,
                false,
                Arc::new(AtomicU64::new(1)),
                1,
                Default::default(),
            );
            audio.use_test_streaming_output(mixer, 1, 8000);
            assert_eq!(
                audio.play(
                    id.into(),
                    input.source.clone(),
                    0.0,
                    2.0,
                    Authority::offline()
                ),
                Status::Ok
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                while !samples.by_ref().take(16).any(|s| s > 0.1) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            let display = audio.saved_playback(id, Some(input.recording)).unwrap();
            let watch = SavedWatch::open(display.content.clone())
                .await
                .unwrap()
                .unwrap();
            let held = display.content.read(&api, &session);
            assert!(held.artwork.is_some() && held.waveform.is_some() && held.lyrics.is_some());
            // Sample every publication, including the empty decoder between a
            // seek and verified readmission. Even one change would reset the
            // dock, rebuild the lyric model or restart a pending waveform GET.
            let mut slot = PlaybackSlot::default();
            assert!(slot.update(Some(display.clone()), false, false));
            let initial = slot.clone();
            let admission = |run, duration| SavedPlayback {
                run,
                content: store
                    .read(&api, &session, id)
                    .unwrap()
                    .source
                    .saved_content()
                    .unwrap(),
                duration,
            };
            for frame in [
                None, // projected pause
                None, // paused, decoder stopped
                None, // seek while paused
                None, // resume, verifying file
                Some(admission(display.run + 1, None)),
                Some(admission(display.run + 1, display.duration)),
                None, // playing seek
                Some(admission(display.run + 2, display.duration)),
            ] {
                let waiting = frame.is_none();
                assert!(!slot.update(frame, true, waiting));
                assert_eq!(slot, initial);
            }
            // No transfer across a new visit, a stream or a failed admission.
            assert!(slot.clone().update(None, false, true));
            assert!(slot.clone().update(None, true, false));
            let changed = admission(display.run + 3, Some(Duration::from_secs(31)));
            assert!(slot.clone().update(Some(changed), true, false));
            let held_delivery = watch.clone();
            assert!(held_delivery.current());
            let observer = tokio::spawn(async move { SavedWatch::retired(Some(&watch)).await });

            if replace {
                // Same track, digest and duration, but a different file publication.
                let original = fs::read_dir(&root.0)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|path| {
                        !path
                            .file_name()
                            .unwrap()
                            .as_encoded_bytes()
                            .starts_with(b".")
                    })
                    .unwrap();
                let temporary = root.0.join(".replacement");
                fs::copy(&original, &temporary).unwrap();
                fs::rename(&temporary, &original).unwrap();
                assert_eq!(
                    store.read(&api, &session, id).unwrap().recording,
                    input.recording
                );
                let fresh = admission(display.run + 4, display.duration);
                assert!(slot.update(Some(fresh), true, false));
            } else {
                assert!(store.remove(&api, &session, id).unwrap());
            }
            // Exactly the nonblocking guard used by the UI before it paints
            // a held result. It cannot consume the already-rendered view's wakeup.
            assert!(!held_delivery.current());
            tokio::time::timeout(Duration::from_secs(1), observer)
                .await
                .unwrap()
                .unwrap();
            assert!(
                SavedWatch::open(input.source.saved_content().unwrap())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                !input.source.may_start(),
                "new playback must re-admit the file"
            );
            assert_eq!(audio.run_identity(), Some(display.run));
            assert!(
                samples.by_ref().take(16).any(|s| s > 0.1),
                "already-admitted PCM must keep draining"
            );
        }
    }

    #[test]
    fn dock_fallback_needs_settled_evidence_for_this_binding() {
        use media::WaveformState::*;
        let mut content = media::saved::tests::content("track");
        content["waveform"]["bins"] = serde_json::json!([0, 0, 0, 0]);
        let body = serde_json::to_vec(&content).unwrap();
        let mut wave = media::saved::decode_extras(&body, "track")
            .waveform
            .unwrap();
        let model = |display| waveform_model("track", "binding", &display);
        let silence = model(wave.clone().into());
        assert!(!silence.unavailable && silence.samples.row_count() > 0);
        assert!(silence.samples.iter().all(|v| v == 0.0));
        wave.envelope = None;
        for state in [
            Ready,
            Queued,
            Running,
            Missing,
            Unavailable,
            Unsupported,
            Stale,
            Error,
            Timeout,
            Cancelled,
        ] {
            wave.state = state;
            let dock = model(wave.clone().into());
            assert_eq!(dock.track_id, "track");
            assert_eq!(dock.binding, "binding");
            assert_eq!(dock.samples.row_count(), 0);
            assert_eq!(
                dock.unavailable,
                !matches!(state, Ready | Queued | Running),
                "{state:?}"
            );
        }
        let absent = media::saved::decode_extras(b"{}", "track");
        assert!(model(project_saved(absent, None, false, true).waveform).unavailable);
        assert!(!model(no_saved_projection(false, true).waveform).unavailable);
        assert!(!model(DisplayWaveform::Unknown).unavailable);
    }

    #[test]
    fn saved_waveform_and_timed_lyrics_require_decoder_timing() {
        let body = serde_json::to_vec(&media::saved::tests::content("track")).unwrap();
        let project = |duration, visible| {
            project_saved(
                media::saved::decode_extras(&body, "track"),
                duration,
                visible,
                true,
            )
        };
        let playing = project(Some(Duration::from_secs(1)), true);
        assert!(
            matches!(playing.waveform, DisplayWaveform::Ready(w) if w.duration == Duration::from_secs(1))
        );
        let lines = playing.lyrics.unwrap().lines;
        assert_eq!(lines[1].start_ms, 500);
        let position = displayed_lyric_position(lyric_model(lines), 0.6, 1.0);
        assert_eq!((position.current, position.played), (1, 1));
        assert!(playing.art.is_some());
        for duration in [None, Some(Duration::from_millis(300))] {
            let wrong = project(duration, true);
            assert_eq!(
                wrong.waveform,
                if duration.is_some() {
                    DisplayWaveform::Unavailable
                } else {
                    DisplayWaveform::Unknown
                }
            );
            assert!(wrong.lyrics.unwrap().lines.is_empty());
            assert!(wrong.art.is_some());
        }
        let dock = project(Some(Duration::from_secs(1)), false);
        assert!(
            dock.art.is_some()
                && matches!(dock.waveform, DisplayWaveform::Ready(_))
                && dock.lyrics.is_none()
        );
    }

    #[test]
    fn downloaded_levels_survive_a_clock_label_change_but_require_decoder_agreement() {
        let mut content = media::saved::tests::content("track");
        let wave = &mut content["waveform"];
        wave["frames"] = serde_json::json!(253_000);
        wave["sampleRate"] = serde_json::json!(1_000);
        wave["durationSeconds"] = serde_json::json!(253.0);
        wave["bins"] = serde_json::json!(vec![100; 2048]);
        let body = serde_json::to_vec(&content).unwrap();
        let waveform = media::saved::decode_extras(&body, "track")
            .waveform
            .unwrap();
        let check = |ms| {
            DisplayWaveform::from(waveform.clone()).for_decoder(Some(Duration::from_millis(ms)))
        };
        // The catalog reads 4:13, while the decoder clock floors to 4:12.
        assert!(matches!(check(252_959), DisplayWaveform::Ready(_)));
        assert!(matches!(check(252_750), DisplayWaveform::Ready(_)));
        assert_eq!(check(252_749), DisplayWaveform::Unavailable);
        assert_eq!(check(0), DisplayWaveform::Unknown);
        assert_eq!(
            DisplayWaveform::from(waveform).for_decoder(None),
            DisplayWaveform::Unknown
        );
    }

    #[test]
    fn a_display_rebind_invalidates_receipts_even_when_the_track_returns() {
        let mut scope = DisplayedScope {
            account: None,
            track: "first".into(),
            revision: 0,
        };
        assert!(scope.rebind(None, "second"));
        assert!(scope.rebind(None, "first"));
        assert!(!scope.rebind(None, "first"));
        assert_eq!(scope.revision, 2);
    }

    #[test]
    fn lyric_demand_only_revalidates_negatives_on_a_new_request() {
        let mut negative = LyricDemand {
            view: Demand {
                track: "same-track".into(),
                display_revision: 1,
                loudness_binding: String::new(),
                live_details: true,
                saved_visible: false,
                playback: PlaybackSlot::default(),
            },
            visible: true,
            occurrence: "online:1:chain:1".into(),
            open_generation: 1,
            available: false,
        };
        let (tx, mut rx) = watch::channel(negative.clone());
        assert!(negative.needs_read());
        assert!(!update_demand(&tx, negative.clone())); // clock/observer tick
        negative.open_generation += 1; // reopen
        assert!(update_demand(&tx, negative.clone()));
        assert!(rx.borrow_and_update().needs_read());
        negative.occurrence = "online:1:chain:2".into();
        assert!(update_demand(&tx, negative.clone()));
        assert!(rx.borrow_and_update().needs_read());
        let mut accepted = negative;
        accepted.available = true;
        accepted.occurrence = "online:1:chain:3".into();
        accepted.open_generation += 1;
        assert!(!accepted.needs_read());
    }

    #[tokio::test]
    async fn lyric_reads_retry_only_transient_failures_with_a_fixed_budget() {
        let mut calls = 0;
        let unavailable = ApiError {
            status: 503,
            ..TIMEOUT
        };
        let result = read_with_backoff(
            async || {
                calls += 1;
                Err::<(), _>(unavailable)
            },
            retry_lyrics_read,
        )
        .await;
        assert_eq!(result, Err(unavailable));
        assert_eq!(calls, 3);

        for status in [0, 400, 401, 403, 404, 429, 501, 505, 511] {
            let failure = ApiError {
                message: "Permanent test failure",
                status,
                expired: status == 401,
            };
            let mut calls = 0;
            let result = read_with_backoff(
                async || {
                    calls += 1;
                    Err::<(), _>(failure)
                },
                retry_lyrics_read,
            )
            .await;
            assert_eq!(result, Err(failure));
            assert_eq!(calls, 1, "status {status}");
        }
    }

    #[test]
    fn lyrics_keep_missing_pending_and_failure_distinct() {
        let server_lyrics = |state| media::Lyrics {
            track_id: "track".into(),
            recording_version: "v1".into(),
            source_generation: "1".into(),
            state,
            plain_text: None,
            lines: Vec::new(),
            reason: None,
            provenance: None,
            attribution: None,
        };
        use media::LyricsState::*;
        assert_eq!(project_lyrics(Err(TIMEOUT)).status, "Lyrics unavailable.");
        assert_eq!(
            project_lyrics(Err(ApiError {
                status: 404,
                ..TIMEOUT
            }))
            .status,
            "No lyrics for this track."
        );
        for (state, expected) in [
            (Error, "Lyrics unavailable."),
            (Unavailable, "Lyrics unavailable."),
            (Pending, "Lyrics aren’t ready."),
            (NotFound, "No lyrics for this track."),
        ] {
            let result = project_lyrics(Ok(server_lyrics(state)));
            assert!(result.text.is_none());
            assert_eq!(result.status, expected);
            assert!(result.lines.is_empty());
        }
        let result = project_lyrics(Ok(server_lyrics(Instrumental)));
        assert_eq!(result.text.as_deref(), Some("Instrumental"));
        assert!(result.status.is_empty());
    }

    #[test]
    fn lyrics_project_clock_changes_and_replace_timed_rows_with_plain() {
        let mut lyrics = media::Lyrics {
            track_id: "track".into(),
            recording_version: "v1".into(),
            source_generation: "local-v1".into(),
            state: media::LyricsState::Timed,
            plain_text: Some("Alternate transcription".into()),
            lines: ["First   ", " \t", "Second", ""]
                .into_iter()
                .zip([500, 1000, 1500, 1500])
                .map(|(text, start_ms)| media::LyricLine {
                    start_ms,
                    text: text.into(),
                })
                .collect(),
            reason: None,
            provenance: None,
            attribution: Some(media::Attribution {
                name: "Fixture".into(),
                ownership: media::AttributionOwnership::Library,
                url: None,
            }),
        };
        let timed = project_lyrics(Ok(lyrics.clone()));
        assert!(timed.text.is_none());
        assert_eq!(timed.attribution, "Lyrics source: Fixture");
        let rows = lyric_model(timed.lines);
        for (elapsed, expected) in [
            (0.0, (-1, -1)),
            (0.5, (0, 0)),
            (1.0, (-1, 0)),
            (1.25, (-1, 0)),
            (1.5, (2, 2)),
            (0.75, (0, 0)),
            (0.0, (-1, -1)),
        ] {
            let position = displayed_lyric_position(rows.clone(), elapsed, 2.0);
            assert_eq!((position.current, position.played), expected);
        }
        assert_eq!(rows.row_data(0).unwrap().text, "First");
        assert_eq!(rows.row_data(1).unwrap().text, "");
        assert_eq!(rows.row_data(2).unwrap().text, "Second");

        lyrics.state = media::LyricsState::Plain;
        lyrics.lines.clear();
        lyrics.plain_text = Some("Plain verse\t \n \n  Second stanza\n".into());
        let plain = project_lyrics(Ok(lyrics));
        assert_eq!(
            plain.text.as_deref(),
            Some("Plain verse\n\n  Second stanza\n")
        );
        assert_eq!(plain.attribution, "Lyrics source: Fixture");
        let position = displayed_lyric_position(lyric_model(plain.lines), 1.5, 2.0);
        assert_eq!((position.current, position.played), (-1, -1));
    }

    #[tokio::test]
    async fn expired_offline_credentials_do_not_cancel_local_media_but_revocation_does() {
        let api = Arc::new(Api::new(Origin::parse("https://example.invalid").unwrap()).unwrap());
        let session = api.test_session();
        session.set_offline(true);
        session.test_expire_without_revoking();
        let (_tx, mut rx) = watch::channel(Some(Access {
            epoch: 7,
            api,
            session: session.clone(),
            offline: true,
            personal: Default::default(),
        }));
        let account = Account::current(&rx).unwrap();
        assert!(session.is_expired());
        let change = scope_changed(&mut rx, Some(&account));
        tokio::pin!(change);
        assert!(futures_util::poll!(&mut change).is_pending());
        session.retire_local_grant();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), change)
                .await
                .unwrap()
        );
    }

    #[test]
    fn scope_ignores_recent_updates_but_fences_even_quick_offline_roundtrips() {
        let api = Arc::new(Api::new(Origin::parse("https://example.invalid").unwrap()).unwrap());
        let session = api.test_session();
        let mut access = Access {
            epoch: 7,
            api,
            session: session.clone(),
            offline: false,
            personal: Default::default(),
        };
        let (tx, rx) = watch::channel(Some(access.clone()));
        let account = Account::current(&rx).unwrap();
        access.personal = Default::default();
        tx.send_replace(Some(access.clone()));
        assert!(account.matches(&rx));
        session.set_offline(true);
        assert!(!account.matches(&rx));
        assert!(Account::current(&rx).unwrap().offline);
        session.set_offline(false);
        assert!(!account.matches(&rx));
        let resumed = Account::current(&rx).unwrap();
        assert!(account.same(&resumed));
        assert!(resumed.matches(&rx));
        access.epoch += 1;
        tx.send_replace(Some(access));
        assert!(!resumed.matches(&rx));
        assert!(!resumed.same(&Account::current(&rx).unwrap()));
    }
}
