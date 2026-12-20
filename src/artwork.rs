//! Catalog cover art for accepted desk snapshots. Desk reconciles visible covers
//! in the same UI callback as the new models.
//! An empty image lets Slint render its monogram; there is no fallback URL.

#[path = "artwork/disk.rs"]
mod disk;
#[path = "artwork/playlist.rs"]
mod playlist;
#[path = "artwork/source.rs"]
mod source;
pub(crate) use source::{player, saved_fallback};

use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use futures_util::{StreamExt, stream};
use image::{DynamicImage, RgbaImage};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use tokio::sync::{broadcast, watch};

use crate::{
    AppWindow,
    api::catalog::CatalogKind,
    desk::Access,
    media, offline,
    pages::{Page, Route, Row, RowKey},
    presentation::{Account, Worker, scope_changed},
};

#[cfg(test)]
const WINDOW: usize = 12;
const MAX_IN_FLIGHT: usize = 3;
const MAX_BODY: usize = 2 * 1024 * 1024;
const THUMBNAIL: u32 = 256;
const CACHE_BYTES: usize = 6 * 1024 * 1024;
const CACHE_ENTRIES: usize = 64;
const COVER_TTL: Duration = Duration::from_secs(600);
const MISSING_TTL: Duration = Duration::from_secs(180);

#[derive(Clone)]
pub(crate) struct Request {
    pub epoch: u64,
    pub generation: u64,
    pub route: Route,
    pub page: Arc<Page>,
    pub ranked: Option<Arc<Page>>,
    pub show_ranked: bool,
    pub window: Range<usize>,
    // Absolute page indices for just this display window. Some([]) means no matches.
    pub filtered: Option<Vec<usize>>,
}

pub(crate) type Requests = watch::Receiver<Option<Request>>;
type AccessRx = watch::Receiver<Option<Access>>;

fn filtered_window(matches: &impl Model<Data = i32>, window: &Range<usize>) -> Vec<usize> {
    (window.start..window.end.min(matches.row_count()))
        // Never shift later covers into a missing or invalid slot.
        .map(|i| matches.row_data(i).unwrap_or(-1) as usize)
        .collect()
}

impl Request {
    pub(crate) fn set_viewport(&mut self, ui: &AppWindow) -> bool {
        let start = ui.get_artwork_start().max(0);
        let window = start as usize..ui.get_artwork_end().max(start) as usize;
        let show_ranked = ui.get_history_show_top();
        let filtered = match &self.route {
            // Album tracks deliberately share the one hero sleeve.
            Route::Album(_) => Some(Vec::new()),
            Route::Search(_) | Route::Artist(_) => {
                Some(filtered_window(&ui.get_spotlight_sources(), &window))
            }
            Route::Playlist(_) | Route::SavedCollection(_) if ui.get_playlist_filtered() => {
                Some(filtered_window(&ui.get_playlist_matches(), &window))
            }
            _ => None,
        };
        if self.window == window && self.show_ranked == show_ranked && self.filtered == filtered {
            return false;
        }
        self.window = window;
        self.show_ranked = show_ranked;
        self.filtered = filtered;
        true
    }

    fn display_key(&self, ranked: bool, display: usize) -> Option<Key> {
        let index = match &self.filtered {
            Some(indices) => *indices.get(display.checked_sub(self.window.start)?)?,
            None => display,
        };
        self.rows(ranked).get(index).and_then(Key::for_row)
    }

    fn rows(&self, ranked: bool) -> &[Row] {
        if ranked {
            self.ranked
                .as_ref()
                .map(|p| p.rows.as_slice())
                .unwrap_or_default()
        } else {
            &self.page.rows
        }
    }

    fn current(&self, requests: &Requests) -> bool {
        requests.has_changed().is_ok()
            && requests.borrow().as_ref().is_some_and(|next| {
                self.epoch == next.epoch
                    && self.generation == next.generation
                    && self.route == next.route
                    && self.window == next.window
                    && self.filtered == next.filtered
                    && self.show_ranked == next.show_ranked
                    && (!self.show_ranked
                        || match (&self.ranked, &next.ranked) {
                            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                            (None, None) => true,
                            _ => false,
                        })
                    && Arc::ptr_eq(&self.page, &next.page)
            })
    }
}

pub(crate) struct Handle {
    // Drop in this order: queued UI callbacks lose authority before worker shutdown.
    _lifetime: Arc<()>,
    _worker: Worker,
    pub(crate) requests: Requests,
}

/// Install on the UI thread; keep the handle alive through the Slint event loop.
/// Desk supplies the accepted page. Scrolling updates that same request.
pub(crate) fn install(
    ui: &AppWindow,
    access: AccessRx,
) -> (watch::Sender<Option<Request>>, Handle) {
    clear(ui);
    let (art, requests) = watch::channel(None);
    let viewport = art.clone();
    let window = ui.as_weak();
    ui.on_artwork_viewport(move || {
        let Some(ui) = window.upgrade() else { return };
        viewport.send_if_modified(|request: &mut Option<Request>| {
            let Some(request) = request else { return false };
            let previous = request.clone();
            if !request.set_viewport(&ui) {
                return false;
            }
            if previous.filtered.is_some() || request.filtered.is_some() {
                retain_covers(&ui, Some(&previous), Some(request));
            }
            true
        });
    });
    let lifetime = Arc::new(());
    let publisher = Publisher {
        ui: ui.as_weak(),
        lifetime: Arc::downgrade(&lifetime),
        access: access.clone(),
        requests: requests.clone(),
        pending: Arc::default(),
    };
    let reader = requests.clone();
    let window = ui.as_weak();
    let worker = Worker::start("desktop-catalog-artwork", move || async move {
        tokio::join!(
            playlist::run(window, access.clone(), reader.clone()),
            run(access, reader, |update| publisher.post(update), fetch),
        );
    });
    (
        art,
        Handle {
            _lifetime: lifetime,
            _worker: worker,
            requests,
        },
    )
}

fn clear(ui: &AppWindow) {
    ui.set_page_artwork(Image::default());
    ui.set_browse_artwork(ModelRc::default());
}

// The viewport can move before its worker frame arrives. Match by the
// displayed offset and typed media ID, never by title or list position.
pub(crate) fn retain_covers(ui: &AppWindow, before: Option<&Request>, after: Option<&Request>) {
    let Some((before, after)) = before
        .zip(after)
        .filter(|(a, b)| a.epoch == b.epoch && a.route == b.route)
    else {
        clear(ui);
        return;
    };
    let displayed = ui.get_browse_artwork();
    let ranked = ui.get_artwork_ranked();
    let offset = ui.get_artwork_offset() as usize;
    if let Some(model) = displayed.as_any().downcast_ref::<VecModel<Image>>() {
        remap_covers(model, offset, ranked, before, after);
    }
}

// Both arrival orders matter: selecting an already painted recording, and a
// thumbnail arriving after the player has selected that recording. This is a
// UI-thread copy of a shared image, not a second disk read or network demand.
pub(crate) fn preview_current(ui: &AppWindow, access: &AccessRx, requests: &Requests) {
    if !ui.get_signed_in()
        || !crate::presentation::live_details(ui)
        || ui.get_saved_playback()
        || ui.get_cover_art().size().width != 0
        || ui.get_now_track_id().is_empty()
    {
        return;
    }
    let Some(account) = Account::current(access).filter(|a| !a.offline) else {
        return;
    };
    let Some(request) = requests
        .borrow()
        .clone()
        .filter(|r| r.epoch == account.epoch)
    else {
        return;
    };
    if let Some(cover) = visible_track(
        &request,
        &ui.get_browse_artwork(),
        ui.get_artwork_offset() as usize,
        ui.get_artwork_ranked(),
        ui.get_now_track_id().as_str(),
    ) && account.matches(access)
        && request.current(requests)
    {
        ui.set_cover_art(cover);
    }
}

fn visible_track(
    request: &Request,
    images: &impl Model<Data = Image>,
    offset: usize,
    ranked: bool,
    track: &str,
) -> Option<Image> {
    let wanted = Key::new(CatalogKind::Track, track)?;
    (0..images.row_count()).find_map(|i| {
        let image = images.row_data(i)?;
        (image.size().width > 0
            && request.display_key(ranked, offset + i).as_ref() == Some(&wanted))
        .then_some(image)
    })
}

fn remap_covers(
    model: &VecModel<Image>,
    offset: usize,
    ranked: bool,
    before: &Request,
    after: &Request,
) {
    let known: HashMap<_, _> = (0..model.row_count())
        .filter_map(|i| {
            let image = model.row_data(i)?;
            (image.size().width > 0).then_some((before.display_key(ranked, offset + i)?, image))
        })
        .collect();
    let rows = (0..model.row_count())
        .map(|i| {
            after
                .display_key(ranked, offset + i)
                .and_then(|key| known.get(&key).cloned())
                .unwrap_or_default()
        })
        .collect();
    update_covers(model, rows);
}

/// Use two word initials, or the first two letters of a single handle.
pub(crate) fn monogram(name: &str) -> String {
    let mut words = name
        .split_whitespace()
        .map(|word| word.chars().filter(|c| c.is_alphanumeric()))
        .filter_map(|mut chars| Some((chars.next()?, chars.next())));
    let Some((first, second)) = words.next() else {
        return String::new();
    };
    [Some(first), words.next().map(|(c, _)| c).or(second)]
        .into_iter()
        .flatten()
        .filter_map(|c| c.to_uppercase().next())
        .collect()
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Key(CatalogKind, String);

impl Key {
    fn for_route(route: &Route) -> Option<Self> {
        match route {
            Route::Album(id) => Self::new(CatalogKind::Album, id),
            Route::Artist(id) => Self::new(CatalogKind::Artist, id),
            _ => None,
        }
    }

    fn for_row(row: &Row) -> Option<Self> {
        match &row.key {
            RowKey::Album(id) => Self::new(CatalogKind::Album, id),
            RowKey::Artist(id) => Self::new(CatalogKind::Artist, id),
            RowKey::Track(id) => Self::new(CatalogKind::Track, id),
            // The row key identifies a playback occurrence, not its recording.
            // Unavailable history entries have no recording ID.
            RowKey::HistoryEvent(_)
            | RowKey::ManualEntry { .. }
            | RowKey::DerivedOccurrence { .. }
                if crate::api::catalog::segment_id(&row.id) =>
            {
                Self::new(CatalogKind::Track, &row.id)
            }
            _ => None,
        }
    }

    fn new(kind: CatalogKind, id: &str) -> Option<Self> {
        // The transport validates and encodes this segment. Do not normalize IDs here.
        (!id.is_empty()).then(|| Self(kind, id.to_owned()))
    }
}

struct Targets {
    hero: Option<Key>,
    rows: Vec<Option<Key>>,
}

impl Targets {
    fn new(request: &Request) -> Self {
        let available = match &request.filtered {
            Some(indices) => indices.len(),
            None => request
                .rows(request.show_ranked)
                .len()
                .saturating_sub(request.window.start),
        };
        Self {
            hero: Key::for_route(&request.route).or_else(|| {
                let pin = request.page.saved_pin.as_ref()?;
                Key::for_route(&pin.route())
            }),
            rows: request
                .window
                .clone()
                .take(available)
                .map(|display| request.display_key(request.show_ranked, display))
                .collect(),
        }
    }

    fn keys(&self) -> Vec<Key> {
        let mut unique = Vec::with_capacity(1 + self.rows.len());
        for key in self.hero.iter().chain(self.rows.iter().flatten()) {
            if !unique.contains(key) {
                unique.push(key.clone());
            }
        }
        unique
    }

    fn place(&self, frame: &mut Frame, key: &Key, cover: Pixels) {
        if self.hero.as_ref() == Some(key) {
            frame.hero = Some(cover.clone());
        }
        for (slot, target) in frame.rows.iter_mut().zip(&self.rows) {
            if target.as_ref() == Some(key) {
                *slot = Some(cover.clone());
            }
        }
    }
}

// Share immutable pixel buffers across the cache, mail slot and UI without
// copying them each time a different row finishes loading. Only the UI makes Images.
type Pixels = SharedPixelBuffer<Rgba8Pixel>;

#[derive(Clone)]
enum Cached {
    Cover(Pixels),
    Missing,
}

impl Cached {
    fn bytes(&self) -> usize {
        match self {
            Self::Cover(pixels) => pixels.as_bytes().len(),
            Self::Missing => 0,
        }
    }

    fn ttl(&self) -> Duration {
        match self {
            Self::Cover(_) => COVER_TTL,
            Self::Missing => MISSING_TTL,
        }
    }
}

#[derive(Clone)]
struct Entry {
    key: Key,
    value: Cached,
    expires: Instant,
}

#[derive(Default)]
struct Cache {
    owner: Option<Account>,
    // A tall viewport can exceed the LRU. Keep just the displayed buffers
    // pinned across overlapping windows, with their original expiry.
    visible: Vec<Entry>,
    lru: VecDeque<Entry>,
    bytes: usize,
}

impl Cache {
    fn scope(&mut self, account: Option<&Account>) -> bool {
        let changed = !self
            .owner
            .as_ref()
            .zip(account)
            .is_some_and(|(a, b)| a.same(b));
        if changed {
            *self = Self::default();
        }
        self.owner = account.cloned();
        changed
    }

    fn invalidate_download(
        &mut self,
        albums: &mut source::Albums,
        requested: &[Key],
        event: offline::DownloadChange,
    ) -> bool {
        let Some(account) = &self.owner else {
            return false;
        };
        if offline::download_scope(&account.api, &account.session)
            .ok()
            .as_ref()
            != Some(&event.scope)
        {
            return false;
        }
        let previous = albums.changed(&event);
        let affected = |key: &Key| match key.0 {
            CatalogKind::Artist => false,
            CatalogKind::Track => key.1 == event.track,
            CatalogKind::Album => key.1 == event.album || previous.as_ref() == Some(&key.1),
        };
        self.lru.retain(|entry| !affected(&entry.key));
        self.bytes = self.lru.iter().map(|e| e.value.bytes()).sum();
        self.visible.retain(|entry| !affected(&entry.key));
        // A failed HTTP read or local miss has no cache entry to evict.
        requested.iter().any(affected)
    }

    fn begin_frame(&mut self, keys: &[Key], now: Instant) {
        self.visible
            .retain(|entry| now < entry.expires && keys.contains(&entry.key));
    }

    fn for_frame(&mut self, key: &Key, now: Instant) -> Option<Cached> {
        if let Some(entry) = self.visible.iter().find(|entry| &entry.key == key) {
            return Some(entry.value.clone());
        }
        let entry = self.get(key, now)?;
        self.visible.push(entry.clone());
        Some(entry.value)
    }

    fn get(&mut self, key: &Key, now: Instant) -> Option<Entry> {
        let position = self.lru.iter().position(|entry| &entry.key == key)?;
        let entry = self.lru.remove(position)?;
        if now >= entry.expires {
            self.bytes -= entry.value.bytes();
            return None;
        }
        self.lru.push_front(entry.clone());
        Some(entry)
    }

    fn insert(&mut self, key: Key, value: Cached, now: Instant) -> Entry {
        if let Some(position) = self.lru.iter().position(|entry| entry.key == key)
            && let Some(entry) = self.lru.remove(position)
        {
            self.bytes -= entry.value.bytes();
        }
        self.bytes += value.bytes();
        let entry = Entry {
            key,
            expires: now + value.ttl(),
            value,
        };
        self.lru.push_front(entry.clone());
        while self.bytes > CACHE_BYTES || self.lru.len() > CACHE_ENTRIES {
            let entry = self.lru.pop_back().expect("cache bounds track its entries");
            self.bytes -= entry.value.bytes();
        }
        entry
    }
}

async fn fetch(account: &Account, key: Key, albums: &source::Albums) -> Option<Cached> {
    // Only definitive remote misses are negative cache entries. A miss while
    // offline must remain eligible for a real fetch on reconnect.
    source::resolve(account, key, Some(albums), thumbnail)
        .await
        .ok()
        .map(|cover| cover.map_or(Cached::Missing, Cached::Cover))
}

fn thumbnail(art: media::Artwork) -> Pixels {
    resize(art, THUMBNAIL)
}

fn resize(art: media::Artwork, side: u32) -> Pixels {
    let image =
        RgbaImage::from_raw(art.width, art.height, art.rgba).expect("decoded RGBA dimensions");
    let thumb = if art.width > side || art.height > side {
        DynamicImage::ImageRgba8(image)
            .thumbnail(side, side)
            .into_rgba8()
    } else {
        image
    };
    Pixels::clone_from_slice(thumb.as_raw(), thumb.width(), thumb.height())
}

#[derive(Clone, Default)]
struct Frame {
    hero: Option<Pixels>,
    rows: Vec<Option<Pixels>>,
}

struct Delivery {
    account: Account,
    request: Request,
    frame: Frame,
}

impl Delivery {
    fn current(&self, access: &AccessRx, requests: &Requests) -> bool {
        self.account.matches(access) && self.request.current(requests)
    }
}

// An invalidation has no frame. `None` for the outer Option is an empty mailbox.
enum Update {
    Show(Delivery),
    Invalidate,
}

struct Publisher {
    ui: slint::Weak<AppWindow>,
    lifetime: Weak<()>,
    access: AccessRx,
    requests: Requests,
    pending: Arc<Mutex<Option<Update>>>,
}

// A frame usually adds one decoded cover. Slint compares images backed by
// shared pixel buffers by identity, so unchanged rows need no notification.
fn update_covers(model: &VecModel<Image>, rows: Vec<Image>) {
    for (index, image) in rows.into_iter().enumerate() {
        // Slint 1.18 reports two empty Images as unequal.
        if model
            .row_data(index)
            .is_some_and(|old| old != image && (old.size().width != 0 || image.size().width != 0))
        {
            model.set_row_data(index, image);
        }
    }
}

impl Publisher {
    fn post(&self, update: Update) {
        // Latest frame wins, with at most one queued Slint callback. A stalled
        // event loop cannot accumulate an unbounded queue of old cover pixels.
        if self.pending.lock().unwrap().replace(update).is_some() {
            return;
        }
        let (ui, lifetime) = (self.ui.clone(), self.lifetime.clone());
        let (access, requests) = (self.access.clone(), self.requests.clone());
        let pending = self.pending.clone();
        if slint::invoke_from_event_loop(move || {
            let update = pending.lock().unwrap().take();
            if lifetime.upgrade().is_none() {
                return;
            }
            let Some(ui) = ui.upgrade() else { return };
            match update {
                Some(Update::Show(delivery))
                    if ui.get_signed_in() && delivery.current(&access, &requests) =>
                {
                    let image = |cover: Option<Pixels>| {
                        cover.map_or_else(Image::default, Image::from_rgba8)
                    };
                    let hero = image(delivery.frame.hero.clone());
                    let rows = delivery
                        .frame
                        .rows
                        .iter()
                        .cloned()
                        .map(image)
                        .collect::<Vec<_>>();
                    // Recheck after materializing UI buffers, just before publishing.
                    if delivery.current(&access, &requests) {
                        let offset = delivery.request.window.start as i32;
                        let ranked = delivery.request.show_ranked;
                        ui.set_page_artwork(hero);
                        let shown = ui.get_browse_artwork();
                        if ui.get_artwork_offset() == offset
                            && ui.get_artwork_ranked() == ranked
                            && shown.row_count() == rows.len()
                            && let Some(model) = shown.as_any().downcast_ref::<VecModel<Image>>()
                        {
                            update_covers(model, rows);
                        } else {
                            ui.set_artwork_offset(offset);
                            ui.set_artwork_ranked(ranked);
                            ui.set_browse_artwork(ModelRc::new(VecModel::from(rows)));
                        }
                        preview_current(&ui, &access, &requests);
                    }
                }
                Some(Update::Invalidate) if !ui.get_signed_in() || !active(&access, &requests) => {
                    clear(&ui)
                }
                _ => {}
            }
        })
        .is_err()
        {
            self.pending.lock().unwrap().take();
        }
    }
}

fn active(access: &AccessRx, requests: &Requests) -> bool {
    access.has_changed().is_ok()
        && requests.has_changed().is_ok()
        && Account::current(access)
            .zip(requests.borrow().as_ref().map(|request| request.epoch))
            .is_some_and(|(account, epoch)| account.epoch == epoch)
}

async fn changed(
    access: &mut AccessRx,
    requests: &mut Requests,
    account: Option<&Account>,
) -> bool {
    tokio::select! {
        biased;
        open = scope_changed(access, account) => open,
        update = requests.changed() => update.is_ok(),
    }
}

async fn run(
    mut access: AccessRx,
    mut requests: Requests,
    emit: impl Fn(Update),
    fetch: impl AsyncFn(&Account, Key, &source::Albums) -> Option<Cached>,
) {
    let mut cache = Cache::default();
    let mut albums = source::Albums::default();
    let mut downloads = offline::download_changes();
    'pages: loop {
        if access.has_changed().is_err() || requests.has_changed().is_err() {
            break;
        }
        let account = Account::current(&access);
        let request = requests.borrow_and_update().clone();
        if cache.scope(account.as_ref()) {
            albums = source::Albums::default();
        }
        let mut requested = Vec::new();
        if let Some((account, request)) = account
            .as_ref()
            .zip(request)
            .filter(|(account, request)| account.epoch == request.epoch)
        {
            let targets = Targets::new(&request);
            let mut frame = Frame {
                rows: vec![None; targets.rows.len()],
                ..Frame::default()
            };
            let mut missing = Vec::new();
            requested = targets.keys();
            let now = Instant::now();
            cache.begin_frame(&requested, now);
            for key in &requested {
                match cache.for_frame(key, now) {
                    Some(Cached::Cover(pixels)) => targets.place(&mut frame, key, pixels),
                    Some(Cached::Missing) => (),
                    None => missing.push(key.clone()),
                }
            }
            let show = |frame: &Frame| {
                emit(Update::Show(Delivery {
                    account: account.clone(),
                    request: request.clone(),
                    frame: frame.clone(),
                }))
            };
            show(&frame);
            if !missing.is_empty() {
                let fetch = &fetch;
                let albums = &albums;
                let mut results = stream::iter(missing.into_iter().map(|key| async move {
                    let value = fetch(account, key.clone(), albums).await;
                    (key, value)
                }))
                .buffer_unordered(MAX_IN_FLIGHT);
                loop {
                    let result = tokio::select! {
                        biased;
                        open = changed(&mut access, &mut requests, Some(account)) => {
                            if !open { break 'pages; }
                            continue 'pages;
                        }
                        result = results.next() => result,
                    };
                    let Some((key, value)) = result else { break };
                    if !account.matches(&access) || !request.current(&requests) {
                        continue 'pages;
                    }
                    if let Some(value) = value {
                        let entry = cache.insert(key.clone(), value.clone(), Instant::now());
                        cache.visible.push(entry);
                        if let Cached::Cover(pixels) = value {
                            targets.place(&mut frame, &key, pixels);
                            show(&frame);
                        }
                    }
                }
            }
        } else {
            cache.visible.clear();
            emit(Update::Invalidate);
        }
        // A local publication may supply a cover for a previous HTTP miss.
        // Refresh only affected slots and never cancel unrelated transfers.
        loop {
            tokio::select! {
                biased;
                open = changed(&mut access, &mut requests, account.as_ref()) => {
                    if !open { break 'pages; }
                    break;
                }
                event = downloads.recv() => match event {
                    Ok(event) => if cache.invalidate_download(&mut albums, &requested, event) { break; },
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        cache = Cache::default();
                        albums = source::Albums::default();
                        downloads = offline::download_changes();
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break 'pages,
                }
            }
        }
    }
    emit(Update::Invalidate);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Api, Origin};
    use image::{ImageBuffer, ImageFormat, Rgb};
    use std::io::Cursor;
    use tokio::sync::mpsc;

    fn request(epoch: u64, generation: u64, route: Route, rows: Vec<Row>) -> Request {
        Request {
            epoch,
            generation,
            route,
            window: 0..WINDOW,
            filtered: None,
            ranked: None,
            show_ranked: false,
            page: Arc::new(Page {
                rows,
                ..Page::default()
            }),
        }
    }

    fn access(epoch: u64) -> Access {
        let api = Arc::new(Api::new(Origin::parse("https://artwork.invalid").unwrap()).unwrap());
        Access {
            epoch,
            session: api.test_session(),
            api,
            offline: false,
            personal: Default::default(),
        }
    }

    #[test]
    fn refresh_remaps_visible_covers_by_kind_and_id_before_the_worker_replies() {
        let track = |id: &str| Row {
            key: RowKey::Track(id.into()),
            ..Row::default()
        };
        let first = Image::from_rgba8(Pixels::new(1, 1));
        let second = Image::from_rgba8(Pixels::new(2, 2));
        let model = VecModel::from(vec![first.clone(), second.clone(), Image::default()]);
        let route = Route::Search("tracks".into());
        let old = request(
            1,
            1,
            route.clone(),
            vec![track("offscreen"), track("a"), track("b"), track("c")],
        );
        let album = Row {
            key: RowKey::Album("a".into()),
            ..Row::default()
        };
        let new = request(
            1,
            2,
            route,
            vec![track("other"), track("b"), album, track("a")],
        );
        remap_covers(&model, 1, false, &old, &new);
        assert_eq!(model.row_data(0), Some(second));
        assert_eq!(model.row_data(1).unwrap().size().width, 0);
        assert_eq!(model.row_data(2), Some(first));
    }

    #[test]
    fn sparse_playlist_targets_only_the_display_window_and_uses_recording_ids() {
        let mut rows: Vec<_> = (0..160)
            .map(|i| Row {
                id: format!("track-{i}"),
                key: RowKey::ManualEntry {
                    playlist_id: "p".into(),
                    entry_id: format!("entry-{i}"),
                },
                ..Row::default()
            })
            .collect();
        rows[150].id = "track-3".into();
        rows[150].key = RowKey::DerivedOccurrence {
            playlist_id: "p".into(),
            occurrence_id: "other".into(),
        };
        let mut view = request(1, 1, Route::Playlist("p".into()), rows);
        let matches = VecModel::from(vec![0, 3, -1, 80, 150, 159]);
        view.window = 1..5;
        view.filtered = Some(filtered_window(&matches, &view.window));
        let targets = Targets::new(&view);
        let first = Key(CatalogKind::Track, "track-3".into());
        let second = Key(CatalogKind::Track, "track-80".into());
        assert_eq!(targets.keys(), [first.clone(), second.clone()]);
        assert_eq!(
            targets.rows,
            [Some(first.clone()), None, Some(second), Some(first)]
        );
        view.window = 6..10;
        view.filtered = Some(filtered_window(&matches, &view.window));
        assert!(Targets::new(&view).rows.is_empty());
    }

    #[test]
    fn changing_matches_in_place_remaps_known_covers_and_rejects_old_frames() {
        let rows = (0..10)
            .map(|i| Row {
                key: RowKey::Track(i.to_string()),
                ..Row::default()
            })
            .collect();
        let mut old = request(1, 1, Route::SavedCollection("p".into()), rows);
        old.window = 2..4;
        old.filtered = Some(vec![5, 7]);
        let mut new = old.clone();
        new.filtered = Some(vec![7, 9]);
        let (_tx, requests) = watch::channel(Some(new.clone()));
        assert!(!old.current(&requests));
        let shared = Image::from_rgba8(Pixels::new(2, 2));
        let model = VecModel::from(vec![Image::from_rgba8(Pixels::new(1, 1)), shared.clone()]);
        remap_covers(&model, 2, false, &old, &new);
        assert_eq!(model.row_data(0), Some(shared));
        assert_eq!(model.row_data(1).unwrap().size().width, 0);
    }

    #[test]
    fn player_preview_uses_only_visible_recordings_in_display_order() {
        let rows = [
            RowKey::Track("other".into()),
            RowKey::Artist("current".into()),
            RowKey::Album("current".into()),
            RowKey::Track("current".into()),
        ]
        .into_iter()
        .map(|key| Row {
            key,
            ..Row::default()
        })
        .collect();
        let mut page = request(1, 1, Route::Playlist("p".into()), rows);
        page.window = 1146..1151;
        page.filtered = Some(vec![2, 1, 3, 0, 3]);
        let image = Image::from_rgba8(Pixels::new(1, 1));
        let art = VecModel::from(vec![
            image.clone(),
            image.clone(),
            Image::default(),
            image,
            Image::default(),
        ]);
        let preview = |track| visible_track(&page, &art, 1146, false, track);
        assert!(preview("current").is_none());
        let loaded = Image::from_rgba8(Pixels::new(2, 2));
        art.set_row_data(4, loaded.clone());
        assert_eq!(preview("current"), Some(loaded));
        assert!(preview("missing").is_none());
        assert!(visible_track(&page, &art, 1146, true, "current").is_none());
    }

    #[test]
    fn scrolling_keeps_the_hero_and_overlapping_rows_even_when_the_lru_is_smaller() {
        let (_tx, rx) = watch::channel(Some(access(1)));
        let mut cache = Cache::default();
        cache.scope(Account::current(&rx).as_ref());
        let now = Instant::now();
        let hero = Key(CatalogKind::Album, "hero".into());
        let mut keys = vec![hero.clone()];
        keys.extend((0..28).map(|id| Key(CatalogKind::Track, id.to_string())));
        cache.begin_frame(&keys, now);
        for key in &keys {
            let entry = cache.insert(
                key.clone(),
                Cached::Cover(Pixels::new(THUMBNAIL, THUMBNAIL)),
                now,
            );
            cache.visible.push(entry);
        }
        assert!(cache.get(&hero, now).is_none());
        keys.drain(1..9);
        cache.begin_frame(&keys, now);
        assert_eq!(cache.visible.len(), keys.len());
        for key in &keys {
            assert!(matches!(cache.for_frame(key, now), Some(Cached::Cover(_))));
        }
        cache.begin_frame(&keys, now + COVER_TTL);
        assert!(cache.for_frame(&hero, now + COVER_TTL).is_none());
        assert!(cache.visible.is_empty());
        let entry = cache.insert(hero.clone(), Cached::Cover(Pixels::new(1, 1)), now);
        cache.visible.push(entry);
        cache.scope(None);
        assert!(cache.for_frame(&hero, now).is_none());
    }

    #[test]
    fn progressive_covers_replace_only_the_changed_slots_and_clear_misses() {
        let first = Image::from_rgba8(Pixels::new(2, 2));
        let second = Image::from_rgba8(Pixels::new(2, 2));
        let model = VecModel::from(vec![first.clone(), Image::default(), second.clone()]);
        update_covers(
            &model,
            vec![first.clone(), second.clone(), Image::default()],
        );
        assert_eq!(model.row_data(0), Some(first));
        assert_eq!(model.row_data(1), Some(second));
        assert_eq!(model.row_data(2).unwrap().size().width, 0);
    }

    #[test]
    fn plans_typed_targets_within_the_requested_viewport() {
        let mut rows = vec![
            Row {
                key: RowKey::Album("shared".into()),
                ..Row::default()
            },
            Row {
                key: RowKey::Artist("shared".into()),
                ..Row::default()
            },
            Row {
                id: "track%2Fid".into(),
                key: RowKey::HistoryEvent("event".into()),
                ..Row::default()
            },
            Row {
                kind: "track".into(),
                title: "Not an ID".into(),
                key: RowKey::HistoryEvent("metadata-missing".into()),
                ..Row::default()
            },
        ];
        rows.resize(WINDOW, Row::default());
        rows.push(Row {
            key: RowKey::Track("offscreen".into()),
            ..Row::default()
        });
        let mut view = request(1, 1, Route::Album("shared".into()), rows);
        view.window = WINDOW..WINDOW + 1;
        assert_eq!(
            Targets::new(&view).rows,
            vec![Some(Key(CatalogKind::Track, "offscreen".into()))]
        );
        view.window = 0..WINDOW;
        let targets = Targets::new(&view);
        assert_eq!(targets.rows.len(), WINDOW);
        let [album, artist, track] = targets.keys().try_into().unwrap();
        assert_eq!(album, Key(CatalogKind::Album, "shared".into()));
        assert_eq!(artist, Key(CatalogKind::Artist, "shared".into()));
        assert_eq!(track, Key(CatalogKind::Track, "track%2Fid".into()));
        assert!(targets.rows[3..].iter().all(Option::is_none));
        let mut frame = Frame {
            rows: vec![None; WINDOW],
            ..Frame::default()
        };
        targets.place(&mut frame, &album, Pixels::new(1, 1));
        assert!(frame.hero.is_some() && frame.rows[0].is_some());
        assert!(frame.rows[1..].iter().all(Option::is_none));
        assert!(Key::for_route(&Route::Playlist("shared".into())).is_none());
    }

    #[test]
    fn both_cache_limits_ttl_and_authenticated_owner_are_enforced() {
        let (tx, rx) = watch::channel(Some(access(1)));
        let account = Account::current(&rx).unwrap();
        let mut cache = Cache::default();
        cache.scope(Some(&account));
        let key = |id: usize| Key(CatalogKind::Album, id.to_string());
        let now = Instant::now();
        for id in 0..=CACHE_ENTRIES {
            cache.insert(key(id), Cached::Missing, now);
        }
        assert_eq!(cache.lru.len(), CACHE_ENTRIES);
        assert!(cache.get(&key(0), now).is_none());
        assert!(matches!(
            cache.get(&key(1), now).map(|entry| entry.value),
            Some(Cached::Missing)
        ));
        assert!(cache.get(&key(1), now + MISSING_TTL).is_none());
        let cover = Pixels::new(THUMBNAIL, THUMBNAIL);
        let cover_capacity = CACHE_BYTES / cover.as_bytes().len();
        for id in 0..=cover_capacity {
            cache.insert(key(id), Cached::Cover(cover.clone()), now);
        }
        assert_eq!(cache.bytes, CACHE_BYTES);
        assert!(cache.get(&key(0), now).is_none());
        assert!(matches!(
            cache
                .get(&key(cover_capacity), now)
                .map(|entry| entry.value),
            Some(Cached::Cover(_))
        ));
        assert!(cache.get(&key(cover_capacity), now + COVER_TTL).is_none());

        // Offline keeps the authenticated cache, but originates no network fetches.
        tx.send_modify(|a| a.as_mut().unwrap().offline = true);
        cache.scope(Account::current(&rx).as_ref());
        assert!(cache.get(&key(1), now).is_some());
        // Even if the epoch were accidentally reused, another API instance clears it.
        tx.send_replace(Some(access(1)));
        cache.scope(Account::current(&rx).as_ref());
        assert_eq!((cache.lru.len(), cache.bytes), (0, 0));
        cache.insert(key(1), Cached::Missing, now);
        tx.send_replace(None);
        cache.scope(Account::current(&rx).as_ref());
        assert!(cache.get(&key(1), now).is_none());
    }

    #[test]
    fn downloads_refresh_only_the_matching_account_recording_and_album() {
        let (_tx, rx) = watch::channel(Some(access(1)));
        let account = Account::current(&rx).unwrap();
        let mut albums = source::Albums::default();
        let mut cache = Cache::default();
        cache.scope(Some(&account));
        let change = offline::DownloadChange {
            scope: offline::download_scope(&account.api, &account.session).unwrap(),
            track: "same".into(),
            album: "same".into(),
        };
        let now = Instant::now();
        let keys = [CatalogKind::Artist, CatalogKind::Track, CatalogKind::Album]
            .map(|kind| Key(kind, "same".into()));
        for key in &keys {
            let entry = cache.insert(key.clone(), Cached::Cover(Pixels::new(1, 1)), now);
            cache.visible.push(entry);
        }
        let foreign = offline::DownloadChange {
            scope: "other".into(),
            ..change.clone()
        };
        assert!(!cache.invalidate_download(&mut albums, &keys, foreign));
        assert_eq!(cache.bytes, 12);
        assert!(cache.invalidate_download(&mut albums, &keys, change.clone()));
        assert_eq!(cache.bytes, 4);
        assert_eq!(cache.visible.len(), 1);
        assert_eq!(cache.visible[0].key, keys[0]);
        assert!(!cache.invalidate_download(&mut albums, &keys[..1], change.clone()));
        assert!(cache.invalidate_download(&mut albums, &keys[1..], change));
    }

    #[test]
    fn decoder_validates_format_and_limits_and_bounds_cached_pixels() {
        fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
            let mut data = Cursor::new(Vec::new());
            ImageBuffer::from_pixel(width, height, Rgb([52u8, 62, 72]))
                .write_to(&mut data, format)
                .unwrap();
            data.into_inner()
        }
        let decode_artwork =
            |mime: &str, body: &[u8]| media::decode_artwork(mime, body).ok().map(thumbnail);
        let png = encoded(512, 256, ImageFormat::Png);
        let pixels = decode_artwork("image/png", &png).unwrap();
        assert_eq!((pixels.width(), pixels.height()), (256, 128));
        assert_eq!(&pixels.as_bytes()[..4], &[52, 62, 72, 255]);
        assert!(decode_artwork("image/jpeg", &png).is_none());
        assert!(decode_artwork("image/svg+xml", &png).is_none());
        assert!(decode_artwork("image/png", &png[..24]).is_none());
        assert!(decode_artwork("image/png", &vec![0; MAX_BODY + 1]).is_none());
        let wide = encoded(4097, 1, ImageFormat::Png);
        assert!(decode_artwork("image/png", &wide).is_none());
        let jpeg = encoded(2, 1, ImageFormat::Jpeg);
        let pixels = decode_artwork("image/jpeg", &jpeg).unwrap();
        assert_eq!((pixels.width(), pixels.height()), (2, 1));
    }

    #[test]
    fn monograms_are_display_only_and_preserve_unicode_initials() {
        assert_eq!(monogram("  ‘Massive Attack’  "), "MA");
        assert_eq!(monogram("élan 東京"), "É東");
        assert_eq!(monogram("lsm"), "LS");
        assert_eq!(monogram("  é  "), "É");
        assert_eq!(monogram(""), "");
        assert_eq!(monogram("♫ …"), "");
    }

    #[tokio::test]
    async fn a_missing_hero_is_not_fetched_again_when_it_becomes_a_browse_row() {
        let (_access, access_rx) = watch::channel(Some(access(1)));
        let (tx, rx) = watch::channel(Some(request(1, 1, Route::Album("absent".into()), vec![])));
        let (fetched, mut calls) = mpsc::unbounded_channel();
        let (published, mut updates) = mpsc::unbounded_channel();
        let drive = run(
            access_rx,
            rx,
            |update| {
                let _ = published.send(update);
            },
            async |_, Key(_, id), _| {
                let missing = id == "absent";
                fetched.send(id).unwrap();
                Some(if missing {
                    Cached::Missing
                } else {
                    Cached::Cover(Pixels::new(1, 1))
                })
            },
        );
        let exercise = async {
            assert_eq!(calls.recv().await.as_deref(), Some("absent"));
            tx.send_replace(Some(request(
                1,
                2,
                Route::Search("album".into()),
                vec![
                    Row {
                        key: RowKey::Album("absent".into()),
                        ..Row::default()
                    },
                    Row {
                        key: RowKey::Album("present".into()),
                        ..Row::default()
                    },
                ],
            )));
            assert_eq!(calls.recv().await.as_deref(), Some("present"));
            loop {
                if let Some(Update::Show(delivery)) = updates.recv().await
                    && delivery.request.generation == 2
                    && delivery.frame.rows[1].is_some()
                {
                    assert!(delivery.frame.rows[0].is_none());
                    break;
                }
            }
            assert!(calls.try_recv().is_err());
            drop(tx);
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(drive, exercise);
        })
        .await
        .expect("artwork worker did not settle the page");
    }

    #[derive(Debug, PartialEq, Eq)]
    enum FetchEvent {
        Start(String),
        Cancel(String),
    }

    struct CancelProbe(mpsc::UnboundedSender<FetchEvent>, String);
    impl Drop for CancelProbe {
        fn drop(&mut self) {
            self.0.send(FetchEvent::Cancel(self.1.clone())).unwrap();
        }
    }

    #[tokio::test]
    async fn changes_cancel_inflight_work_and_the_session_flag_blocks_offline_fetches() {
        let a = access(1);
        let session = a.session.clone();
        let (access_tx, access_rx) = watch::channel(Some(a));
        let for_album = |epoch, generation, id: &str| {
            request(epoch, generation, Route::Album(id.into()), vec![])
        };
        let (tx, rx) = watch::channel(Some(for_album(1, 1, "stalled-old")));
        let (fetch_tx, mut fetch_rx) = mpsc::unbounded_channel();
        let (updates_tx, mut updates_rx) = mpsc::unbounded_channel();
        let drive = run(
            access_rx.clone(),
            rx.clone(),
            |update| {
                let _ = updates_tx.send(update);
            },
            async |account, Key(_, id), _| {
                if account.offline {
                    return None;
                }
                fetch_tx.send(FetchEvent::Start(id.clone())).unwrap();
                if id.starts_with("stalled") {
                    let _probe = CancelProbe(fetch_tx.clone(), id);
                    std::future::pending().await
                } else {
                    Some(Cached::Cover(Pixels::new(1, 1)))
                }
            },
        );
        let exercise = async {
            assert_eq!(
                fetch_rx.recv().await,
                Some(FetchEvent::Start("stalled-old".into()))
            );
            let Some(Update::Show(old)) = updates_rx.recv().await else {
                panic!("missing initial frame")
            };
            assert!(old.current(&access_rx, &rx));
            tx.send_replace(Some(for_album(1, 2, "stalled-current")));
            assert!(!old.current(&access_rx, &rx));
            assert_eq!(
                fetch_rx.recv().await,
                Some(FetchEvent::Cancel("stalled-old".into()))
            );
            assert_eq!(
                fetch_rx.recv().await,
                Some(FetchEvent::Start("stalled-current".into()))
            );
            let Some(Update::Show(online)) = updates_rx.recv().await else {
                panic!("missing online frame")
            };
            session.set_offline(true); // Desk's immediate fence, before Access updates.
            assert!(!online.current(&access_rx, &rx));
            assert_eq!(
                fetch_rx.recv().await,
                Some(FetchEvent::Cancel("stalled-current".into()))
            );
            tx.send_replace(Some(for_album(1, 3, "cover")));
            loop {
                if let Some(Update::Show(frame)) = updates_rx.recv().await
                    && frame.request.generation == 3
                {
                    assert!(frame.frame.hero.is_none());
                    break;
                }
            }
            assert!(fetch_rx.try_recv().is_err());
            session.set_offline(false);
            assert_eq!(
                fetch_rx.recv().await,
                Some(FetchEvent::Start("cover".into()))
            );
            let delivered = loop {
                if let Some(Update::Show(frame)) = updates_rx.recv().await
                    && frame.frame.hero.is_some()
                {
                    break frame;
                }
            };
            assert!(delivered.current(&access_rx, &rx));
            access_tx.send_replace(Some(access(2)));
            assert!(!delivered.current(&access_rx, &rx));
            tx.send_replace(Some(for_album(2, 4, "cover")));
            assert_eq!(
                fetch_rx.recv().await,
                Some(FetchEvent::Start("cover".into()))
            );
            drop(tx);
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(drive, exercise);
        })
        .await
        .expect("artwork worker did not honor a fence");
    }
}
