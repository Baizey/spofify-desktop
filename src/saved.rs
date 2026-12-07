//! Track-level adapter for the Saved screen; disk operations run off the desk actor.

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};
use tokio::sync::Semaphore;

use crate::{
    api::{ApiError, Item},
    desk::Access,
    engine::Command,
    offline::{self, Download, OfflineStore},
    pages::{MusicMetadata, Page, Route, Row, RowKey},
    player::{LocalContext, LocalTrack},
    socket::{Context as PlaybackSource, ContextKind, PlaybackContext, TrackRef},
};

const STORAGE: ApiError = ApiError {
    message: "Unable to access private download storage.",
    expired: false,
    status: 0,
};
const MODE_CHANGED: ApiError = ApiError {
    message: "The playback mode changed.",
    expired: false,
    status: 0,
};
static SELECTED_READ_SLOT: OnceLock<Arc<Semaphore>> = OnceLock::new();

const INVALID_TRACK: ApiError = ApiError {
    message: "This item is not a saved track.",
    expired: false,
    status: 0,
};

fn error(err: offline::Error) -> ApiError {
    use offline::Error::*;
    if let Api(err) = err {
        return if err.status == 409 {
            ApiError {
                message: "The recording changed during the download and was not saved.",
                ..err
            }
        } else {
            err
        };
    }
    ApiError {
        message: match err {
            Api(_) => unreachable!(),
            InvalidTrack => "This item cannot be downloaded.",
            NotDownloaded => "This track has not been downloaded.",
            AlreadyDownloaded => "This track is already downloaded.",
            Full => "There is no space for this download. Free disk space and try again.",
            Busy => "The download store is busy. Try again shortly.",
            Storage => STORAGE.message,
            Damaged => "The downloaded file or store layout is invalid.",
            RecordingChanged => {
                "This download changed. Open the song list again to play the current version."
            }
            UnsupportedAudio => "This audio cannot be played on this device.",
            InvalidMedia => "Unable to verify this track’s download.",
            Offline => "Downloads are unavailable while offline.",
            Cancelled => "The download was cancelled.",
        },
        expired: false,
        status: 0,
    }
}

pub(crate) async fn inventory(access: &Access) -> Result<HashMap<String, Download>, ApiError> {
    offline::VerifiedDownloads::for_browsing(access.api.clone(), access.session.clone())
        .map_err(error)?
        .verified_records(None)
        .await
        .map_err(error)
}

pub async fn storage_summary(access: &Access) -> Result<String, ApiError> {
    let (api, session) = (access.api.clone(), access.session.clone());
    let (count, bytes) = tokio::task::spawn_blocking(move || {
        let rows = match OfflineStore::open_existing().map_err(error)? {
            Some(store) => store.list(&api, &session).map_err(error)?,
            None => Vec::new(),
        };
        Ok::<_, ApiError>((rows.len(), rows.iter().map(|row| row.bytes).sum::<u64>()))
    })
    .await
    .map_err(|_| STORAGE)??;
    Ok(storage_label(count, bytes))
}

fn storage_label(count: usize, bytes: u64) -> String {
    let size = if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    };
    format!(
        "{size} · {count} {}",
        if count == 1 {
            "downloaded song"
        } else {
            "downloaded songs"
        }
    )
}

pub async fn page(access: &Access) -> Result<Page, ApiError> {
    let mut items: Vec<_> = inventory(access).await?.into_values().collect();
    items.sort_unstable_by(|a, b| {
        a.item
            .name
            .cmp(&b.item.name)
            .then_with(|| a.item.id.cmp(&b.item.id))
    });
    let rows = items
        .into_iter()
        .map(|download| {
            let item = download.item;
            Row {
                kind: "track".into(),
                title: item.name.clone(),
                subtitle: item.artists.clone(),
                detail: item.album_name.clone(),
                playable: true,
                id: item.id.clone(),
                key: RowKey::Track(item.id.clone()),
                music: MusicMetadata::track_credits(
                    &item.artist_credits,
                    item.album_artist.as_ref(),
                ),
                item: Some(item),
                local_recording: Some(download.recording),
                ..Row::default()
            }
        })
        .collect::<Vec<_>>();
    Ok(Page {
        title: "Downloads".into(),
        kind: "offline".into(),
        total: Some(rows.len() as u64),
        rows,
        ..Page::default()
    })
}

pub async fn save(access: &Access, row: &Row) -> Result<(), ApiError> {
    let check_playlist = || match &row.key {
        crate::pages::RowKey::DerivedOccurrence {
            playlist_id,
            occurrence_id,
        } if !access.personal.can_download_playlist_row(
            access.epoch,
            playlist_id,
            occurrence_id,
            &row.id,
        ) =>
        {
            Err(offline::Error::RecordingChanged)
        }
        _ => Ok(()),
    };
    check_playlist().map_err(error)?;
    let item = row
        .item
        .as_ref()
        .filter(|item| item.id == row.id)
        .ok_or(INVALID_TRACK)?;
    let mut network = access.session.network_changes();
    if access.offline || *network.borrow_and_update() & 1 != 0 {
        return Err(error(offline::Error::Offline));
    }
    access.api.authenticated_account(&access.session)?;
    tokio::select! {
        biased;
        _ = network.changed() => Err(error(offline::Error::Offline)),
        result = async {
            let store = OfflineStore::open_for_download(OfflineStore::open_default).await.map_err(error)?;
            check_playlist().map_err(error)?;
            match store.download_for_access(access, item).await {
                Ok(_) | Err(offline::Error::AlreadyDownloaded) => Ok(()),
                Err(err) => Err(error(err)),
            }
        } => result,
    }
}

pub async fn remove(access: &Access, row: &Row) -> Result<(), ApiError> {
    let item = row
        .item
        .as_ref()
        .filter(|item| item.id == row.id)
        .ok_or(INVALID_TRACK)?;
    let api = access.api.clone();
    let session = access.session.clone();
    let id = item.id.clone();
    tokio::task::spawn_blocking(move || OfflineStore::open_default()?.remove(&api, &session, &id))
        .await
        .map_err(|_| STORAGE)?
        .map_err(error)?;
    Ok(())
}

pub async fn play(
    access: &Access,
    route: &Route,
    page: &Page,
    index: Option<usize>,
    enqueue: bool,
) -> Result<Command, ApiError> {
    access.api.authenticated_account(&access.session)?;
    let mut network = access.session.network_changes();
    let mode_stamp = *network.borrow_and_update();
    let occurrence = index
        .or_else(|| {
            page.rows
                .iter()
                .position(|r| r.kind == "track" && r.playable)
        })
        .ok_or(INVALID_TRACK)?;
    let ordered = page.ordered_track_play && index.is_some() && !enqueue;
    let order = if ordered {
        Some(
            page.ordered_track_rows(occurrence, |row| local_item(row).is_some())
                .ok_or(INVALID_TRACK)?,
        )
    } else {
        None
    };
    let (rows, selected) = selection(page, occurrence, order.as_deref())?;
    let (row, item) = rows[selected];
    let track_id = item.id.clone();
    let recording = row.local_recording.ok_or(INVALID_TRACK)?;
    let slot = SELECTED_READ_SLOT
        .get_or_init(|| Arc::new(Semaphore::new(1)))
        .clone();
    let (store, input) = tokio::select! {
        biased;
        _ = network.changed() => return Err(MODE_CHANGED),
        result = offline::read_verified_recording(access.api.clone(), access.session.clone(), slot, track_id, recording, OfflineStore::open_default) => result.map_err(error)?,
    };
    access.api.authenticated_account(&access.session)?;
    if *network.borrow() != mode_stamp {
        return Err(MODE_CHANGED);
    }
    // Prefer the presentation metadata paired with the verified local bytes.
    // Other occurrences carry only identities/labels and load lazily in the engine.
    let context = LocalContext::for_page(route, page);
    let playback_context = saved_playback_context(&context, page);
    let mut queue: Vec<_> = rows
        .into_iter()
        .enumerate()
        .map(|(i, (row, item))| {
            let item = if i == selected { &input.item } else { item };
            let source = saved_playback_ref(&playback_context, &row.key, &item.id);
            let playback_context = playback_context.clone().filter(|c| {
                !matches!(c.kind, ContextKind::Playlist | ContextKind::Derived) || source.is_some()
            });
            LocalTrack {
                id: item.id.clone(),
                title: item.name.clone(),
                subtitle: item.artists.clone(),
                album_name: item.album_name.clone(),
                duration: item.duration_ms as f64 / 1000.0,
                music: row.music.clone(),
                context: context.clone(),
                recording: row.local_recording,
                source,
                playback_context,
            }
        })
        .collect();
    let single = !ordered
        && index.is_some()
        && (enqueue || matches!(route, Route::Search(_) | Route::History));
    let selected = if single {
        queue = vec![queue.swap_remove(selected)];
        0
    } else {
        selected
    };
    if enqueue {
        Ok(Command::QueueSaved {
            mode_stamp,
            queue,
            store,
        })
    } else {
        Ok(Command::PlaySaved {
            mode_stamp,
            queue,
            index: selected,
            input,
            store,
        })
    }
}

fn saved_playback_context(context: &Option<LocalContext>, page: &Page) -> Option<PlaybackContext> {
    if let Some((pin, revision)) = page
        .saved_pin
        .as_ref()
        .zip(page.playlist_membership_revision)
    {
        let kind = match pin.kind {
            crate::api::library::PlaylistKind::Manual => ContextKind::Playlist,
            crate::api::library::PlaylistKind::Derived => ContextKind::Derived,
        };
        return Some(PlaybackContext {
            context: PlaybackSource {
                kind,
                id: pin.id.clone(),
                name: page.title.clone(),
            },
            revision,
            fence: None,
        });
    }
    let context = context.as_ref()?;
    let kind = match context.kind {
        "album" => ContextKind::Album,
        "artist" => ContextKind::Artist,
        "playlist" => ContextKind::Playlist,
        "derived" => ContextKind::Derived,
        _ => return None,
    };
    Some(
        PlaybackSource {
            kind,
            id: context.id.clone(),
            name: context.name.clone(),
        }
        .into(),
    )
}

fn saved_playback_ref(
    context: &Option<PlaybackContext>,
    key: &RowKey,
    id: &str,
) -> Option<TrackRef> {
    let context = context.as_ref()?;
    match (context.kind, key) {
        (
            ContextKind::Playlist,
            RowKey::ManualEntry {
                playlist_id,
                entry_id,
            },
        ) if context.id == *playlist_id => Some(TrackRef {
            id: id.into(),
            entry_id: Some(entry_id.clone()),
            ..Default::default()
        }),
        (
            ContextKind::Derived,
            RowKey::DerivedOccurrence {
                playlist_id,
                occurrence_id,
            },
        ) if context.id == *playlist_id => Some(TrackRef {
            id: id.into(),
            target_id: Some(playlist_id.clone()),
            occurrence_id: Some(occurrence_id.clone()),
            ..Default::default()
        }),
        _ => None,
    }
}

fn local_item(row: &Row) -> Option<&Item> {
    row.local_recording?;
    row.item
        .as_ref()
        .filter(|item| row.playable && row.id == item.id && item.kind == "track" && item.has_audio)
}

fn selection<'a>(
    page: &'a Page,
    visible_index: usize,
    order: Option<&[usize]>,
) -> Result<(Vec<(&'a Row, &'a Item)>, usize), ApiError> {
    let mut queue = Vec::new();
    let mut selected = None;
    for (visible, row) in page.rows.iter().enumerate() {
        if order.is_some_and(|indices| indices.binary_search(&visible).is_err()) {
            continue;
        }
        let Some(item) = local_item(row) else {
            continue;
        };
        if visible == visible_index {
            selected = Some(queue.len());
        }
        queue.push((row, item));
    }
    Ok((queue, selected.ok_or(INVALID_TRACK)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Item;

    fn row(id: &str, playable: bool) -> Row {
        Row {
            id: id.into(),
            kind: "track".into(),
            playable,
            local_recording: Some(offline::Recording::fixture()),
            item: Some(Item {
                id: id.into(),
                name: id.into(),
                kind: "track".into(),
                artists: String::new(),
                artist_credits: vec![],
                album_artist: None,
                album_id: String::new(),
                album_name: String::new(),
                duration_ms: 0,
                has_audio: true,
                track_number: 0,
                disc_number: 0,
            }),
            ..Row::default()
        }
    }

    #[test]
    fn storage_label_reports_only_downloads() {
        assert_eq!(storage_label(0, 0), "0 B · 0 downloaded songs");
        assert_eq!(storage_label(1, 2048), "2.0 KiB · 1 downloaded song");
        assert_eq!(
            storage_label(3, 2 * 1024 * 1024),
            "2.0 MiB · 3 downloaded songs"
        );
    }

    #[test]
    fn history_play_rotates_verified_rows_without_substituting_a_missing_selection() {
        use crate::player::{Change, LocalQueue};
        let mut missing = row("missing", true);
        missing.local_recording = None;
        let page = Page {
            ordered_track_play: true,
            rows: vec![row("A", true), missing, row("B", true), row("C", true)],
            ..Page::default()
        };
        let order = |index| page.ordered_track_rows(index, |row| local_item(row).is_some());
        let mut local = LocalQueue::default();
        let indices = order(2).unwrap();
        let (rows, selected) = selection(&page, 2, Some(&indices)).unwrap();
        assert_eq!(
            local.replace(
                rows.into_iter()
                    .map(|(row, item)| LocalTrack {
                        id: item.id.clone(),
                        recording: row.local_recording,
                        ..Default::default()
                    })
                    .collect(),
                selected,
                false
            ),
            Change::Start
        );
        assert!(order(1).is_none());
        assert!(selection(&page, 1, None).is_err());
        assert_eq!(
            local
                .entries
                .iter()
                .map(|e| e.track.id.as_str())
                .collect::<Vec<_>>(),
            ["B", "C", "A"]
        );
        assert!(
            local
                .entries
                .iter()
                .all(|e| e.track.source.is_none() && e.track.playback_context.is_none())
        );
    }

    #[test]
    fn large_saved_view_can_play_an_occurrence_after_the_old_queue_limit() {
        let mut rows = vec![Row::default()];
        rows.extend((0..1161).map(|i| row("repeat", i != 1000)));
        let page = Page {
            rows,
            ..Page::default()
        };
        let (queue, selected) = selection(&page, 1161, None).unwrap();
        assert_eq!(queue.len(), 1160);
        assert_eq!(selected, 1159);
        assert_eq!(queue[selected].1.id, "repeat");
    }

    #[test]
    fn saved_queue_keeps_manifest_order_and_selects_the_second_duplicate() {
        let page = Page {
            rows: vec![
                Row::default(), // Saved collection row, with no track item.
                row("before", true),
                row("duplicate", true),
                row("missing", false),
                row("between", true),
                row("duplicate", true),
                row("after", true),
            ],
            ..Page::default()
        };
        // Pure projection of the saved snapshot, with no API or network access.
        let (queue, selected) = selection(&page, 5, None).unwrap();
        assert_eq!(selected, 3);
        assert_eq!(queue[selected].1.id, "duplicate");
        assert_eq!(
            queue
                .into_iter()
                .map(|(_, item)| item.id.as_str())
                .collect::<Vec<_>>(),
            ["before", "duplicate", "between", "duplicate", "after"]
        );
        assert_eq!(selection(&page, 2, None).unwrap().1, 1);
        assert!(selection(&page, 0, None).is_err());
        assert!(selection(&page, 3, None).is_err());
    }
}
