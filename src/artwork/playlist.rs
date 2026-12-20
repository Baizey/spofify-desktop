//! Playlist art follows the account summary clock, not the current row model.
//! Keep a small thumbnail for each sidebar item (at most 100) and one banner.
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use slint::{ComponentHandle, Image, ModelRc, VecModel};
use tokio::sync::watch;

use super::{
    AccessRx, Account, Cached, Pixels, Requests, disk::PlaylistFile, scope_changed, source,
};
use crate::{
    AppWindow, PlaylistArt, PlaylistImage, api::library::ArtworkKind, media, offline, pages::Route,
};

const COVER_READS: usize = 2;
const SIDE: u32 = 128;
type Revisions = watch::Receiver<HashMap<String, u64>>;

#[derive(Clone)]
struct Scope {
    account: Account,
    access: AccessRx,
    epoch: Arc<AtomicU64>,
    revisions: Revisions,
}

impl Scope {
    fn new(account: &Account, access: &AccessRx) -> Option<Self> {
        // Engine::publish_access binds the personal cache before publishing
        // Access, including on cold local logins. A retired epoch has no fence.
        let personal = access.borrow().as_ref()?.personal.clone();
        Some(Self {
            account: account.clone(),
            access: access.clone(),
            epoch: personal.account_fence(account.epoch)?.0,
            revisions: personal.artwork(account.epoch)?,
        })
    }

    fn current(&self) -> bool {
        self.epoch.load(Ordering::SeqCst) == self.account.epoch
            && self.account.matches(&self.access)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Key {
    id: String,
    revision: u64,
    kind: ArtworkKind,
}

impl Key {
    fn current(&self, revisions: &Revisions) -> bool {
        revisions.has_changed().is_ok() && revisions.borrow().get(&self.id) == Some(&self.revision)
    }
}

fn decode(kind: ArtworkKind, body: &[u8]) -> Option<Cached> {
    if body.is_empty() {
        // Only a verified negative disk record or an HTTP 204 gets here.
        return Some(Cached::Missing);
    }
    let art = media::decode_playlist_artwork(kind, body).ok()?;
    Some(Cached::Cover(match kind {
        ArtworkKind::Cover => super::resize(art, SIDE),
        ArtworkKind::Banner => Pixels::clone_from_slice(&art.rgba, art.width, art.height),
    }))
}

async fn load(scope: &Scope, key: &Key) -> Option<Cached> {
    let account = &scope.account;
    let owner = offline::download_scope(&account.api, &account.session).ok()?;
    let file = PlaylistFile::new(&owner, &key.id, key.revision, key.kind);
    let reader = file.clone();
    let kind = key.kind;
    let local = source::blocking(move || decode(kind, &reader.read()?))
        .await
        .ok()?;
    if local.is_some() || account.offline || !scope.current() || !key.current(&scope.revisions) {
        return local;
    }
    let bytes = account
        .api
        .playlist_artwork(&account.session, &key.id, key.revision, kind)
        .await
        .ok()?
        .unwrap_or_default();
    let (scope, key) = (scope.clone(), key.clone());
    source::blocking(move || {
        let image = decode(kind, &bytes)?;
        file.write(&bytes, || scope.current() && key.current(&scope.revisions));
        Some(image)
    })
    .await
    .ok()?
}

fn active(request: &Option<super::Request>, epoch: u64) -> Option<&str> {
    let request = request.as_ref().filter(|r| r.epoch == epoch)?;
    match &request.route {
        Route::Playlist(id) => Some(id),
        Route::SavedCollection(_) => {
            let pin = request.page.saved_pin.as_ref()?;
            pin.kind.playlist().map(|_| pin.id.as_str())
        }
        _ => None,
    }
}

// Cancel obsolete keys individually: updating a banner must not restart any
// other playlist's HTTP read. Scrolling and track metadata are not demand.
async fn read(scope: &Scope, mut requests: Requests, key: Key) -> (Key, Option<Cached>) {
    let mut revisions = scope.revisions.clone();
    let result = tokio::select! {
        biased;
        _ = revisions.wait_for(|map| map.get(&key.id) != Some(&key.revision)) => None,
        _ = requests.wait_for(|r| active(r, scope.account.epoch) != Some(&key.id)), if key.kind == ArtworkKind::Banner => None,
        result = load(scope, &key) => result,
    };
    (key, result)
}

// Failed reads are not negative cache entries. Suppress further attempts for
// the current demand after the authenticated GET's bounded retry budget.
type Frame = HashMap<Key, Option<Cached>>;

async fn serve(scope: &Scope, mut requests: Requests, frame: &mut Frame, show: impl Fn(&Frame)) {
    let account = &scope.account;
    let mut revisions = scope.revisions.clone();
    let mut pending = HashSet::<Key>::new();
    let mut jobs = FuturesUnordered::new();
    let mut paint = true;
    loop {
        let banner = active(&requests.borrow_and_update(), account.epoch).map(str::to_owned);
        {
            let map = revisions.borrow_and_update();
            let before = frame.len();
            frame.retain(|key, _| {
                map.get(&key.id) == Some(&key.revision)
                    && (key.kind == ArtworkKind::Cover || Some(&key.id) == banner.as_ref())
            });
            paint |= frame.len() != before;
            let mut queue = |id: &str, revision, kind| {
                let key = Key {
                    id: id.into(),
                    revision,
                    kind,
                };
                if frame.contains_key(&key) || !pending.insert(key.clone()) {
                    return;
                }
                jobs.push(read(scope, requests.clone(), key));
            };
            if let Some(id) = &banner
                && let Some(&revision) = map.get(id)
            {
                queue(id, revision, ArtworkKind::Banner);
            }
            for (id, revision) in map.iter() {
                if jobs.len() >= COVER_READS + usize::from(banner.is_some()) {
                    break;
                }
                queue(id, *revision, ArtworkKind::Cover);
            }
        }
        if paint {
            show(frame);
            paint = false;
        }
        tokio::select! {
            biased;
            result = revisions.changed() => if result.is_err() { return; },
            result = requests.wait_for(|r| active(r, account.epoch) != banner.as_deref()) => if result.is_err() { return; },
            Some((key, result)) = jobs.next(), if !jobs.is_empty() => {
                pending.remove(&key);
                if key.current(&revisions) {
                    paint = matches!(result, Some(Cached::Cover(_)));
                    frame.insert(key, result);
                }
            }
        }
    }
}

impl Scope {
    fn images(&self, frame: Frame) -> ModelRc<PlaylistImage> {
        let mut images = HashMap::new();
        for (key, result) in frame {
            let Some(Cached::Cover(pixels)) = result else {
                continue;
            };
            if !key.current(&self.revisions) {
                continue;
            }
            let item = images
                .entry(key.id.clone())
                .or_insert_with(|| PlaylistImage {
                    id: key.id.into(),
                    ..Default::default()
                });
            let image = Image::from_rgba8(pixels);
            match key.kind {
                ArtworkKind::Cover => item.cover = image,
                ArtworkKind::Banner => item.banner = image,
            }
        }
        ModelRc::new(VecModel::from(images.into_values().collect::<Vec<_>>()))
    }
}

pub(super) async fn run(ui: slint::Weak<AppWindow>, mut access: AccessRx, requests: Requests) {
    let mut frame = Frame::new();
    let mut owner: Option<Account> = None;
    loop {
        let account = Account::current(&access);
        if !owner
            .as_ref()
            .zip(account.as_ref())
            .is_some_and(|(a, b)| a.same(b))
        {
            frame.clear();
            let _ = ui.upgrade_in_event_loop(|ui| {
                ui.global::<PlaylistArt>().set_images(Default::default())
            });
        }
        owner = account.clone();
        if let Some(scope) = account.as_ref().and_then(|a| Scope::new(a, &access)) {
            frame.retain(|_, result| result.is_some());
            // Only the latest complete frame needs a queued UI callback.
            let pending = Arc::new(Mutex::new(None));
            let show = |frame: &Frame| {
                if pending.lock().unwrap().replace(frame.clone()).is_some() {
                    return;
                }
                let (pending, scope) = (pending.clone(), scope.clone());
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    let frame = pending.lock().unwrap().take();
                    if let Some(frame) = frame
                        && ui.get_signed_in()
                        && scope.current()
                    {
                        let images = scope.images(frame);
                        if scope.current() {
                            ui.global::<PlaylistArt>().set_images(images);
                        }
                    }
                });
            };
            tokio::select! {
                biased;
                open = scope_changed(&mut access, Some(&scope.account)) => {
                    if !open { break; }
                    continue;
                }
                _ = serve(&scope, requests.clone(), &mut frame, show) => (),
            }
        }
        if access.changed().await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::tests::Wire, desk::Access};
    use ArtworkKind::*;
    use image::{ImageBuffer, ImageFormat, Rgb};
    use slint::Model;
    use std::io::Cursor;

    #[test]
    fn validates_each_variant_and_only_downsamples_sidebar_images() {
        let encode = |kind: ArtworkKind, format| {
            let (w, h) = kind.size();
            let mut out = Cursor::new(Vec::new());
            ImageBuffer::from_pixel(w, h, Rgb([42u8, 63, 74]))
                .write_to(&mut out, format)
                .unwrap();
            out.into_inner()
        };
        let cover = encode(Cover, ImageFormat::Png);
        assert!(decode(Banner, &cover).is_none());
        assert!(decode(Cover, &cover[..64]).is_none());
        assert!(decode(Cover, &encode(Cover, ImageFormat::Jpeg)).is_none());
        let Some(Cached::Cover(thumb)) = decode(Cover, &cover) else {
            panic!()
        };
        assert_eq!((thumb.width(), thumb.height()), (SIDE, SIDE));
        let Some(Cached::Cover(banner)) = decode(Banner, &encode(Banner, ImageFormat::Png)) else {
            panic!()
        };
        assert_eq!((banner.width(), banner.height()), Banner.size());
    }

    #[tokio::test]
    async fn offline_miss_epoch_and_revision_fences_never_publish_late_art() {
        let wire = Wire::new(vec![]);
        let api = Arc::new(wire.api());
        let access = Access {
            epoch: 1,
            session: api.test_session(),
            api,
            offline: true,
            personal: Default::default(),
        };
        let (tx, rx) = watch::channel(Some(access.clone()));
        let (art, revisions) = watch::channel(HashMap::from([("mix".into(), 1)]));
        let mut scope = Scope {
            account: Account::current(&rx).unwrap(),
            access: rx,
            epoch: Arc::new(AtomicU64::new(1)),
            revisions,
        };
        let key = |kind| Key {
            kind,
            id: "mix".into(),
            revision: 1,
        };
        assert!(load(&scope, &key(Cover)).await.is_none());
        tx.send_modify(|a| a.as_mut().unwrap().offline = false);
        scope.account = Account::current(&scope.access).unwrap();
        let frame: Frame = [Cover, Banner]
            .into_iter()
            .map(|kind| (key(kind), Some(Cached::Cover(Pixels::new(1, 1)))))
            .collect();
        assert_eq!(scope.images(frame.clone()).row_count(), 1);
        art.send_modify(|map| {
            map.insert("mix".into(), 2);
        });
        assert_eq!(scope.images(frame).row_count(), 0);
        assert!(load(&scope, &key(Banner)).await.is_none());
        scope.epoch.store(2, Ordering::SeqCst);
        assert!(!scope.current());
        let next = Key {
            revision: 2,
            ..key(Cover)
        };
        assert!(load(&scope, &next).await.is_none());
        assert_eq!(wire.request_count(), 0);
        tx.send_replace(Some(Access { epoch: 2, ..access }));
        assert!(!scope.current());
    }
}
