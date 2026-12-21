//! Queue presentation shared by the desktop and native fixtures.
use crate::{AppWindow, QueueRow, QueueSections, ReorderRow};
use slint::{Model, ModelRc, SharedString, VecModel};

pub(crate) fn install(ui: &AppWindow) {
    // The Slint binding depends only on the queue model, which the engine
    // replaces only when the snapshot changes.
    ui.on_queue_sections(sections);
    ui.on_queue_return_played(return_played);
    ui.on_without_queue(|actions| model(actions.iter().filter(|op| op != "queue").collect()));
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

fn sections(rows: ModelRc<QueueRow>) -> QueueSections {
    let mut current = None;
    let mut upcoming = Vec::new();
    let mut played = Vec::new();
    for row in rows.iter() {
        if row.current {
            current = Some(row);
        } else if row.upcoming {
            upcoming.push(row);
        } else {
            played.push(row);
        }
    }

    let mut order = Vec::with_capacity(rows.row_count());
    let mut moves = Vec::with_capacity(upcoming.len());
    for (group, heading, reorderable) in [
        (current.as_slice(), "NOW PLAYING", false),
        (upcoming.as_slice(), "UP NEXT", true),
        (played.as_slice(), "PLAYED", false),
    ] {
        for (index, row) in group.iter().enumerate() {
            let mut item = ReorderRow {
                key: row.key.clone(),
                track_id: row.track_id.clone(),
                title: row.title.clone(),
                // Both playback sources already apply credits::artist_subtitle.
                subtitle: row.subtitle.clone(),
                reorderable,
                section: SharedString::default(),
            };
            if reorderable {
                moves.push(item.clone());
            }
            if index == 0 {
                item.section = heading.into();
            }
            order.push(item);
        }
    }
    QueueSections {
        current: current.unwrap_or_default(),
        upcoming: model(upcoming),
        played: model(played),
        order: model(order),
        moves: model(moves),
    }
}

fn return_played(
    rows: ModelRc<QueueRow>,
    key: SharedString,
    track: SharedString,
    album: SharedString,
) -> bool {
    rows.iter().any(|row| {
        !row.current
            && !row.upcoming
            && row.key == key
            && row.track_id == track
            && row.album_id == album
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn occurrence(key: &str, current: bool, upcoming: bool) -> QueueRow {
        QueueRow {
            key: key.into(),
            track_id: "recording".into(),
            album_id: "album".into(),
            title: "Song".into(),
            subtitle: "Artist, Guest".into(),
            current,
            upcoming,
            ..Default::default()
        }
    }

    #[test]
    fn repeated_recordings_keep_occurrence_order_and_only_upcoming_can_move() {
        let view = sections(model(vec![
            occurrence("p1", false, false),
            occurrence("u1", false, true),
            occurrence("now", true, true),
            occurrence("p2", false, false),
            occurrence("u2", false, true),
        ]));
        assert_eq!(view.current.key, "now");
        let keys =
            |rows: &ModelRc<QueueRow>| rows.iter().map(|r| r.key.to_string()).collect::<Vec<_>>();
        assert_eq!(keys(&view.upcoming), ["u1", "u2"]);
        assert_eq!(keys(&view.played), ["p1", "p2"]);
        let order: Vec<_> = view.order.iter().collect();
        assert_eq!(
            order
                .iter()
                .map(|r| (r.key.as_str(), r.section.as_str(), r.reorderable))
                .collect::<Vec<_>>(),
            [
                ("now", "NOW PLAYING", false),
                ("u1", "UP NEXT", true),
                ("u2", "", true),
                ("p1", "PLAYED", false),
                ("p2", "", false),
            ]
        );
        assert!(
            order
                .iter()
                .all(|r| r.track_id == "recording" && r.subtitle == "Artist, Guest")
        );
        assert_eq!(
            view.moves
                .iter()
                .map(|r| r.key.to_string())
                .collect::<Vec<_>>(),
            ["u1", "u2"]
        );
        assert!(
            view.moves
                .iter()
                .all(|r| r.section.is_empty() && r.reorderable && r.track_id == "recording")
        );
    }

    #[test]
    fn absent_current_does_not_add_a_placeholder_to_order() {
        let view = sections(model(vec![occurrence("past", false, false)]));
        assert!(!view.current.current);
        assert!(view.current.key.is_empty());
        assert_eq!(view.order.row_count(), 1);
        assert_eq!(view.order.row_data(0).unwrap().section, "PLAYED");
        assert_eq!(view.moves.row_count(), 0);
    }

    #[test]
    fn album_back_requires_the_same_played_occurrence() {
        let rows = model(vec![
            occurrence("past", false, false),
            occurrence("now", true, false),
            occurrence("next", false, true),
        ]);
        let played = |key: &str, track: &str, album: &str| {
            return_played(rows.clone(), key.into(), track.into(), album.into())
        };
        assert!(played("past", "recording", "album"));
        assert!(!played("past", "other", "album"));
        assert!(!played("past", "recording", "other"));
        for key in ["now", "next", "gone"] {
            assert!(!played(key, "recording", "album"));
        }
    }
}
