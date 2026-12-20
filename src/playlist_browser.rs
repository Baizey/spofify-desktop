//! Downloaded collections and their pins. Normal playlist browsing uses personal_cache.

use crate::{
    api::{ApiError, library::PlaylistKind},
    collections,
    desk::Access,
    pages::{Page, Route, Row, RowKey},
    playlist_pin_store::{Provenance, Record, Store, Target},
};

fn playlist_row_key(kind: PlaylistKind, playlist_id: &str, occurrence_id: &str) -> RowKey {
    match kind {
        PlaylistKind::Manual => RowKey::ManualEntry {
            playlist_id: playlist_id.into(),
            entry_id: occurrence_id.into(),
        },
        PlaylistKind::Derived => RowKey::DerivedOccurrence {
            playlist_id: playlist_id.into(),
            occurrence_id: occurrence_id.into(),
        },
    }
}

/// Local detail projection keeps original manifest positions even when unavailable
/// audio is filtered. Never look up identity by track ID or visible row index.
fn apply_saved_provenance(page: &mut Page, id: &str, kind: PlaylistKind, source: &Provenance) {
    page.playlist_membership_revision = Some(source.revision);
    for row in &mut page.rows {
        if let Some(occurrence_id) = row
            .position
            .and_then(|position| usize::try_from(position).ok())
            .and_then(|position| source.occurrence_ids.get(position))
        {
            row.key = playlist_row_key(kind, id, occurrence_id);
        }
    }
}

impl Target {
    pub(crate) fn route(&self) -> Route {
        use collections::Kind;
        match self.kind {
            Kind::Album => Route::Album(self.id.clone()),
            Kind::Artist => Route::Artist(self.id.clone()),
            Kind::Manual | Kind::Derived => Route::Playlist(self.id.clone()),
        }
    }
}

pub(crate) fn target(route: &Route, page: &Page, row: Option<&Row>) -> Option<Target> {
    let meta = match (route, row) {
        (Route::Album(id) | Route::Artist(id), None)
            if page.kind == route.kind() && !page.local_audio && !page.title.is_empty() =>
        {
            return Some(Target {
                id: id.clone(),
                title: page.title.clone(),
                kind: if matches!(route, Route::Album(_)) {
                    collections::Kind::Album
                } else {
                    collections::Kind::Artist
                },
            });
        }
        (Route::Playlists, Some(r)) if matches!(&r.route, Some(Route::Playlist(id)) if id == &r.id) => {
            r.playlist.as_ref().filter(|m| m.id == r.id)
        }
        (Route::Playlist(id), None) => page.playlist.as_ref().filter(|m| &m.id == id),
        _ => None,
    }?;
    Some(Target {
        id: meta.id.clone(),
        title: meta.name.clone(),
        kind: meta.kind.into(),
    })
}

fn pin_rows<'a>(
    records: Vec<Record>,
    available: &'a std::collections::HashSet<&str>,
) -> impl Iterator<Item = Row> + 'a {
    records
        .into_iter()
        .filter(|r| r.wanted || r.undoable())
        .map(|r| {
            let (title, detail) = match &r.committed {
                Some(m) => {
                    let count = m
                        .tracks
                        .iter()
                        .filter(|id| available.contains(id.as_str()))
                        .count();
                    let detail = if count == m.tracks.len() {
                        "Saved".into()
                    } else {
                        format!("{count} of {} available", m.tracks.len())
                    };
                    (m.title.as_str(), detail)
                }
                None => (r.target.title.as_str(), "Pending".into()),
            };
            let mut row = collections::saved_pin_row(&r.key, title, r.target.kind, detail);
            // Artwork follows the catalog identity; navigation and removal
            // retain the account-scoped Saved key in row.route and row.id.
            row.key = match r.target.kind {
                collections::Kind::Album => RowKey::Album(r.target.id),
                collections::Kind::Artist => RowKey::Artist(r.target.id),
                collections::Kind::Manual | collections::Kind::Derived => {
                    RowKey::Playlist(r.target.id)
                }
            };
            row
        })
}

pub(crate) async fn saved_rows(
    access: &Access,
    tracks: &[Row],
) -> Result<(Vec<Row>, Option<ApiError>), ApiError> {
    let disk_access = access.clone();
    let pins = disk(move || Store::open_default(&disk_access)?.scan(&disk_access)).await;
    let collections = collections::list(access).await;
    access.api.authenticated_account(&access.session)?;
    let mut warning = collections.as_ref().err().copied();
    let mut rows = collections.unwrap_or_default();
    match pins {
        Ok((records, unreadable)) => {
            if !unreadable.is_empty() {
                warning = Some(ApiError {
                    message: "Some saved collections could not be loaded.",
                    status: 0,
                    expired: false,
                });
            }
            let available = tracks
                .iter()
                .filter(|r| r.playable)
                .map(|r| r.id.as_str())
                .collect();
            rows.extend(pin_rows(records, &available));
        }
        Err(error) => warning = Some(error),
    }
    rows.sort_unstable_by(|a, b| a.title.cmp(&b.title).then_with(|| a.id.cmp(&b.id)));
    Ok((rows, warning))
}

/// Resolve the online source of a pin without consulting local audio.
pub(crate) async fn online_target(access: &Access, id: &str) -> Result<Option<Target>, ApiError> {
    Ok(record(access, id)
        .await?
        .filter(|r| r.wanted || r.undoable())
        .map(|r| r.target))
}

pub(crate) async fn detail(access: &Access, id: &str) -> Result<Page, ApiError> {
    let Some(record) = record(access, id).await? else {
        return collections::detail(access, id).await;
    };
    if !record.wanted && !record.undoable() {
        return Err(ApiError {
            message: "This collection is not saved on this device.",
            status: 404,
            expired: false,
        });
    }
    let target = record.target;
    let mut page = if let Some(member) = record.committed {
        let mut page =
            collections::saved_pin_page(access, member.title, target.kind, member.tracks).await?;
        if let (Some(kind), Some(source)) = (target.kind.playlist(), member.provenance) {
            apply_saved_provenance(&mut page, &target.id, kind, &source);
        }
        page
    } else {
        Page {
            title: target.title.clone(),
            kind: "saved-collection".into(),
            ..Page::default()
        }
    };
    page.saved_pin = Some(target);
    Ok(page)
}

pub(crate) async fn change_snapshot(
    access: &Access,
    id: &str,
    undo: Option<u64>,
) -> Result<(), ApiError> {
    if record(access, id).await?.is_some() {
        return Err(ApiError {
            message: "This saved collection changed.",
            expired: false,
            status: 409,
        });
    }
    collections::remove(access, id, undo).await
}

async fn record(access: &Access, id: &str) -> Result<Option<Record>, ApiError> {
    let (access, id) = (access.clone(), id.to_owned());
    disk(move || Store::open_default(&access)?.get(&access, &id)).await
}

async fn disk<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f).await.map_err(|_| ApiError {
        message: "Unable to access saved collections.",
        status: 0,
        expired: false,
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::library::PlaylistCapabilities, pages::PlaylistMetadata, playlist_pin_store::Membership,
    };

    #[test]
    fn saved_pin_provenance_uses_manifest_position_not_visible_index_or_track_id() {
        for kind in [PlaylistKind::Manual, PlaylistKind::Derived] {
            let source = Provenance {
                revision: 7,
                occurrence_ids: ["last", "missing", "first"].map(str::to_owned).into(),
            };
            let mut page = Page {
                rows: [0, 2]
                    .map(|position| Row {
                        id: "same-track".into(),
                        key: RowKey::Track("same-track".into()),
                        position: Some(position),
                        ..Row::default()
                    })
                    .into(),
                ..Page::default()
            };
            apply_saved_provenance(&mut page, "playlist", kind, &source);
            assert_eq!(page.playlist_membership_revision, Some(7));
            for (row, occurrence) in page.rows.iter().zip(["last", "first"]) {
                assert_eq!(row.id, "same-track");
                assert_eq!(
                    row.key,
                    match kind {
                        PlaylistKind::Manual => RowKey::ManualEntry {
                            playlist_id: "playlist".into(),
                            entry_id: occurrence.into(),
                        },
                        PlaylistKind::Derived => RowKey::DerivedOccurrence {
                            playlist_id: "playlist".into(),
                            occurrence_id: occurrence.into(),
                        },
                    }
                );
            }
        }
    }

    #[test]
    fn summary_identifies_the_pin_target_without_playlist_detail() {
        for kind in [PlaylistKind::Manual, PlaylistKind::Derived] {
            let id = "playlist-id".to_owned();
            let mut row = Row {
                id: id.clone(),
                route: Some(Route::Playlist(id.clone())),
                playlist: Some(PlaylistMetadata {
                    id: id.clone(),
                    name: "Large playlist".into(),
                    kind,
                    revision: 7,
                    track_count: Some(1_000_000),
                    available_count: None,
                    capabilities: PlaylistCapabilities {
                        edit_metadata: false,
                        edit_entries: false,
                        edit_definition: false,
                        play: false,
                        copy_to_manual: false,
                        delete: false,
                        add_tracks: false,
                    },
                }),
                ..Row::default()
            };
            let page = Page::default();
            let selected = target(&Route::Playlists, &page, Some(&row)).unwrap();
            assert_eq!(selected.id, id);
            assert_eq!(selected.kind.playlist(), Some(kind));
            assert!(target(&Route::Playlist(id), &page, None).is_none());
            row.id = "different-id".into();
            assert!(target(&Route::Playlists, &page, Some(&row)).is_none());
        }
    }

    #[test]
    fn saved_list_distinguishes_pending_complete_and_unpinned_playlists() {
        let pin = |key: &str, wanted, committed| Record {
            target: Target {
                id: key.into(),
                title: "Pin intent".into(),
                kind: collections::Kind::Manual,
            },
            key: key.into(),
            token: "test".into(),
            undo_until: None,
            wanted,
            committed,
        };
        let committed = Membership {
            title: "Last complete membership".into(),
            tracks: vec!["track".into()],
            provenance: None,
        };
        let rows: Vec<_> = pin_rows(
            vec![
                pin("pending", true, None),
                pin("saved", true, Some(committed)),
                pin("retired", false, None),
            ],
            &std::collections::HashSet::from(["track"]),
        )
        .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (&*rows[0].title, &*rows[0].detail),
            ("Pin intent", "Pending")
        );
        assert_eq!(
            (&*rows[1].title, &*rows[1].detail),
            ("Last complete membership", "Saved")
        );
    }
}
