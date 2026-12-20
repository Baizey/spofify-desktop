//! Artwork lookup shared by the catalog and player. Only the HTTP fallback
//! populates the image cache. Bundled pictures remain tied to their audio file.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, LazyLock, Mutex, Weak},
};

use tokio::sync::{Mutex as AsyncMutex, OnceCell, Semaphore};

use super::{Account, CatalogKind, Key, disk};
use crate::{
    api::ApiError,
    media::{self, Artwork},
    offline::{self, DownloadChange, VerifiedDownloads},
};

const UNAVAILABLE: ApiError = ApiError {
    message: "Artwork is unavailable.",
    expired: false,
    status: 0,
};

// A canceled frame may still be decoding. Its permit stays with the blocking
// job, not the waiter. Never hold a decode permit across a network request.
static DECODES: Semaphore = Semaphore::const_new(2);

pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    let permit = DECODES.acquire().await.map_err(|_| UNAVAILABLE)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| UNAVAILABLE)
}

// A search result and the playback dock may request the same image on
// independent runtimes. The second reader should see the first publication.
type Gates = HashMap<(String, Key), Weak<AsyncMutex<()>>>;
fn gate(scope: &str, key: &Key) -> Arc<AsyncMutex<()>> {
    static GATES: LazyLock<Mutex<Gates>> = LazyLock::new(Default::default);
    let mut gates = GATES.lock().unwrap();
    gates.retain(|_, gate| gate.strong_count() > 0);
    let entry = gates.entry((scope.to_owned(), key.clone())).or_default();
    if let Some(gate) = entry.upgrade() {
        return gate;
    }
    let gate = Arc::new(AsyncMutex::new(()));
    *entry = Arc::downgrade(&gate);
    gate
}

// Build at most one header-only index per browsing account, and only on a
// cold album miss. A portrait never falls back to one of the artist's albums.
#[derive(Default)]
pub(super) struct Albums(OnceCell<Membership>);

#[derive(Default)]
struct Membership {
    albums: HashMap<String, BTreeSet<String>>,
    tracks: HashMap<String, String>,
}

impl Membership {
    fn set(&mut self, track: String, album: String) -> Option<String> {
        let old = self.tracks.remove(&track);
        if let Some(id) = &old
            && let Some(group) = self.albums.get_mut(id)
        {
            group.remove(&track);
            if group.is_empty() {
                self.albums.remove(id);
            }
        }
        if !album.is_empty() {
            self.tracks.insert(track.clone(), album.clone());
            self.albums.entry(album).or_default().insert(track);
        }
        old
    }
}

impl Albums {
    pub(super) fn changed(&mut self, change: &DownloadChange) -> Option<String> {
        self.0
            .get_mut()?
            .set(change.track.clone(), change.album.clone())
    }

    async fn candidates(&self, account: &Account, album: &str) -> Vec<String> {
        let entries = self
            .0
            .get_or_try_init(|| async {
                let records =
                    VerifiedDownloads::for_browsing(account.api.clone(), account.session.clone())?
                        .verified_records(None)
                        .await?;
                let mut index = Membership::default();
                for (id, record) in records {
                    index.set(id, record.item.album_id);
                }
                Ok::<_, offline::Error>(index)
            })
            .await;
        entries
            .ok()
            .and_then(|index| index.albums.get(album))
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    }
}

fn cached(scope: &str, key: &Key) -> Option<Artwork> {
    let (mime, bytes) = disk::read(scope, key)?;
    media::decode_artwork(&mime, &bytes).ok()
}

// The saved player already read the trailer of its *exact* verified decoder
// input. Don't reopen a replacement recording by ID or start a network read.
pub(crate) fn saved_fallback(account: &Account, id: &str) -> Option<Artwork> {
    let scope = offline::download_scope(&account.api, &account.session).ok()?;
    cached(&scope, &Key::new(CatalogKind::Track, id)?)
}

pub(crate) async fn player(account: &Account, id: &str) -> Result<Option<Artwork>, ApiError> {
    let key = Key::new(CatalogKind::Track, id).ok_or(UNAVAILABLE)?;
    resolve(account, key, None, std::convert::identity).await
}

pub(super) async fn resolve<T: Send + 'static>(
    account: &Account,
    key: Key,
    albums: Option<&Albums>,
    project: fn(Artwork) -> T,
) -> Result<Option<T>, ApiError> {
    let scope = offline::download_scope(&account.api, &account.session).map_err(|_| UNAVAILABLE)?;
    let guard = gate(&scope, &key).lock_owned().await;
    let local = {
        let (account, key, scope) = (account.clone(), key.clone(), scope.clone());
        blocking(move || {
            let bundled = match key.0 {
                CatalogKind::Track => {
                    offline::bundled_artwork(&account.api, &account.session, &key.1, None)
                }
                _ => None,
            };
            bundled.or_else(|| cached(&scope, &key)).map(project)
        })
        .await?
    };
    if local.is_some() {
        account.api.authenticated_account(&account.session)?;
        return Ok(local);
    }
    if key.0 == CatalogKind::Album
        && let Some(albums) = albums
    {
        // A release-specific cached image wins. Otherwise only use a member
        // whose current downloaded metadata still identifies this exact album.
        for track in albums.candidates(account, &key.1).await {
            let (api, session, album) =
                (account.api.clone(), account.session.clone(), key.1.clone());
            let cover = blocking(move || {
                offline::bundled_artwork(&api, &session, &track, Some(&album)).map(project)
            })
            .await?;
            if cover.is_some() {
                return Ok(cover);
            }
        }
    }
    if account.offline || account.session.is_offline() {
        // A local miss is not evidence that the remote cover is missing.
        return Err(UNAVAILABLE);
    }
    let network = account.session.network_changes();
    let Some((mime, body)) = account
        .api
        .catalog_artwork(&account.session, key.0, &key.1)
        .await?
    else {
        return Ok(None);
    };
    let (api, session) = (account.api.clone(), account.session.clone());
    let result = blocking(move || {
        // Keep readers queued until publication even if the original frame
        // scrolls out of view during decoding.
        let _guard = guard;
        let image = media::decode_artwork(&mime, &body).ok()?;
        disk::write(&scope, &key, &mime, &body, || {
            api.authenticated_account(&session).is_ok()
                && matches!(network.has_changed(), Ok(false))
        });
        Some(project(image))
    })
    .await?;
    account.api.authenticated_account(&account.session)?;
    Ok(result)
}
