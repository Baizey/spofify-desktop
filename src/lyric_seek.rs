use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{AppWindow, LyricCueLayout, LyricSeekScale, TimedLyricLine};

pub(crate) fn install(ui: &AppWindow) {
    let scale = ui.global::<LyricSeekScale>();
    scale.on_layout_cues(layout_cues);
    scale.on_nearest_cue(nearest_cue);
    scale.on_seekable_cues(seekable_cues);
    scale.on_cue_ordinal(cue_ordinal);
    ui.on_step_lyric_seek(step_lyric_seek);
}

pub(crate) fn seekable_line(line: &TimedLyricLine, before_ms: i32) -> bool {
    line.sung && (0..before_ms).contains(&line.start_ms)
}

fn step_lyric_seek(lines: ModelRc<TimedLyricLine>, before_ms: i32, index: i32, down: bool) -> i32 {
    let count = lines.row_count() as i32;
    let eligible = |i: &i32| {
        lines
            .row_data(*i as usize)
            .is_some_and(|line| seekable_line(&line, before_ms))
    };
    if down {
        (index + 1..count).find(eligible)
    } else {
        (0..if index < 0 { count } else { index })
            .rev()
            .find(eligible)
    }
    .unwrap_or(-1)
}

fn seekable_cues(cues: ModelRc<TimedLyricLine>, cutoff: i32) -> ModelRc<i32> {
    ModelRc::new(VecModel::from(
        cues.iter()
            .enumerate()
            .filter(|(_, cue)| seekable_line(cue, cutoff))
            .map(|(index, _)| index as i32)
            .collect::<Vec<_>>(),
    ))
}

fn cue_ordinal(indices: ModelRc<i32>, cue: i32) -> i32 {
    // Upper-bound search: during a gap or nonseekable outro report the
    // previous playable stop, never an ordinal for an inert cue.
    let (mut lo, mut hi) = (0, indices.row_count());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if indices.row_data(mid).is_some_and(|index| index <= cue) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    (lo as i32).max(1)
}

fn layout_cues(
    cues: ModelRc<TimedLyricLine>,
    line_height: f32,
    row_padding: f32,
) -> ModelRc<LyricCueLayout> {
    let mut top = 0.0;
    ModelRc::new(VecModel::from(
        cues.iter()
            .map(|cue| {
                // No soft wrapping in the Desktop reader: preserve authored breaks,
                // and use the exact same line slots for the words and seek geometry.
                let lines: Vec<_> = cue
                    .text
                    .split(['\n', '\u{2028}', '\u{2029}'])
                    .map(Into::into)
                    .collect();
                let height = lines.len() as f32 * line_height + 2.0 * row_padding;
                let center = top + height / 2.0;
                top += height;
                LyricCueLayout {
                    lines: ModelRc::new(VecModel::from(lines)),
                    center,
                    height,
                }
            })
            .collect::<Vec<_>>(),
    ))
}

fn nearest_cue(
    cues: ModelRc<TimedLyricLine>,
    rows: ModelRc<LyricCueLayout>,
    before_ms: i32,
    y: f32,
) -> i32 {
    cues.iter()
        .zip(rows.iter())
        .enumerate()
        .filter(|(_, (cue, _))| seekable_line(cue, before_ms))
        .map(|(index, (_, row))| (index, (row.center - y).abs()))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map_or(-1, |(index, _)| index as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cue_geometry_includes_all_hard_lines_and_snaps_by_position_not_time() {
        let cues = ModelRc::new(VecModel::from(
            ["First\nline", "", "Another", "Last\u{2028}cue\n"]
                .into_iter()
                .zip([120, 400, 440, 60_000])
                .map(|(text, start_ms)| TimedLyricLine {
                    text: text.into(),
                    start_ms,
                    sung: !text.is_empty(),
                })
                .collect::<Vec<_>>(),
        ));
        let rows = layout_cues(cues.clone(), 20.0, 5.0);
        assert_eq!(
            rows.iter().map(|r| r.height).collect::<Vec<_>>(),
            [50., 30., 30., 70.]
        );
        assert_eq!(
            rows.iter().map(|r| r.center).collect::<Vec<_>>(),
            [25., 65., 95., 145.]
        );
        let nearest = |before, y| nearest_cue(cues.clone(), rows.clone(), before, y);
        assert_eq!(nearest(70_000, 25.), 0);
        assert_eq!(nearest(70_000, 60.), 0); // Tie goes to the earlier cue.
        assert_eq!(nearest(70_000, 65.), 2); // Blank has no seek target.
        assert_eq!(nearest(70_000, 145.), 3);
        assert_eq!(nearest(60_000, 145.), 2); // Cutoff is exclusive.
        assert_eq!(nearest(120, 25.), -1);
        let indices = seekable_cues(cues, 70_000);
        assert_eq!(indices.iter().collect::<Vec<_>>(), [0, 2, 3]);
        assert_eq!(cue_ordinal(indices.clone(), 1), 1);
        assert_eq!(cue_ordinal(indices.clone(), 2), 2);
        assert_eq!(cue_ordinal(indices, 3), 3);
    }
}
