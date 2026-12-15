//! Native production History bindings with a disposable synthetic catalog and command sink.
use slint::{
    ComponentHandle, LogicalPosition, Model, ModelRc, Timer, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};

slint::include_modules!();

fn click(ui: &AppWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
}
fn key(ui: &AppWindow, text: slint::SharedString) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn rows() -> Vec<BrowseRow> {
    [
        ("Bloom", "ODESZA", "18 plays"),
        ("Awake", "Tycho", "12 plays"),
        ("Kerala", "Bonobo", "9 plays"),
        ("A Walk", "Tycho", "7 plays"),
        ("A Moment Apart", "ODESZA", "7 plays"),
        ("Two Thousand and Seventeen", "Four Tet", "6 plays"),
        ("Loud Places", "Jamie xx & Romy", "5 plays"),
        ("Retrograde", "James Blake", "4 plays"),
        // Keep the list scrollable at both documented window heights.
        ("Later rank", "A fixture artist", "2 plays"),
        ("Cirrus", "Bonobo", "2 plays"),
        ("Hours", "Tycho", "1 play"),
        ("Sunset Lover", "Petit Biscuit", "1 play"),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (name, artist, detail))| BrowseRow {
        title: name.into(),
        subtitle: artist.into(),
        detail: detail.into(),
        kind: "track".into(),
        occurrence_key: format!("rank-{i}").into(),
        track_id: format!("track-{i}").into(),
        playable: true,
        actions: ModelRc::new(VecModel::from(vec!["play".into(), "queue".into()])),
        ..Default::default()
    })
    .collect()
}

// Two different IDs with unchanged dock metadata isolate the row's paint.
fn check_rank_highlight(ui: &AppWindow) {
    let capture = |track: &str| {
        ui.set_now_track_id(track.into());
        ui.window().take_snapshot().expect("native render")
    };
    let other = capture("outside-ranking");
    let current = capture("track-0");
    // All three ranking leaves use the same list origin. Look between the
    // left artwork and right actions, within the first row's title line.
    let width = current.width() as usize;
    let (left, right) = if width < 820 {
        (180, width - 80)
    } else {
        (260, 850)
    };
    assert!(
        (120..174).any(|y| (left..right).any(|x| {
            let i = y * width + x;
            let pixel = current.as_slice()[i];
            (pixel.r, pixel.g, pixel.b) == (0x66, 0xe3, 0xb4) && pixel != other.as_slice()[i]
        })),
        "ranked track title did not acquire the playing highlight"
    );
    ui.set_now_track_id("".into());
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().unwrap());
    let width: u32 = args.next().unwrap().parse()?;
    let height: u32 = args.next().unwrap().parse()?;
    let narrow = width < 820;
    // At 1280 the docked Queue occupies the rightmost 304px. Target the
    // ranked row's overflow button, not the empty part of the Queue.
    let menu_x = if narrow { width as f32 - 40.0 } else { 928.0 };
    let ui = AppWindow::new()?;
    ui.set_inspection_width(width as f32);
    ui.set_inspection_height(height as f32);
    ui.set_signed_in(true);
    ui.set_page_kind("history".into());
    ui.set_page_title("History".into());
    let mut recent = rows();
    for (i, row) in recent.iter_mut().enumerate() {
        row.detail = format!("2026-12-{:02}", 6 - i % 6).into();
    }
    ui.set_browse_rows(ModelRc::new(VecModel::from(recent)));
    ui.set_history_top_rows(ModelRc::new(VecModel::from(rows())));
    let weak = ui.as_weak();
    ui.on_history_rank_selection(move |leaf| {
        let ui = weak.unwrap();
        let (period, key) = match leaf.as_str() {
            "month" => ("December 2026", "2026-12"),
            "year" => ("2026", "2026"),
            _ => ("", "all"),
        };
        let prior = ui.get_history_top_controls();
        ui.set_history_top_controls(HistoryTopControls {
            scope: leaf.clone(),
            row_scope: leaf.clone(),
            leaf,
            period: period.into(),
            period_compact: if key == "2026-12" {
                "Dec 2026".into()
            } else {
                period.into()
            },
            period_key: key.into(),
            latest: key.into(),
            can_previous: !period.is_empty(),
            kind: if prior.kind.is_empty() {
                "tracks".into()
            } else {
                prior.kind
            },
            ..Default::default()
        });
    });
    ui.on_history_valid_period(|period, latest| {
        period.len() == latest.len() && period.as_str() <= latest.as_str()
    });
    let events = Rc::new(RefCell::new(Vec::new()));
    let received = events.clone();
    let weak = ui.as_weak();
    ui.on_history_command(move |scope, op, value, row| {
        let ui = weak.unwrap();
        let mut controls = ui.get_history_top_controls();
        assert_eq!(
            scope,
            if row.is_empty() {
                controls.scope.clone()
            } else {
                controls.row_scope.clone()
            }
        );
        if op == "kind" {
            controls.kind = value.clone();
        }
        if op == "jump" {
            controls.period = value.clone();
            controls.period_compact = value.clone();
            controls.period_key = value.clone();
            controls.can_next = true;
        }
        if op == "kind" || op == "jump" {
            ui.set_history_top_controls(controls);
        }
        received
            .borrow_mut()
            .push((op.to_string(), value.to_string(), row.to_string()));
    });
    let weak = ui.as_weak();
    let timer = Timer::default();
    let step = std::cell::Cell::new(0);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(300),
        move || {
            let ui = weak.unwrap();
            let capture = |name| {
                let pixels = ui.window().take_snapshot().expect("native render");
                assert_eq!((pixels.width(), pixels.height()), (width, height));
                image::save_buffer(
                    dir.join(format!("{width}x{height}-{name}.png")),
                    pixels.as_bytes(),
                    width,
                    height,
                    image::ColorType::Rgba8,
                )
                .unwrap();
            };
            match step.get() {
                0 => {
                    capture("recent");
                    click(&ui, 65.0, 236.0);
                }
                1 => {
                    assert_eq!(ui.get_history_top_controls().period_key, "2026-12");
                    check_rank_highlight(&ui);
                    capture("month");
                    click(&ui, if narrow { 420.0 } else { 470.0 }, 89.0);
                    capture("filter-open");
                    key(&ui, Key::DownArrow.into());
                    key(&ui, Key::Return.into());
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("kind".into(), "artists".into(), "".into()))
                    );
                }
                2 => {
                    click(&ui, if narrow { 264.0 } else { 300.0 }, 89.0);
                    capture("month-jump");
                    ui.window().dispatch_event(WindowEvent::KeyPressed {
                        text: Key::Control.into(),
                    });
                    key(&ui, "a".into());
                    ui.window().dispatch_event(WindowEvent::KeyReleased {
                        text: Key::Control.into(),
                    });
                    for c in "2020-03".chars() {
                        key(&ui, c.to_string().into());
                    }
                    key(&ui, Key::Return.into());
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("jump".into(), "2020-03".into(), "".into()))
                    );
                    click(&ui, 65.0, 209.0);
                }
                3 => {
                    assert_eq!(ui.get_history_top_controls().period_key, "2026");
                    assert_eq!(ui.get_history_top_controls().kind, "artists");
                    // Exercise the same Year layout with its track filter.
                    let artist_filter = ui.get_history_top_controls();
                    ui.set_history_top_controls(HistoryTopControls {
                        kind: "tracks".into(),
                        ..artist_filter.clone()
                    });
                    check_rank_highlight(&ui);
                    ui.set_history_top_controls(artist_filter);
                    capture("year");
                    click(&ui, 65.0, 181.0);
                }
                4 => {
                    assert_eq!(ui.get_history_top_controls().period_key, "all");
                    capture("top");
                    click(&ui, if narrow { 229.0 } else { 265.0 }, 89.0);
                    key(&ui, Key::Home.into());
                    key(&ui, Key::Return.into());
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("kind".into(), "tracks".into(), "".into()))
                    );
                    check_rank_highlight(&ui);
                    if narrow {
                        click(&ui, width as f32 - 175.0, height as f32 - 119.0);
                        assert!(!ui.get_history_top_visible(), "compact Queue covers Top");
                        capture("compact-queue");
                        click(&ui, 65.0, 236.0);
                        assert!(
                            ui.get_history_top_visible(),
                            "sidebar Month dismisses Queue"
                        );
                        assert_eq!(ui.get_history_ranked_leaf(), "month");
                        assert_eq!(ui.get_history_top_controls().period_key, "2026-12");
                        capture("month-from-queue");
                        click(&ui, 65.0, 181.0);
                        assert_eq!(ui.get_history_ranked_leaf(), "top");
                    }
                }
                5 => {
                    let (x, y) = (if narrow { 330.0 } else { 520.0 }, 145.0);
                    click(&ui, x, y);
                    click(&ui, x, y);
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("play".into(), "".into(), "rank-0".into()))
                    );
                    click(&ui, menu_x, y);
                    capture("track-menu");
                    // Enter alone also plays a focused row when the click missed.
                    key(&ui, Key::DownArrow.into());
                    key(&ui, Key::Return.into());
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("queue".into(), "".into(), "rank-0".into()))
                    );
                    let mut controls = ui.get_history_top_controls();
                    controls.local_audio = true;
                    ui.set_history_top_controls(controls);
                    ui.set_saved_queue_enabled(false);
                    let mut row = ui.get_history_top_rows().row_data(1).unwrap();
                    row.download_missing = true;
                    row.playable = false;
                    row.actions = ModelRc::default();
                    ui.get_history_top_rows().set_row_data(1, row);
                }
                6 => {
                    ui.set_reconnecting(true);
                    ui.set_initial_connection(true);
                    capture("initial-connection");
                    ui.set_manual_offline(true);
                    ui.set_initial_connection(false);
                    ui.set_reconnecting(false);
                    capture("offline-rows");
                    click(&ui, menu_x, 145.0);
                    capture("offline-track-menu");
                    key(&ui, Key::DownArrow.into());
                    key(&ui, Key::Return.into());
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("play".into(), "".into(), "rank-0".into()))
                    );
                    if narrow {
                        click(&ui, 330.0, 145.0);
                        key(&ui, Key::Return.into());
                        assert_eq!(
                            events.borrow_mut().pop(),
                            Some(("play".into(), "".into(), "rank-0".into()))
                        );
                        ui.window().dispatch_event(WindowEvent::PointerScrolled {
                            position: LogicalPosition::new(330.0, 221.0),
                            delta_x: 0.0,
                            delta_y: -540.0,
                        });
                    }
                }
                7 => {
                    if narrow {
                        assert!(ui.get_catalog_scroll_y() < -70.0);
                        key(&ui, Key::Return.into());
                        assert!(
                            events.borrow().is_empty(),
                            "a clipped row must not Play by keyboard"
                        );
                    }
                    let mut controls = ui.get_history_top_controls();
                    controls.play_failure = "Saved track couldn’t be played".into();
                    ui.set_history_top_controls(controls);
                }
                _ => {
                    capture("offline-failure");
                    slint::quit_event_loop().unwrap();
                }
            }
            step.set(step.get() + 1);
        },
    );
    ui.run()?;
    Ok(())
}
