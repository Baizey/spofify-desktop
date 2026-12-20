//! Playlist presentation shared by the desktop and native fixtures.
use crate::{AppWindow, PlaylistArt, RailDrop, RailGeometry, RailMoves, RailPlaylist, RailSlot};
use slint::{ComponentHandle, Model, ModelNotify, ModelRc, ModelTracker};
use std::{cell::Cell, rc::Rc};

#[derive(Default)]
struct VisibleRows {
    bounds: Cell<(i32, i32)>,
    notify: ModelNotify,
}

impl VisibleRows {
    fn show(&self, start: i32, end: i32) {
        let (mut first, mut last) = self.bounds.get();
        if (first, last) == (start, end) {
            return;
        }
        if first == last || start == end || last <= start || end <= first {
            self.bounds.set((start, end));
            self.notify.reset();
            return;
        }

        // Splice only the edges: an occurrence remaining in view keeps its
        // delegate, focus, and gesture identity as the viewport moves.
        if start > first {
            self.bounds.set((start, last));
            self.notify.row_removed(0, (start - first) as usize);
            first = start;
        }
        if end < last {
            self.bounds.set((first, end));
            self.notify
                .row_removed((end - first) as usize, (last - end) as usize);
            last = end;
        }
        if start < first {
            self.bounds.set((start, last));
            self.notify.row_added(0, (first - start) as usize);
            first = start;
        }
        if end > last {
            self.bounds.set((first, end));
            self.notify
                .row_added((last - first) as usize, (end - last) as usize);
        }
    }
}

impl Model for VisibleRows {
    type Data = i32;

    fn row_count(&self) -> usize {
        let (start, end) = self.bounds.get();
        (end - start) as usize
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        (row < self.row_count()).then(|| self.bounds.get().0 + row as i32)
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// Stable across processes and Rust releases. Only the exact playlist ID participates.
fn cover_seed(id: &str) -> i32 {
    use ring::digest::{SHA256, digest};
    i32::from(digest(&SHA256, id.as_bytes()).as_ref()[0])
}

// Folders use shorter rows. Painting, focus reveal, drag insertion and
// keyboard moves must all agree on the same row and subtree boundaries.
fn rail_slots(rows: ModelRc<RailPlaylist>, compact: bool) -> ModelRc<RailSlot> {
    let mut slots: Vec<RailSlot> = Vec::with_capacity(rows.row_count());
    let mut ancestors: Vec<usize> = Vec::new();
    let mut top = 0.;
    for (index, row) in rows.iter().enumerate() {
        while ancestors.len() > row.depth as usize {
            slots[ancestors.pop().unwrap()].last = index as i32 - 1;
        }
        let owner = ancestors.last().map_or(-1, |i| *i as i32);
        if row.folder {
            ancestors.push(index);
        }
        let pitch = if compact {
            36.
        } else if row.folder {
            44.
        } else {
            51.
        };
        slots.push(RailSlot {
            top,
            pitch,
            last: index as i32,
            owner,
        });
        top += pitch;
    }
    for index in ancestors {
        slots[index].last = slots.len() as i32 - 1;
    }
    ModelRc::new(slint::VecModel::from(slots))
}

// Offer each insertion gap once. Closing a group adds an independent stop
// after its last child, then another at the enclosing level. The lifted
// subtree contributes only the starting cursor, never a drop destination.
fn rail_moves(rows: ModelRc<RailPlaylist>, slots: ModelRc<RailSlot>, source: i32) -> RailMoves {
    let Some(lifted) = slots.row_data(source as usize) else {
        return RailMoves::default();
    };
    let mut stops = vec![];
    let mut last = Vec::<i32>::new();
    let mut start = 0;
    let drop = |index, placement: &str| RailDrop {
        index,
        placement: placement.into(),
    };
    // Root and inside append. A same-parent move must instead name a gap.
    if lifted.owner >= 0 {
        stops.push(drop(-1, "root"));
    }
    for (i, row) in rows.iter().enumerate() {
        let i = i as i32;
        if i > source && i <= lifted.last {
            continue;
        }
        let depth = row.depth as usize;
        while last.len() > depth + 1 {
            let end = last.pop().unwrap();
            if end != source {
                stops.push(drop(end, "after"));
            }
        }
        if i == source {
            start = stops.len() as i32;
            stops.push(drop(source, ""));
        } else {
            if last.get(depth) != Some(&source) {
                stops.push(drop(i, "before"));
            }
            if row.folder && i != lifted.owner {
                stops.push(drop(i, "inside"));
            }
        }
        last.truncate(depth);
        last.push(i);
    }
    for i in last.into_iter().rev() {
        if i != source {
            stops.push(drop(i, "after"));
        }
    }
    RailMoves {
        start,
        stops: ModelRc::new(slint::VecModel::from(stops)),
    }
}

fn hit_row(slots: ModelRc<RailSlot>, y: f32) -> i32 {
    let (mut lo, mut hi) = (0, slots.row_count());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if slots.row_data(mid).is_some_and(|s| s.top <= y) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo as i32 - 1
}

// Find is a projection, never a new playlist. Keep the original occurrence
// indices for playback, context menus, links and reordering, even for repeats.
fn playlist_matches(rows: ModelRc<crate::BrowseRow>, query: slint::SharedString) -> ModelRc<i32> {
    let query = query.trim().to_lowercase();
    let matches = |s: &str| s.to_lowercase().contains(&query);
    let positions = rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| {
            (matches(&row.title)
                || matches(&row.subtitle)
                || matches(&row.album_name)
                || row.credits.iter().any(|artist| matches(&artist.name)))
            .then_some(i as i32)
        })
        .collect::<Vec<_>>();
    ModelRc::new(slint::VecModel::from(positions))
}

fn playlist_management(
    actions: crate::PlaylistActions,
    order: bool,
) -> ModelRc<slint::SharedString> {
    let commands = [
        (actions.rename, "rename"),
        (actions.rules, "rules"),
        (order, "order"),
        (actions.remove_action == "delete", "delete"),
    ]
    .into_iter()
    .filter_map(|(allowed, name)| allowed.then(|| name.into()))
    .collect::<Vec<_>>();
    ModelRc::new(slint::VecModel::from(commands))
}

pub(crate) fn install(ui: &AppWindow) {
    ui.on_find_playlist_rows(playlist_matches);
    ui.on_playlist_management(playlist_management);
    ui.on_match_position(|indices, source| {
        indices
            .iter()
            .position(|i| i == source)
            .map_or(-1, |i| i as i32)
    });
    let geometry = ui.global::<RailGeometry>();
    geometry.on_layout(rail_slots);
    geometry.on_hit_row(hit_row);
    geometry.on_moves(rail_moves);
    let art = ui.global::<PlaylistArt>();
    art.on_seed(|id| cover_seed(&id));
    art.on_lookup(|images, id| images.iter().find(|item| item.id == id).unwrap_or_default());
    let rows = Rc::new(VisibleRows::default());
    ui.set_visible_playlist_indices(ModelRc::from(rows.clone()));
    ui.on_playlist_viewport_changed(move |start, end| rows.show(start, end));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_keeps_occurrences_in_order_and_matches_credits_and_albums() {
        let song = crate::BrowseRow {
            title: "One".into(),
            album_name: "Debut".into(),
            credits: ModelRc::new(slint::VecModel::from(vec![crate::ArtistCredit {
                name: "Björk".into(),
                ..Default::default()
            }])),
            ..Default::default()
        };
        let rows = ModelRc::new(slint::VecModel::from(vec![
            song.clone(),
            Default::default(),
            song,
        ]));
        for query in ["one", " BJÖRK ", "deb"] {
            assert_eq!(
                playlist_matches(rows.clone(), query.into())
                    .iter()
                    .collect::<Vec<_>>(),
                [0, 2]
            );
        }
        assert_eq!(playlist_matches(rows, "other".into()).row_count(), 0);
    }

    #[test]
    fn keyboard_placement_never_offers_append_to_the_current_parent() {
        for nested in [false, true] {
            let mut rows = vec![RailPlaylist::default(); 3];
            if nested {
                rows[0].folder = true;
                rows[1].depth = 1;
                rows[2].depth = 1;
            }
            let rows = ModelRc::new(slint::VecModel::from(rows));
            let slots = rail_slots(rows.clone(), false);
            let moves = rail_moves(rows, slots, 1);
            let targets: Vec<_> = moves
                .stops
                .iter()
                .map(|s| (s.index, s.placement.to_string()))
                .collect();
            // Home for a root sibling, or Up for the first child, goes before A.
            assert_eq!(moves.start, if nested { 2 } else { 1 });
            assert_eq!(targets[moves.start as usize - 1], (0, "before".into()));
            assert_eq!(targets.contains(&(-1, "root".into())), nested);
            assert!(!targets.contains(&(0, "inside".into())));
            assert!(targets.contains(&(2, "after".into())));
        }
    }

    #[test]
    fn keyboard_placement_skips_lifted_descendants_and_ends_after_the_root_folder() {
        let rows = ModelRc::new(slint::VecModel::from(
            [(0, true), (1, false), (0, true), (1, true), (2, false)]
                .map(|(depth, folder)| RailPlaylist {
                    depth,
                    folder,
                    ..Default::default()
                })
                .to_vec(),
        ));
        let slots = rail_slots(rows.clone(), false);
        assert_eq!(hit_row(slots.clone(), 44.), 1);
        let moves = rail_moves(rows, slots, 0);
        let targets: Vec<_> = moves
            .stops
            .iter()
            .map(|s| (s.index, s.placement.to_string()))
            .collect();
        assert_eq!(moves.start, 0);
        assert!(!targets.iter().any(|(i, _)| *i == 1));
        assert!(targets.contains(&(3, "inside".into())));
        assert_eq!(targets.last(), Some(&(2, "after".into())));
    }

    #[test]
    fn playlist_cover_seeds_are_stable() {
        assert_eq!(cover_seed("fixture-manual"), 188);
        assert_eq!(cover_seed("fixture-rules"), 149);
    }

    #[test]
    fn viewport_indices_are_absolute_through_overlapping_and_disjoint_moves() {
        let rows = VisibleRows::default();
        for (start, end) in [(0, 12), (8, 16), (2, 14), (6, 10), (1151, 1168), (0, 0)] {
            rows.show(start, end);
            assert!(rows.iter().eq(start..end));
            assert_eq!(rows.row_data(rows.row_count()), None);
        }
    }
}
