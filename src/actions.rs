//! The hidden form value carries the exact typed rules, including occurrence slots.

use serde::Deserialize;
use uuid::Uuid;

use crate::{
    api::{
        ApiError,
        library::{PlaylistKind, RuleDefinition, RuleDuplicates, RuleSort, RuleSource},
    },
    pages::{Page, PlaylistMetadata, Route, Row, RowKey},
    personal::PersonalCommand,
    personal_bridge::{Effect, Mutation},
};

const DRAFT_MAX: usize = 32 * 1024;
const STALE_VIEW: ApiError = ApiError {
    message: "That playlist changed elsewhere. Review its latest contents before editing it again.",
    expired: false,
    status: 409,
};

const fn error(message: &'static str) -> ApiError {
    ApiError {
        message,
        expired: false,
        status: 0,
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Draft {
    pub name: String,
    pub description: String,
    pub definition: String,
}

fn read_draft(value: &str) -> Result<Draft, ApiError> {
    // The form envelope may expand under JSON escaping even for short drafts.
    if value.len() > 6 * (DRAFT_MAX + 2400) + 100 {
        return Err(error("This playlist draft is too long."));
    }
    serde_json::from_str(value)
        .map_err(|_| error("Open the playlist form again and re-enter your changes."))
}

fn metadata(draft: &Draft) -> Result<(&str, &str), ApiError> {
    let name = draft.name.trim();
    let description = draft.description.as_str();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err(error(
            "Enter a playlist name of 1–100 characters on one line.",
        ));
    }
    if description.chars().count() > 500
        || description
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err(error(
            "Use up to 500 characters for the description; avoid control characters.",
        ));
    }
    Ok((name, description))
}

pub fn new_slot() -> String {
    format!("s_{}", Uuid::new_v4().simple())
}

fn new_definition() -> RuleDefinition {
    RuleDefinition {
        version: 1,
        sources: vec![RuleSource::AllSaved {
            slot_id: new_slot(),
            take: None,
        }],
        include: None,
        exclude: None,
        duplicates: RuleDuplicates::Unique,
        sort: RuleSort::SourceOrder,
        take: None,
    }
}

fn read_rules(value: &str) -> Result<RuleDefinition, ApiError> {
    serde_json::from_str::<RuleDefinition>(value)
        .ok()
        .filter(RuleDefinition::is_valid)
        .ok_or(error("Check the sources, filters and limits."))
}

pub fn prepare(route: &Route, page: &Page, op: &str) -> Result<Draft, ApiError> {
    match op.strip_prefix("prepare-").unwrap_or(op) {
        "new-manual" => Ok(Draft::default()),
        "new-rules" => Ok(Draft {
            definition: serde_json::to_string(&new_definition()).unwrap(),
            ..Draft::default()
        }),
        "rename" => {
            let playlist = current_playlist(route, page)?;
            require(
                playlist.capabilities.edit_metadata,
                "You can’t change this playlist’s details.",
            )?;
            Ok(Draft {
                name: playlist.name.clone(),
                description: page.description.clone(),
                ..Draft::default()
            })
        }
        "rules" => {
            let playlist = current_playlist(route, page)?;
            let definition = current_definition(route, page)?;
            Ok(Draft {
                name: playlist.name.clone(),
                description: page.description.clone(),
                definition: serde_json::to_string(definition).unwrap(),
            })
        }
        "copy" => {
            let playlist = copy_source(route, page)?;
            const SUFFIX: &str = " (copy)";
            let name: String = playlist.name.chars().take(100 - SUFFIX.len()).collect();
            Ok(Draft {
                name: format!("{name}{SUFFIX}"),
                description: page.description.clone(),
                ..Draft::default()
            })
        }
        _ => Err(error("This playlist form is not available.")),
    }
}

/// Translate one explicit intent against the retained page. Revisions are local
/// observation baselines only: Go resolves the store fence in its account lane.
/// Submission, offline/account fencing and observing matching state are separate.
pub fn mutation(
    route: &Route,
    page: &Page,
    op: &str,
    index: Option<usize>,
    value: &str,
) -> Result<Mutation, ApiError> {
    let (command, effect) = match op {
        "new-manual" | "new-rules" => {
            let draft = read_draft(value)?;
            let (name, description) = metadata(&draft)?;
            let rules = op == "new-rules";
            let track_id = if matches!(route, Route::Picker(_)) {
                require(
                    !rules,
                    "Only manual playlists can accept individual tracks.",
                )?;
                Some(picker_track(route, page)?.to_owned())
            } else {
                None
            };
            let definition = rules.then(|| read_rules(&draft.definition)).transpose()?;
            let effect = Effect::Create {
                name: name.into(),
                description: description.into(),
                kind: if rules {
                    PlaylistKind::Derived
                } else {
                    PlaylistKind::Manual
                },
                has_track: track_id.is_some(),
            };
            (
                PersonalCommand::CreatePlaylist {
                    name: name.into(),
                    description: description.into(),
                    definition,
                    track_id,
                },
                effect,
            )
        }
        "rename" => {
            let playlist = current_playlist(route, page)?;
            require(
                playlist.capabilities.edit_metadata,
                "You can’t change this playlist’s details.",
            )?;
            let draft = read_draft(value)?;
            let (name, description) = metadata(&draft)?;
            (
                PersonalCommand::RenamePlaylist {
                    playlist_id: playlist.id.clone(),
                    name: name.into(),
                    description: description.into(),
                },
                Effect::Rename {
                    id: playlist.id.clone(),
                    name: name.into(),
                    description: description.into(),
                    revision: playlist.revision,
                },
            )
        }
        "rules" => {
            let playlist = current_playlist(route, page)?;
            current_definition(route, page)?;
            let draft = read_draft(value)?;
            let definition = read_rules(&draft.definition)?;
            (
                PersonalCommand::SetPlaylistRules {
                    playlist_id: playlist.id.clone(),
                    definition: definition.clone(),
                },
                Effect::Rules {
                    id: playlist.id.clone(),
                    definition,
                    revision: playlist.revision,
                },
            )
        }
        "copy" => {
            let playlist = copy_source(route, page)?;
            let draft = read_draft(value)?;
            let (name, description) = metadata(&draft)?;
            (
                PersonalCommand::CopyPlaylist {
                    playlist_id: playlist.id.clone(),
                    name: name.into(),
                    description: description.into(),
                },
                Effect::Create {
                    name: name.into(),
                    description: description.into(),
                    kind: PlaylistKind::Manual,
                    has_track: false,
                },
            )
        }
        "delete" => {
            // The UI owns confirmation. Only a playlist detail can be deleted.
            let playlist = current_playlist(route, page)?;
            require(
                playlist.capabilities.delete,
                "You can’t delete this playlist.",
            )?;
            (
                PersonalCommand::DeletePlaylist {
                    playlist_id: playlist.id.clone(),
                },
                Effect::Delete {
                    id: playlist.id.clone(),
                },
            )
        }
        "add" => {
            let (track, playlist) = add_target(route, page, index)?;
            (
                PersonalCommand::AddEntry {
                    playlist_id: playlist.id.clone(),
                    track_id: track.into(),
                },
                Effect::Add {
                    id: playlist.id.clone(),
                    track_id: track.into(),
                    revision: playlist.revision,
                    visit: true,
                },
            )
        }
        "remove" => {
            let playlist = current_playlist(route, page)?;
            require(
                playlist.kind == PlaylistKind::Manual && playlist.capabilities.edit_entries,
                "Only tracks in a manual playlist can be removed.",
            )?;
            let (_, row) = selected(page, index)?;
            let entry = entry_id(row, &playlist.id)?;
            (
                PersonalCommand::RemoveEntry {
                    playlist_id: playlist.id.clone(),
                    entry_id: entry.into(),
                },
                Effect::Remove {
                    id: playlist.id.clone(),
                    entry_id: entry.into(),
                    revision: playlist.revision,
                },
            )
        }
        "clear-history" if matches!(route, Route::History) => {
            (PersonalCommand::ClearHistory, Effect::ClearHistory)
        }
        _ => return Err(error("That library action is not available here.")),
    };
    require(
        command.valid(),
        "Review the playlist or track before trying again.",
    )?;
    Ok(Mutation { command, effect })
}

fn require(condition: bool, message: &'static str) -> Result<(), ApiError> {
    if condition {
        Ok(())
    } else {
        Err(error(message))
    }
}

fn current_playlist<'a>(route: &Route, page: &'a Page) -> Result<&'a PlaylistMetadata, ApiError> {
    let Route::Playlist(id) = route else {
        return Err(error("Open a playlist before editing it."));
    };
    page.playlist
        .as_ref()
        .filter(|playlist| &playlist.id == id && playlist.revision > 0)
        .ok_or(STALE_VIEW)
}

fn current_definition<'a>(route: &Route, page: &'a Page) -> Result<&'a RuleDefinition, ApiError> {
    let playlist = current_playlist(route, page)?;
    require(
        playlist.kind == PlaylistKind::Derived && playlist.capabilities.edit_definition,
        "This playlist doesn’t have editable rules.",
    )?;
    page.definition
        .as_ref()
        .ok_or(error("The rules aren’t available yet."))
}

fn copy_source<'a>(route: &Route, page: &'a Page) -> Result<&'a PlaylistMetadata, ApiError> {
    let playlist = current_playlist(route, page)?;
    require(
        playlist.kind == PlaylistKind::Derived && playlist.capabilities.copy_to_manual,
        "This playlist can’t be copied to a manual playlist.",
    )?;
    Ok(playlist)
}

fn selected(page: &Page, index: Option<usize>) -> Result<(usize, &Row), ApiError> {
    index
        .and_then(|index| page.rows.get(index).map(|row| (index, row)))
        .ok_or(error("Select an item first."))
}

fn picker_track<'a>(route: &'a Route, page: &Page) -> Result<&'a str, ApiError> {
    let Route::Picker(track) = route else {
        return Err(error("Choose a playlist to add the track to."));
    };
    if track.is_empty() || page.picker_track_id.as_ref() != Some(track) {
        return Err(error("Select the track again before adding it."));
    }
    Ok(track)
}

fn add_target<'a>(
    route: &'a Route,
    page: &'a Page,
    index: Option<usize>,
) -> Result<(&'a str, &'a PlaylistMetadata), ApiError> {
    let track = picker_track(route, page)?;
    let (_, row) = selected(page, index)?;
    let playlist = row
        .playlist
        .as_ref()
        .filter(|playlist| {
            matches!(&row.key, RowKey::Playlist(id) if id == &playlist.id) && playlist.revision > 0
        })
        .ok_or(error("Select a playlist first."))?;
    require(
        playlist.kind == PlaylistKind::Manual && playlist.capabilities.add_tracks,
        "Only manual playlists can accept individual tracks.",
    )?;
    Ok((track, playlist))
}

fn entry_id<'a>(row: &'a Row, list_id: &str) -> Result<&'a str, ApiError> {
    match &row.key {
        RowKey::ManualEntry {
            playlist_id,
            entry_id,
        } if playlist_id == list_id && !entry_id.is_empty() => Ok(entry_id),
        _ => Err(error("Select a track from this manual playlist.")),
    }
}

/// An editable manual page whose full occurrence order agrees with the live replica.
/// Stored positions may have gaps; drops use occurrence IDs, never track IDs or slots.
pub(crate) struct PlaylistOrder<'a> {
    playlist: &'a PlaylistMetadata,
    rows: &'a [Row],
}

impl<'a> PlaylistOrder<'a> {
    pub(crate) fn current(
        route: &Route,
        page: &'a Page,
        detail: &crate::personal::Playlist,
    ) -> Option<Self> {
        let playlist = current_playlist(route, page).ok()?;
        let summary = &detail.summary;
        let count = Some(page.rows.len() as u64);
        if page.more
            || detail.stale
            || playlist.id != summary.id
            || playlist.revision != summary.revision
            || playlist.kind != PlaylistKind::Manual
            || summary.kind != PlaylistKind::Manual
            || !playlist.capabilities.edit_entries
            || !summary.capabilities.edit_entries
            || playlist.track_count != count
            || summary.track_count != count
            || page.rows.len() != detail.rows.len()
            || !page
                .rows
                .iter()
                .zip(detail.rows.iter())
                .all(|(row, entry)| {
                    entry_id(row, &playlist.id).ok() == Some(entry.id.as_str())
                        && row.position == Some(entry.position)
                        && row.id == entry.track.id
                })
        {
            return None;
        }
        Some(Self {
            playlist,
            rows: &page.rows,
        })
    }

    pub(crate) fn rows(&self) -> impl Iterator<Item = (&str, &Row)> {
        self.rows.iter().map(|row| {
            let entry = entry_id(row, &self.playlist.id).expect("validated manual occurrence");
            (entry, row)
        })
    }

    /// Place the exact entry after its new predecessor, or first when `after` is empty.
    /// The current predecessor is a no-op, not a write. No fallback anchor is allowed.
    pub(crate) fn movement(&self, grabbed: &str, after: &str) -> Option<Mutation> {
        if grabbed == after {
            return None;
        }
        let from = self.rows().position(|(key, _)| key == grabbed)?;
        let previous = from
            .checked_sub(1)
            .and_then(|index| entry_id(&self.rows[index], &self.playlist.id).ok())
            .unwrap_or_default();
        if after == previous || !after.is_empty() && !self.rows().any(|(key, _)| key == after) {
            return None;
        }
        let command = PersonalCommand::MoveEntry {
            playlist_id: self.playlist.id.clone(),
            entry_id: grabbed.into(),
            after: after.into(),
        };
        command.valid().then(|| Mutation {
            command,
            effect: Effect::Move {
                id: self.playlist.id.clone(),
                entry_id: grabbed.into(),
                after: after.into(),
                revision: self.playlist.revision,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::library::PlaylistCapabilities;
    use serde_json::{Value, json};

    fn wire(mutation: &Mutation) -> Value {
        serde_json::to_value(&mutation.command).unwrap()
    }

    #[test]
    fn friendly_default_builds_real_version_one_definition() {
        let recipe = new_definition();
        let wire = serde_json::to_value(&recipe).unwrap();
        assert_eq!(wire["version"], 1);
        assert_eq!(wire["duplicates"], "unique");
        assert_eq!(wire["sort"], "sourceOrder");
        assert_eq!(wire["sources"][0]["kind"], "allSaved");
        let slot = wire["sources"][0]["slotId"].as_str().unwrap();
        assert_eq!(slot.len(), 34);
        assert!(slot.starts_with("s_"));
        assert!(
            slot[2..]
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }

    #[test]
    fn invalid_filters_do_not_fall_back_to_broader_rules() {
        let mut malformed = serde_json::to_value(new_definition()).unwrap();
        for condition in [
            json!({"op":"any","args":[]}),
            json!({"op":"genre","value":"jazz,soul"}),
            json!({"op":"artist","artistId":""}),
            json!({"op":"not","arg":null}),
            json!({"op":"unknown"}),
        ] {
            malformed["include"] = condition;
            assert!(read_rules(&malformed.to_string()).is_err());
        }
        assert!(read_rules("").is_err());
    }

    fn playlist(kind: PlaylistKind) -> PlaylistMetadata {
        let manual = kind == PlaylistKind::Manual;
        PlaylistMetadata {
            id: "list".into(),
            name: "A useful playlist".into(),
            kind,
            revision: 4,
            track_count: Some(2),
            available_count: Some(2),
            capabilities: PlaylistCapabilities {
                edit_metadata: true,
                edit_entries: manual,
                edit_definition: !manual,
                play: true,
                copy_to_manual: !manual,
                delete: true,
                add_tracks: manual,
            },
        }
    }

    #[test]
    fn forms_prefill_existing_details_without_defaulting_missing_rules() {
        let route = Route::Playlist("list".into());
        let definition = new_definition();
        let mut page = Page {
            title: "Rendered title".into(),
            description: "Existing description".into(),
            playlist: Some(playlist(PlaylistKind::Derived)),
            definition: Some(definition.clone()),
            ..Page::default()
        };
        let rename = prepare(&route, &page, "prepare-rename").unwrap();
        assert_eq!(rename.name, "A useful playlist");
        assert_eq!(rename.description, page.description);
        assert_eq!(
            prepare(&route, &page, "rules").unwrap().definition,
            serde_json::to_string(&definition).unwrap()
        );
        page.definition = None;
        assert!(prepare(&route, &page, "rules").is_err());
        let draft = prepare(&Route::Playlists, &Page::default(), "new-rules").unwrap();
        assert!(matches!(
            read_rules(&draft.definition).unwrap().sources.as_slice(),
            [RuleSource::AllSaved { .. }]
        ));
    }

    #[test]
    fn remove_targets_the_occurrence_even_when_tracks_repeat() {
        let row = |id: &str| Row {
            id: "same-track".into(),
            key: RowKey::ManualEntry {
                playlist_id: "list".into(),
                entry_id: id.into(),
            },
            ..Row::default()
        };
        let route = Route::Playlist("list".into());
        let mut page = Page {
            rows: vec![row("entry-1"), row("entry-2"), row("entry-3")],
            playlist: Some(playlist(PlaylistKind::Manual)),
            more: true,
            ..Page::default()
        };
        let removal = mutation(&route, &page, "remove", Some(1), "").unwrap();
        assert_eq!(
            wire(&removal),
            json!({"type":"removeEntry", "playlistId":"list", "entryId":"entry-2"})
        );
        page.rows[1].key = RowKey::ManualEntry {
            playlist_id: "another".into(),
            entry_id: "entry-2".into(),
        };
        assert!(mutation(&route, &page, "remove", Some(1), "").is_err());
    }

    fn order_fixture(count: u64) -> (Route, Page, crate::personal::Playlist) {
        use crate::api::{
            catalog::{CatalogItem, CatalogKind, Coverage},
            library::{CountState, ManualEntry, PlaylistSummary},
        };
        let metadata = playlist(PlaylistKind::Manual);
        let track = CatalogItem {
            kind: CatalogKind::Track,
            id: "same-track".into(),
            name: "Same track".into(),
            artists: Vec::new(),
            album_artist: None,
            genres: Vec::new(),
            album_id: String::new(),
            album_name: String::new(),
            album_type: String::new(),
            release_date: String::new(),
            relation: String::new(),
            duration_ms: 0,
            disc_number: 0,
            track_number: 0,
            has_audio: true,
            coverage: Coverage::default(),
        };
        let detail = crate::personal::Playlist {
            summary: PlaylistSummary {
                id: metadata.id,
                name: metadata.name,
                description: String::new(),
                kind: metadata.kind,
                count_state: CountState::Exact,
                evaluation_state: None,
                evaluation_error_code: None,
                track_count: Some(count),
                available_count: Some(count),
                capabilities: metadata.capabilities,
                revision: metadata.revision,
                artwork_revision: 0,
                created_at: String::new(),
                updated_at: String::new(),
            },
            definition: None,
            token: String::new(),
            rows: (0..count)
                .map(|index| ManualEntry {
                    id: format!("entry-{index}"),
                    position: 2 * index,
                    track: track.clone(),
                })
                .collect::<Vec<_>>()
                .into(),
            stale: false,
        };
        (
            Route::Playlist(detail.summary.id.clone()),
            crate::pages::personal_playlist(&detail.summary, None, &detail.rows),
            detail,
        )
    }

    #[test]
    fn exact_drops_move_duplicate_occurrences_anywhere_in_the_complete_page() {
        let (route, page, detail) = order_fixture(600);
        let order = PlaylistOrder::current(&route, &page, &detail).unwrap();
        assert_eq!(order.rows().count(), 600);
        for (index, (key, row)) in order.rows().enumerate() {
            assert_eq!(key, format!("entry-{index}"));
            assert_eq!(row.position, Some(2 * index as u64));
            assert_eq!(row.id, "same-track");
        }
        for (entry, after) in [
            ("entry-599", ""),
            ("entry-599", "entry-2"),
            ("entry-0", "entry-599"),
        ] {
            let edit = order.movement(entry, after).unwrap();
            assert_eq!(
                wire(&edit),
                json!({
                    "type": "moveEntry", "playlistId": "list", "entryId": entry, "after": after
                })
            );
            assert!(
                matches!(edit.effect, Effect::Move { id, entry_id, after: anchor, revision: 4 }
                if id == "list" && entry_id == entry && anchor == after)
            );
        }
        for (entry, after) in [
            ("entry-0", ""),
            ("entry-10", "entry-9"),
            ("entry-599", "entry-598"),
            ("entry-2", "entry-2"),
            ("entry-2", "same-track"),
            ("same-track", ""),
            ("entry-2", "missing"),
            ("", "entry-1"),
        ] {
            assert!(order.movement(entry, after).is_none());
        }
    }

    #[test]
    fn order_rejects_a_noneditable_incomplete_or_superseded_projection() {
        let (route, page, detail) = order_fixture(3);
        let current = |page: &Page, detail: &crate::personal::Playlist| {
            PlaylistOrder::current(&route, page, detail).is_some()
        };
        assert!(current(&page, &detail));
        assert!(PlaylistOrder::current(&Route::Playlists, &page, &detail).is_none());
        for stale in [
            crate::personal::Playlist {
                stale: true,
                ..detail.clone()
            },
            crate::personal::Playlist {
                summary: crate::api::library::PlaylistSummary {
                    revision: detail.summary.revision + 1,
                    ..detail.summary.clone()
                },
                ..detail.clone()
            },
        ] {
            assert!(!current(&page, &stale));
        }
        let mut moved = detail.clone();
        let (first, last) = (moved.rows[0].id.clone(), moved.rows[2].id.clone());
        let rows = std::sync::Arc::make_mut(&mut moved.rows);
        rows[0].id = last;
        rows[2].id = first;
        // Even same-revision structural replacement cannot borrow the old row order.
        assert!(!current(&page, &moved));
        let mut wrong_slots = detail.clone();
        std::sync::Arc::make_mut(&mut wrong_slots.rows)[1].position += 1;
        assert!(!current(&page, &wrong_slots));
        let mut partial = page.clone();
        partial.rows.pop();
        assert!(!current(&partial, &detail));
        let mut read_only = detail.clone();
        read_only.summary.capabilities.edit_entries = false;
        assert!(!current(&page, &read_only));
        let mut derived = detail.clone();
        derived.summary.kind = PlaylistKind::Derived;
        let rules = crate::pages::personal_playlist(&derived.summary, None, &derived.rows);
        assert!(!current(&rules, &derived));
    }

    #[test]
    fn picker_uses_typed_manual_target_and_originating_track() {
        let row = Row {
            key: RowKey::Playlist("list".into()),
            playlist: Some(playlist(PlaylistKind::Manual)),
            ..Row::default()
        };
        let mut page = Page {
            rows: vec![row],
            picker_track_id: Some("track".into()),
            ..Page::default()
        };
        let route = Route::Picker("track".into());
        let add = mutation(&route, &page, "add", Some(0), "").unwrap();
        assert_eq!(
            wire(&add),
            json!({"type":"addEntry", "playlistId":"list", "trackId":"track"})
        );
        assert!(
            matches!(add.effect, Effect::Add { id, track_id, revision: 4, visit: true }
            if id == "list" && track_id == "track")
        );
        assert!(mutation(&Route::Picker("another".into()), &page, "add", Some(0), "").is_err());
        page.rows[0].playlist = Some(playlist(PlaylistKind::Derived));
        assert!(mutation(&route, &page, "add", Some(0), "").is_err());
    }

    #[test]
    fn description_only_edit_preserves_the_full_eighty_emoji_name() {
        let name = "🎵".repeat(80);
        let playlist = PlaylistMetadata {
            name: name.clone(),
            ..playlist(PlaylistKind::Manual)
        };
        let route = Route::Playlist("list".into());
        let page = Page {
            title: "🎵".repeat(64), // 256-byte presentation limit, not the editable name.
            description: "Previous description".into(),
            playlist: Some(playlist),
            ..Page::default()
        };
        let mut draft = prepare(&route, &page, "rename").unwrap();
        assert_eq!(draft.name, name);
        draft.description = "Changed description only".into();
        let envelope = json!({"name": draft.name, "description": draft.description, "definition": draft.definition}).to_string();
        let edit = mutation(&route, &page, "rename", None, &envelope).unwrap();
        assert_eq!(
            wire(&edit),
            json!({"type":"renamePlaylist", "playlistId":"list", "name":name, "description":"Changed description only"})
        );
        assert!(matches!(edit.effect, Effect::Rename { revision: 4, .. }));
    }

    #[test]
    fn create_uses_definition_or_picker_track_as_appropriate() {
        let envelope = json!({"name": "  A new list  ", "description": "Description", "definition": serde_json::to_string(&new_definition()).unwrap()}).to_string();
        let page = Page::default();
        let manual = mutation(&Route::Playlists, &page, "new-manual", None, &envelope).unwrap();
        let metadata =
            json!({"type":"createPlaylist", "name":"A new list", "description":"Description"});
        assert_eq!(wire(&manual), metadata);
        let picker = Route::Picker("track".into());
        let picker_page = Page {
            picker_track_id: Some("track".into()),
            ..Page::default()
        };
        let with_track = mutation(&picker, &picker_page, "new-manual", None, &envelope).unwrap();
        let mut expected = metadata;
        expected["trackId"] = json!("track");
        assert_eq!(wire(&with_track), expected);
        assert!(matches!(
            with_track.effect,
            Effect::Create {
                kind: PlaylistKind::Manual,
                has_track: true,
                ..
            }
        ));
        assert!(mutation(&picker, &picker_page, "new-rules", None, &envelope).is_err());
        let rules = mutation(&Route::Playlists, &page, "new-rules", None, &envelope).unwrap();
        let command = wire(&rules);
        assert_eq!(command["type"], "createPlaylist");
        assert_eq!(command["definition"]["sources"][0]["kind"], "allSaved");
        assert!(command.get("trackId").is_none());
        assert!(matches!(
            rules.effect,
            Effect::Create {
                kind: PlaylistKind::Derived,
                has_track: false,
                ..
            }
        ));
    }

    #[test]
    fn rules_edit_keeps_slots_and_uses_the_v3_definition_command() {
        let previous = new_definition();
        let route = Route::Playlist("list".into());
        let page = Page {
            playlist: Some(playlist(PlaylistKind::Derived)),
            definition: Some(previous.clone()),
            ..Page::default()
        };
        let expected = RuleDefinition {
            sort: RuleSort::Title,
            ..previous
        };
        let envelope = json!({"definition": serde_json::to_string(&expected).unwrap()}).to_string();
        let edit = mutation(&route, &page, "rules", None, &envelope).unwrap();
        assert_eq!(
            wire(&edit),
            json!({"type":"setPlaylistRules", "playlistId":"list", "definition":expected})
        );
        assert!(
            matches!(edit.effect, Effect::Rules { id, definition, revision: 4 }
            if id == "list" && definition == expected)
        );
    }

    #[test]
    fn delete_requires_the_retained_playlist_and_retired_track_actions_stay_unavailable() {
        let page = Page {
            playlist: Some(playlist(PlaylistKind::Manual)),
            ..Page::default()
        };
        let route = Route::Playlist("list".into());
        let deletion = mutation(&route, &page, "delete", None, "").unwrap();
        assert_eq!(
            wire(&deletion),
            json!({"type":"deletePlaylist", "playlistId":"list"})
        );
        assert!(
            mutation(
                &Route::Playlist("another".into()),
                &page,
                "delete",
                None,
                ""
            )
            .is_err()
        );
        let catalog = Page {
            rows: vec![Row {
                key: RowKey::Track("track".into()),
                kind: "track".into(),
                id: "track".into(),
                ..Row::default()
            }],
            ..Page::default()
        };
        let route = Route::Album("album".into());
        for operation in ["like", "unlike"] {
            let error = mutation(&route, &catalog, operation, Some(0), "")
                .err()
                .unwrap();
            assert_eq!(error.message, "That library action is not available here.");
        }
    }
}
