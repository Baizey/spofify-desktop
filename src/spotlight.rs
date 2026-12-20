//! Geometry for the continuous catalog surface. Only the opening Search response
//! is curated: cursor appends must never insert above a visible or focused row.
use crate::{
    AppWindow, BrowseRow, SpotlightHeading, SpotlightLayout, SpotlightSlot, SpotlightSpec,
    SpotlightViewport,
};
use slint::{Model, ModelRc, VecModel};

pub(crate) fn install(ui: &AppWindow) {
    ui.on_spotlight_layout(layout);
    ui.on_spotlight_viewport(viewport);
}

// Slots are in reading order. At a shared top edge, anchor the first tile
// or the track beside the feature, not the last tile in that grid row.
fn viewport(slots: ModelRc<SpotlightSlot>, top: f32, height: f32) -> SpotlightViewport {
    let bound = |y| {
        let (mut low, mut high) = (0, slots.row_count());
        while low < high {
            let mid = low + (high - low) / 2;
            if slots.row_data(mid).is_some_and(|s| s.top <= y) {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low
    };
    let mut at = bound(top);
    let end = bound(top + height);
    while at > 0 {
        at -= 1;
        if let Some(slot) = slots.row_data(at)
            && slot.anchor
        {
            return SpotlightViewport {
                first: at as i32,
                end: end as i32,
                source: slot.source,
                top: slot.top,
            };
        }
    }
    SpotlightViewport {
        source: -1,
        end: end as i32,
        ..Default::default()
    }
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

struct Flow {
    width: f32,
    face: f32,
    gap: f32,
    y: f32,
    number: i32,
    slots: Vec<SpotlightSlot>,
    headings: Vec<SpotlightHeading>,
}

impl Flow {
    fn heading(&mut self, title: &str, action: &str, left: f32, width: f32) {
        self.headings.push(SpotlightHeading {
            title: title.into(),
            action: action.into(),
            left,
            top: self.y,
            width,
        });
    }

    fn section(&mut self, title: &str, action: &str) {
        self.heading(title, action, 0., self.width);
        self.y += 48.;
    }

    fn line(&mut self, source: i32, track: bool, left: f32) {
        self.number += i32::from(track);
        let height = if track { self.face } else { self.face + 1. };
        self.slots.push(SpotlightSlot {
            source,
            left,
            top: self.y,
            width: self.width - left,
            height,
            number: if track { self.number } else { 0 },
            anchor: true,
            ..Default::default()
        });
        self.y += height + self.gap;
    }

    fn columns(&self) -> usize {
        ((self.width + 16.) / 170.).floor().max(2.) as usize
    }

    fn grid(&mut self, sources: &[i32]) {
        let cols = self.columns();
        let gap = if self.width < 460. { 10. } else { 16. };
        let width = ((self.width + gap) / cols as f32 - gap).floor().min(220.);
        let height = width + 58.;
        for row in sources.chunks(cols) {
            for (column, &source) in row.iter().enumerate() {
                self.slots.push(SpotlightSlot {
                    source,
                    tile: true,
                    left: column as f32 * (width + gap),
                    top: self.y,
                    width,
                    height,
                    anchor: column == 0,
                    ..Default::default()
                });
            }
            self.y += height + 10.;
        }
    }

    fn search(&mut self, rows: &impl Model<Data = BrowseRow>, initial: i32, count: i32) {
        let is = |i: i32, kind: &str| {
            rows.row_data(i as usize)
                .is_some_and(|row| row.kind == kind)
        };
        let group = |kind: &str, max| {
            (1..initial)
                .filter(|&i| is(i, kind))
                .take(max)
                .collect::<Vec<_>>()
        };
        let tracks = group("track", 4);
        let albums = group("album", self.columns());
        let artists = group("artist", self.columns());
        let beside = self.width >= 620. && tracks.len() == 4;
        let card = if beside {
            (self.width * 0.345).clamp(220., 348.)
        } else {
            self.width
        };
        let height = if beside {
            4. * self.face + 3. * self.gap
        } else {
            136.
        };
        self.heading("Top result", "", 0., card);
        self.slots.push(SpotlightSlot {
            source: 0,
            featured: true,
            top: self.y + 48.,
            width: card,
            height,
            anchor: !beside,
            ..Default::default()
        });
        let left = if beside {
            card + 20.
        } else {
            self.y += 48. + height + 6.;
            0.
        };
        if !tracks.is_empty() {
            self.heading("Tracks", "track", left, self.width - left);
            self.y += 48.;
            for &i in &tracks {
                self.line(i, true, left);
            }
        }
        for (title, kind, indices) in [
            ("Albums", "album", &albums),
            ("Artists", "artist", &artists),
        ] {
            if !indices.is_empty() {
                self.section(title, kind);
                self.grid(indices);
            }
        }
        let mut tail = (1..count)
            .filter(|i| !tracks.contains(i) && !albums.contains(i) && !artists.contains(i))
            .peekable();
        if !tracks.is_empty() && tail.peek().is_some_and(|&i| is(i, "track")) {
            self.section("More tracks", "");
            while let Some(i) = tail.next_if(|&i| is(i, "track")) {
                self.line(i, true, 0.);
            }
        }
        if tail.peek().is_some() {
            self.section("More results", "");
        }
        for i in tail {
            self.line(i, is(i, "track"), 0.);
        }
    }
}

fn layout(spec: SpotlightSpec, rows: ModelRc<BrowseRow>) -> SpotlightLayout {
    let count = spec.count.min(rows.row_count() as i32);
    if count <= 0 || spec.width <= 0. {
        return SpotlightLayout::default();
    }
    let mut flow = Flow {
        width: spec.width,
        face: spec.face,
        gap: spec.gap,
        y: 0.,
        number: 0,
        slots: Vec::new(),
        headings: Vec::new(),
    };
    match spec.page.as_str() {
        "artist" => {
            let plays = spec.plays.clamp(0, count);
            if plays > 0 {
                flow.section("Your plays", "");
                for i in 0..plays {
                    flow.line(i, true, 0.);
                }
            }
            if plays < count {
                flow.section("Discography", "");
                flow.grid(&(plays..count).collect::<Vec<_>>());
            }
        }
        "search" if spec.filter.is_empty() => flow.search(&rows, spec.initial.min(count), count),
        "search" if spec.filter != "track" => {
            flow.section(
                if spec.filter == "artist" {
                    "Artists"
                } else {
                    "Albums"
                },
                "",
            );
            flow.grid(&(0..count).collect::<Vec<_>>());
        }
        _ => {
            flow.section("Tracks", "");
            for i in 0..count {
                flow.line(i, true, 0.);
            }
        }
    }
    SpotlightLayout {
        height: flow.y,
        headings: model(flow.headings),
        sources: model(flow.slots.iter().map(|s| s.source).collect()),
        slots: model(flow.slots),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_groups_preserve_occurrences_and_never_reshuffle_on_append() {
        let rows = model(
            (0..55)
                .map(|i| BrowseRow {
                    kind: match i % 7 {
                        0 => "artist",
                        2 => "album",
                        _ => "track",
                    }
                    .into(),
                    ..Default::default()
                })
                .collect(),
        );
        for width in [288., 680., 1230.] {
            let view = |count| {
                layout(
                    SpotlightSpec {
                        page: "search".into(),
                        count,
                        initial: 13,
                        width,
                        face: 55.,
                        gap: 4.,
                        ..Default::default()
                    },
                    rows.clone(),
                )
            };
            let first = view(13);
            let all = view(55);
            assert!(first.slots.iter().eq(all.slots.iter().take(13)));
            let grid = all.slots.row_data(5).unwrap();
            let visible = viewport(all.slots.clone(), grid.top + 10., 500.);
            assert_eq!(visible.first, 5);
            assert_eq!(visible.source, grid.source);
            assert!(visible.end > visible.first);
            assert_eq!(viewport(all.slots.clone(), -80., 500.).source, -1);
            assert_eq!(
                all.sources.iter().take(5).collect::<Vec<_>>(),
                [0, 1, 3, 4, 5]
            );
            let mut ids = all.sources.iter().collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, (0..55).collect::<Vec<_>>());
            assert!(
                all.slots
                    .iter()
                    .all(|s| s.left + s.width <= width && s.top + s.height <= all.height)
            );
        }
    }

    #[test]
    fn discography_always_starts_after_the_full_personal_ranking() {
        let rows = model(vec![BrowseRow::default(); 13]);
        let view = layout(
            SpotlightSpec {
                page: "artist".into(),
                count: 13,
                plays: 5,
                width: 680.,
                face: 55.,
                gap: 4.,
                ..Default::default()
            },
            rows,
        );
        assert!(view.sources.iter().eq(0..13));
        assert!(view.slots.iter().take(5).all(|s| s.number == s.source + 1));
        assert!(view.slots.iter().skip(5).all(|s| s.tile && s.number == 0));
    }
}
