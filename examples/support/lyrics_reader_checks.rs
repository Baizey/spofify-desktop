//! Focused checks on the real AppWindow, without accounts, network, or audio.
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};

use image::{Rgba, RgbaImage};
use slint::{
    ComponentHandle, LogicalPosition, Model, ModelRc, Timer, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};

use crate::{AppWindow, click, delivery, frame, save_png, select};

const MINT: Rgba<u8> = Rgba([102, 227, 180, 255]);
const GOLD: Rgba<u8> = Rgba([223, 189, 120, 255]);
const HOVER: Rgba<u8> = Rgba([41, 48, 50, 255]);
const MARKER: Rgba<u8> = Rgba([156, 169, 186, 255]);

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

fn first_marker(image: &RgbaImage) -> (u32, u32) {
    (310..330)
        .flat_map(|y| (315..370).map(move |x| (x, y)))
        .find(|&(x, y)| image[(x, y)] == MARKER)
        .expect("a sung row must have a marker in the visible timeline")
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
    ui.on_step_lyric_seek(|lines, before, chosen, down| {
        let count = lines.row_count() as i32;
        let valid = |&i: &i32| {
            lines
                .row_data(i as usize)
                .is_some_and(|line| line.sung && (0..before).contains(&line.start_ms))
        };
        if down {
            (chosen + 1..count).find(valid)
        } else {
            (0..if chosen < 0 { count } else { chosen })
                .rev()
                .find(valid)
        }
        .unwrap_or(-1)
    });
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
            let marker_y = (120..280)
                .find(|&y| start[(248, y)] == MINT)
                .expect("long current cue was not revealed");
            assert!(
                region_has(&start, 20..450, 120..280, GOLD),
                "keyboard selection was not revealed"
            );
            for _ in 0..60 {
                press(&ui, Key::RightArrow);
            }
            let end = frame(&ui);
            save("long-end", &end);
            assert_ne!(start, end, "long line did not pan at minimum width");
            for y in marker_y - 4..marker_y + 12 {
                for x in 191..255 {
                    assert_eq!(start[(x, y)], end[(x, y)], "pan moved the left timeline");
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
            let verse = LogicalPosition::new(285., marker_y as f32 + 3.);
            let reference = frame(&ui);
            move_pointer(&ui, verse);
            button(&ui, verse, true);
            // Shift-Tab reveals the linked playback source above the visible
            // deck without sending a wheel or move event to the mouse grabber.
            key(&ui, Key::Shift.into(), true);
            press(&ui, Key::Tab);
            key(&ui, Key::Shift.into(), false);
            let shifted = frame(&ui);
            save("outer-shifted", &shifted);
            assert!(
                !region_has(&shifted, 191..280, marker_y - 4..marker_y + 12, MINT),
                "revealing the source link did not scroll the outer deck"
            );
            let weak = ui.as_weak();
            Timer::single_shot(Duration::from_millis(60), move || {
                let ui = weak.unwrap();
                press(&ui, Key::Tab); // Returns focus to the lyric reader and reveals it again.
                let restored = frame(&ui);
                for y in marker_y..marker_y + 6 {
                    for x in 197..255 {
                        assert_eq!(
                            restored[(x, y)],
                            reference[(x, y)],
                            "outer scroll did not restore the hit geometry"
                        );
                    }
                }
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
    let (rail_x, first_y) = first_marker(&active);
    let pitch = 36;
    assert!(region_has(
        &active,
        rail_x - 4..rail_x + 5,
        first_y + pitch - 5..first_y + pitch + 6,
        MINT
    ));
    assert!(
        !region_has(
            &active,
            rail_x - 4..rail_x + 5,
            first_y + 4 * pitch - 5..first_y + 4 * pitch + 6,
            MARKER
        ),
        "authored blank cue acquired a marker"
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

    click(ui, 1382., 1121.);
    let weak = ui.as_weak();
    Timer::single_shot(Duration::from_millis(60), move || {
        let ui = weak.unwrap();
        press(&ui, Key::Home);
        press(&ui, Key::DownArrow);
        let focused = frame(&ui);
        assert!(region_has(
            &focused,
            286..480,
            first_y - 20..first_y + 15,
            GOLD
        ));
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
        press(&ui, Key::End);
        let scrolled = frame(&ui);
        assert!(
            !region_has(&scrolled, 300..367, first_y..first_y + 2 * pitch, MINT),
            "active dot remained pinned vertically"
        );
        press(&ui, Key::Home);
        ui.set_lyric_seek_before_ms(0);
        move_pointer(&ui, second);
        assert!(!region_has(
            &frame(&ui),
            1400..1500,
            first_y..first_y + 3 * pitch,
            HOVER
        ));
        click(&ui, second.x, second.y);
        press(&ui, Key::DownArrow);
        press(&ui, Key::Return);
        assert!(
            seeks.borrow().is_empty(),
            "clock-only timed text remained seekable"
        );
        for (index, label) in [(1, "plain"), (2, "missing")] {
            select(&ui, index);
            delivery(&ui, true);
            move_pointer(&ui, first);
            let shown = frame(&ui);
            assert!(!region_has(&shown, 300..367, 310..1030, MINT));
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
