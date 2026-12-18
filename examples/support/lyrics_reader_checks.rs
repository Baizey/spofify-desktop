//! Focused checks on the real AppWindow, without accounts, network, or audio.
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};

use image::{Rgba, RgbaImage};
use slint::{
    ComponentHandle, LogicalPosition, Model, ModelRc, Timer, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};

use crate::{AppWindow, TimedLyricLine, click, delivery, frame, save_png, select};

const MINT: Rgba<u8> = Rgba([102, 227, 180, 255]);
const GOLD: Rgba<u8> = Rgba([223, 189, 120, 255]);
const HOVER: Rgba<u8> = Rgba([41, 48, 50, 255]);
const TRACK: Rgba<u8> = Rgba([77, 85, 92, 255]);
const MUTED: Rgba<u8> = Rgba([180, 189, 203, 255]);
const RAIL_X: u32 = 302;

fn key(ui: &AppWindow, text: slint::SharedString, pressed: bool) {
    ui.window().dispatch_event(if pressed {
        WindowEvent::KeyPressed { text }
    } else {
        WindowEvent::KeyReleased { text }
    });
}

fn press(ui: &AppWindow, text: impl Into<slint::SharedString>) {
    let text = text.into();
    key(ui, text.clone(), true);
    key(ui, text, false);
}

fn move_pointer(ui: &AppWindow, position: LogicalPosition) {
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
}

fn wheel(ui: &AppWindow, position: LogicalPosition, delta_y: f32) {
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position,
        delta_x: 0.,
        delta_y,
    });
}

fn button(ui: &AppWindow, position: LogicalPosition, pressed: bool) {
    ui.window().dispatch_event(if pressed {
        WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        }
    } else {
        WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        }
    });
}

fn region_has(
    image: &RgbaImage,
    xs: std::ops::Range<u32>,
    ys: std::ops::Range<u32>,
    ink: Rgba<u8>,
) -> bool {
    ys.into_iter()
        .any(|y| xs.clone().any(|x| image[(x, y)] == ink))
}

// The track alone is only four pixels wide. Sampling the shoulders finds
// the single thumb, not the played segment running up to its center.
fn thumb_y(image: &RgbaImage, rail_x: u32, ys: std::ops::Range<u32>, color: Rgba<u8>) -> u32 {
    let rows: Vec<_> = ys
        .filter(|&y| image[(rail_x - 3, y)] == color && image[(rail_x + 3, y)] == color)
        .collect();
    assert!(
        (4..=12).contains(&rows.len()),
        "expected one round thumb, got {rows:?}"
    );
    (rows[0] + rows.last().unwrap()) / 2
}

pub(super) fn run(
    ui: &AppWindow,
    output: PathBuf,
    narrow: bool,
    finish: impl FnOnce(RgbaImage) + 'static,
) {
    ui.set_room_token("fixture-room".into());
    ui.set_media_track_token("visit-1".into());
    ui.set_lyrics_snapshot("snapshot-1".into());
    ui.set_lyric_seek_before_ms(248_000);
    let seeks = Rc::new(RefCell::new(Vec::new()));
    let observed = seeks.clone();
    ui.on_seek_lyric(move |index, room, snapshot| {
        observed.borrow_mut().push((index, room, snapshot))
    });

    let save = move |name: &str, png: &RgbaImage| {
        let stem = output.file_stem().unwrap().to_string_lossy();
        save_png(&output.with_file_name(format!("{stem}-{name}.png")), png);
    };
    if narrow {
        let mut lyrics: Vec<_> = ui.get_lyrics_lines().iter().collect();
        lyrics[10].text = format!("{}\nAnd keep a light for me.", lyrics[10].text).into();
        ui.set_lyrics_lines(ModelRc::new(VecModel::from(lyrics)));
        click(ui, 266., 317.);
        let weak = ui.as_weak();
        Timer::single_shot(Duration::from_millis(60), move || {
            let ui = weak.unwrap();
            // Select the overflowing authored cue without activating it. This
            // also exercises the reveal path in a short inner viewport.
            for _ in 0..9 {
                press(&ui, Key::DownArrow);
            }
            ui.set_elapsed(33.);
            let start = frame(&ui);
            save("long-start", &start);
            let rail_x = (192..230)
                .find(|&x| region_has(&start, x..x + 1, 120..280, GOLD))
                .expect("long current cue was not revealed");
            let rail_x = rail_x + 4; // left edge of the focused thumb to center
            let center_y = thumb_y(&start, rail_x, 120..280, GOLD);
            for _ in 0..60 {
                press(&ui, Key::RightArrow);
            }
            let end = frame(&ui);
            save("long-end", &end);
            assert_ne!(start, end, "long line did not pan at minimum width");
            for y in center_y - 8..center_y + 12 {
                for x in rail_x - 8..rail_x + 8 {
                    assert_eq!(start[(x, y)], end[(x, y)], "pan moved the seek lane");
                }
            }
            assert!(
                seeks.borrow().is_empty(),
                "selecting and panning changed playback"
            );
            press(&ui, Key::Return);
            assert_eq!(
                seeks.borrow()[0].0,
                10,
                "keyboard selection lost the long cue after panning"
            );
            seeks.borrow_mut().clear();
            let verse = LogicalPosition::new(285., center_y as f32 + 3.);
            move_pointer(&ui, verse);
            button(&ui, verse, true);
            // The source row and reader can both fit. Go past the source and
            // album to the artist so the reader must scroll back on refocus,
            // without sending a wheel or move event to the mouse grabber.
            const TABS_TO_ARTIST: usize = 3;
            key(&ui, Key::Shift.into(), true);
            for _ in 0..TABS_TO_ARTIST {
                press(&ui, Key::Tab);
            }
            key(&ui, Key::Shift.into(), false);
            let shifted = frame(&ui);
            save("outer-shifted", &shifted);
            assert!(
                !region_has(
                    &shifted,
                    rail_x - 4..rail_x + 5,
                    center_y - 4..center_y + 12,
                    GOLD
                ),
                "revealing the artist link did not scroll the outer deck"
            );
            let weak = ui.as_weak();
            Timer::single_shot(Duration::from_millis(60), move || {
                let ui = weak.unwrap();
                for _ in 0..TABS_TO_ARTIST {
                    press(&ui, Key::Tab);
                }
                let restored = frame(&ui);
                assert_eq!(
                    thumb_y(&restored, rail_x, 120..280, GOLD),
                    center_y,
                    "outer scroll did not restore the hit geometry"
                );
                button(&ui, verse, false);
                assert!(
                    seeks.borrow().is_empty(),
                    "outer scrolling retained the held lyric press"
                );
                click(&ui, verse.x, verse.y);
                assert_eq!(
                    seeks.borrow()[0].0,
                    10,
                    "restored lyric was not still a valid pointer target"
                );
                println!(
                    "PASS outer scroll away and back cancels an otherwise valid held lyric click"
                );
                finish(start);
            });
        });
        return;
    }

    let credits = Rc::new(RefCell::new(Vec::new()));
    let observed = credits.clone();
    ui.on_page_action(move |kind, id| observed.borrow_mut().push((kind, id)));
    click(ui, 520., 175.);
    click(ui, 490., 208.);
    click(ui, 710., 208.);
    assert_eq!(
        &*credits.borrow(),
        &[
            ("artist".into(), "lantern-house-artist".into()),
            ("album".into(), "lantern-house-album".into()),
            ("context-playlist".into(), "lantern-house-playlist".into())
        ]
    );
    let first = LogicalPosition::new(416., 320.);
    let second = LogicalPosition::new(416., 354.);
    let away = LogicalPosition::new(1240., 320.);
    // Exercise existing guards independently of the appearance assertions.
    move_pointer(ui, first);
    button(ui, first, true);
    ui.set_media_track_token("visit-2".into());
    button(ui, first, false);
    button(ui, first, true);
    ui.set_now_track_id("replacement".into());
    ui.set_lyrics_track_id("replacement".into());
    ui.set_lyrics_snapshot("snapshot-2".into());
    button(ui, first, false);
    button(ui, first, true);
    move_pointer(ui, away);
    move_pointer(ui, first);
    button(ui, first, false);
    assert!(
        seeks.borrow().is_empty(),
        "a stale or cancelled press sought playback"
    );
    click(ui, first.x, first.y);
    assert_eq!(
        &*seeks.borrow(),
        &[(0, "fixture-room".into(), "snapshot-2".into())]
    );
    seeks.borrow_mut().clear();
    move_pointer(ui, first);
    button(ui, first, true);
    ui.set_lyric_seek_before_ms(247_000); // The first row is still valid, with unchanged bounds.
    button(ui, first, false);
    assert!(
        seeks.borrow().is_empty(),
        "positive cutoff change retained a held pointer seek"
    );
    button(ui, first, true);
    let mut lyrics: Vec<_> = ui.get_lyrics_lines().iter().collect();
    lyrics[0].text = "At the corner where the next night bus turns".into();
    ui.set_lyrics_snapshot("snapshot-3".into());
    ui.set_lyrics_lines(ModelRc::new(VecModel::from(lyrics)));
    button(ui, first, false);
    assert!(
        seeks.borrow().is_empty(),
        "same-track lyric model replacement retained an old press"
    );
    click(ui, first.x, first.y);
    assert_eq!(
        &*seeks.borrow(),
        &[(0, "fixture-room".into(), "snapshot-3".into())]
    );
    seeks.borrow_mut().clear();
    println!(
        "PASS lyric clicks: fresh release only; drag, previous occurrence, and track switch rejected"
    );

    let active = frame(ui);
    let pitch = 36;
    let first_y = 319;
    let rail_x = RAIL_X;
    assert!(thumb_y(&active, rail_x, 306..980, MINT).abs_diff(first_y + pitch) <= 1);
    assert_eq!(
        active[(rail_x, first_y + 12)],
        MINT,
        "played fill must start at the first row"
    );
    assert_eq!(
        active[(rail_x, first_y + 4 * pitch)],
        TRACK,
        "muted track must remain continuous through a blank cue"
    );
    assert_eq!(
        active[(rail_x + 4, first_y + 4 * pitch)],
        active[(rail_x + 8, first_y + 4 * pitch)],
        "blank acquired a thumb"
    );
    move_pointer(
        ui,
        LogicalPosition::new(first.x, (first_y + 2 * pitch + 2) as f32),
    );
    let hovered = frame(ui);
    assert!(region_has(
        &hovered,
        1400..1500,
        first_y + 2 * pitch..first_y + 2 * pitch + 6,
        HOVER
    ));
    assert!(region_has(
        &hovered,
        rail_x - 4..rail_x + 5,
        first_y + pitch - 5..first_y + pitch + 6,
        MINT
    ));
    assert!(
        !region_has(&hovered, 280..1570, first_y..first_y + 4 * pitch, GOLD),
        "hover painted keyboard focus"
    );
    save("hover-active", &hovered);
    move_pointer(ui, first);
    button(ui, first, true);
    wheel(ui, first, -160.);
    button(ui, first, false);
    assert!(seeks.borrow().is_empty(), "scroll did not cancel the press");

    // A real drag previews the nearest row center and commits exactly once.
    click(ui, 1382., 1121.);
    press(ui, Key::Home);
    let rail = |y| LogicalPosition::new(rail_x as f32, y as f32);
    let from = rail(first_y + pitch);
    let to = rail(first_y + 2 * pitch);
    move_pointer(ui, from);
    button(ui, from, true);
    move_pointer(ui, to);
    assert!(
        seeks.borrow().is_empty(),
        "the rail sought before releasing"
    );
    let preview = frame(ui);
    assert!(thumb_y(&preview, rail_x, 306..980, GOLD).abs_diff(first_y + 2 * pitch) <= 1);
    save("drag-preview", &preview);
    button(ui, to, false);
    assert_eq!(
        &*seeks.borrow(),
        &[(2, "fixture-room".into(), "snapshot-3".into())]
    );
    seeks.borrow_mut().clear();
    button(ui, to, true);
    ui.set_media_track_token("visit-rail".into());
    button(ui, to, false);
    assert!(
        seeks.borrow().is_empty(),
        "the rail accepted a stale occurrence"
    );
    click(ui, 1382., 1121.);
    let weak = ui.as_weak();
    Timer::single_shot(Duration::from_millis(60), move || {
        let ui = weak.unwrap();
        press(&ui, Key::Home);
        press(&ui, Key::DownArrow);
        let focused = frame(&ui);
        assert!(thumb_y(&focused, rail_x, 306..980, GOLD).abs_diff(first_y) <= 1);
        assert!(
            !region_has(&focused, 285..400, 250..300, GOLD),
            "seek focus painted a ring around the heading"
        );
        save("keyboard-focus", &focused);
        key(&ui, Key::Return.into(), true);
        ui.set_lyric_seek_before_ms(246_000); // Still eligible: no disabled-row side effect.
        key(&ui, Key::Return.into(), false);
        assert!(
            seeks.borrow().is_empty(),
            "positive cutoff change retained a held key seek"
        );
        key(&ui, Key::Return.into(), true);
        ui.set_lyric_seek_before_ms(2_999); // Row zero's authored time is 3000 ms.
        key(&ui, Key::Return.into(), false);
        assert!(
            seeks.borrow().is_empty(),
            "a newly ineligible row retained a held key seek"
        );
        ui.set_lyric_seek_before_ms(246_000);
        press(&ui, Key::Return);
        assert_eq!(
            &*seeks.borrow(),
            &[(0, "fixture-room".into(), "snapshot-3".into())]
        );
        seeks.borrow_mut().clear();
        key(&ui, Key::Return.into(), true);
        ui.set_media_track_token("visit-3".into());
        key(&ui, Key::Return.into(), false);
        assert!(
            seeks.borrow().is_empty(),
            "old occurrence retained its keyboard seek"
        );
        press(&ui, Key::DownArrow);
        press(&ui, Key::End);
        let scrolled = frame(&ui);
        assert!(
            !region_has(
                &scrolled,
                rail_x - 5..rail_x + 6,
                first_y..first_y + 2 * pitch,
                GOLD
            ),
            "seek thumb remained pinned vertically"
        );
        press(&ui, Key::Return);
        let elapsed = ui.get_elapsed();
        click(&ui, 1530., 270.); // Current line
        let returned = frame(&ui);
        assert!(
            thumb_y(&returned, rail_x, 306..980, GOLD).abs_diff(first_y + pitch) <= 1,
            "Current line did not return to the playing cue"
        );
        assert!(!region_has(&returned, 285..400, 250..300, GOLD));
        assert_eq!(ui.get_elapsed(), elapsed);
        assert!(
            seeks.borrow().is_empty(),
            "reading controls sought playback"
        );
        save("current-line", &returned);
        press(&ui, Key::Home);
        ui.set_lyric_seek_before_ms(0);
        move_pointer(&ui, second);
        assert!(!region_has(
            &frame(&ui),
            1400..1500,
            first_y..first_y + 3 * pitch,
            HOVER
        ));
        let read_only = frame(&ui);
        assert!(thumb_y(&read_only, rail_x, 306..980, MUTED).abs_diff(first_y + pitch) <= 1);
        save("read-only", &read_only);
        click(&ui, second.x, second.y);
        click(&ui, rail_x as f32, second.y);
        press(&ui, Key::DownArrow);
        press(&ui, Key::Return);
        assert!(
            seeks.borrow().is_empty(),
            "clock-only timed text remained seekable"
        );
        // Leave the read-only reader before replacing it with a seekable
        // fixture; the native focus target otherwise follows authorization.
        press(&ui, Key::Tab);
        frame(&ui);
        // Use very uneven times and mix hard breaks with an inert stanza
        // gap. The seek endpoints must be the full first/last row centers.
        ui.set_lyric_seek_before_ms(248_000);
        ui.set_lyrics_snapshot("endpoints".into());
        ui.set_lyrics_lines(ModelRc::new(VecModel::from(vec![
            TimedLyricLine {
                text: "First cue\nwith a second line".into(),
                start_ms: 3_000,
                sung: true,
            },
            TimedLyricLine {
                text: "".into(),
                start_ms: 10_000,
                sung: false,
            },
            TimedLyricLine {
                text: "Last cue\ncontinues\none more time".into(),
                start_ms: 200_000,
                sung: true,
            },
        ])));
        let first_center = first_y + 13;
        let last_center = first_y + 62 + 36 + 26;
        ui.set_elapsed(3.);
        let first_cue = frame(&ui);
        assert!(thumb_y(&first_cue, rail_x, 306..980, MINT).abs_diff(first_center) <= 1);
        assert_eq!(
            first_cue[(rail_x, first_center - 8)],
            first_cue[(rail_x + 8, first_center - 8)]
        );
        save("multiline-first", &first_cue);
        ui.set_elapsed(200.);
        let last_cue = frame(&ui);
        assert!(thumb_y(&last_cue, rail_x, 306..980, MINT).abs_diff(last_center) <= 1);
        assert_eq!(
            last_cue[(rail_x, last_center + 8)],
            last_cue[(rail_x + 8, last_center + 8)]
        );
        save("multiline-last", &last_cue);
        click(&ui, rail_x as f32, first_center as f32);
        click(&ui, rail_x as f32, last_center as f32);
        assert_eq!(
            seeks.borrow().iter().map(|seek| seek.0).collect::<Vec<_>>(),
            [0, 2]
        );
        seeks.borrow_mut().clear();
        for (index, label) in [(1, "plain"), (2, "missing")] {
            select(&ui, index);
            delivery(&ui, true);
            move_pointer(&ui, first);
            let shown = frame(&ui);
            assert!(!region_has(
                &shown,
                rail_x - 5..rail_x + 6,
                310..1030,
                TRACK
            ));
            assert!(!region_has(&shown, 1350..1550, 310..1030, HOVER));
            click(&ui, first.x, first.y);
            press(&ui, Key::Return);
            assert!(
                seeks.borrow().is_empty(),
                "{label} lyric reacted to click or Return"
            );
            save(label, &shown);
        }
        println!(
            "PASS keyboard release, scroll cancellation, and inert plain/missing/nonseekable lyrics"
        );
        finish(active);
    });
}
