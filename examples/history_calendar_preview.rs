//! Render the production History UI at a short and a full desktop size.
//! Run under a private headless compositor; takes an output directory, width, and height.
use slint::{
    ComponentHandle, LogicalPosition, Model, ModelRc, Timer, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};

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

slint::include_modules!();

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().unwrap());
    let width: u32 = args.next().unwrap().parse()?;
    let height: u32 = args.next().unwrap().parse()?;
    let ui = AppWindow::new()?;
    ui.set_inspection_width(width as f32);
    ui.set_inspection_height(height as f32);
    ui.set_signed_in(true);
    ui.set_page_kind("history".into());
    ui.set_page_title("History".into());
    ui.set_browse_rows(ModelRc::new(VecModel::from(vec![BrowseRow {
        title: "A recent song".into(),
        kind: "track".into(),
        detail: "2026-03-01".into(),
        ..Default::default()
    }])));
    ui.set_history_top_controls(HistoryTopControls {
        scope: "preview".into(),
        row_scope: "showing-1".into(),
        period: "March 2026".into(),
        kind: "tracks".into(),
        zone: "America/Los_Angeles".into(),
        total: "12 plays".into(),
        can_write: true,
        can_previous: true,
        ..Default::default()
    });
    ui.set_history_top_rows(ModelRc::new(VecModel::from(vec![
        BrowseRow {
            title: "Title linked to its album".into(),
            kind: "track".into(),
            occurrence_key: "top-first".into(),
            playable: true,
            actions: ModelRc::new(VecModel::from(vec!["play".into(), "queue".into()])),
            detail: "7 plays".into(),
            album_id: "release".into(),
            album_name: "The release".into(),
            credits: ModelRc::new(VecModel::from(vec![ArtistCredit {
                id: "artist".into(),
                name: "An artist".into(),
            }])),
            ..Default::default()
        },
        BrowseRow {
            title: "Unavailable track".into(),
            kind: "track".into(),
            occurrence_key: "missing".into(),
            detail: "3 plays".into(),
            ..Default::default()
        },
        BrowseRow {
            title: "Another song".into(),
            kind: "track".into(),
            occurrence_key: "top-last".into(),
            playable: true,
            actions: ModelRc::new(VecModel::from(vec!["play".into(), "queue".into()])),
            subtitle: "Another artist".into(),
            detail: "2 plays".into(),
            ..Default::default()
        },
    ])));
    let events = Rc::new(RefCell::new(Vec::new()));
    let received = events.clone();
    ui.on_history_command(move |scope, op, value, row| {
        if row.is_empty() {
            assert_eq!(scope, "preview");
        } else {
            assert_eq!(scope, "showing-1");
            assert_ne!(row, "missing");
            if op == "play" || op == "queue" {
                assert_eq!(row, "top-first");
            }
        }
        received
            .borrow_mut()
            .push((op.to_string(), value.to_string()));
    });
    ui.on_history_zones(|query| {
        let values = if query == "ny" {
            vec!["America/New_York".into()]
        } else if query.is_empty() {
            vec!["UTC".into(), "America/Los_Angeles".into()]
        } else {
            Vec::new()
        };
        ModelRc::new(VecModel::from(values))
    });
    let wide = width == 1280;
    assert!(matches!(width, 480 | 560 | 1280), "use a reviewed width");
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
                    let (x, y) = if wide { (326.0, 183.0) } else { (280.0, 157.0) };
                    click(&ui, x, y);
                }
                1 => {
                    assert!(ui.get_history_top_visible());
                    capture("tracks");
                    let y = if wide { 225.0 } else { 200.0 };
                    click(&ui, if wide { 494.0 } else { 448.0 }, y);
                    assert!(events.borrow().is_empty(), "current period cannot advance");
                    click(&ui, if wide { 350.0 } else { 304.0 }, y);
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("period".into(), "previous".into()))
                    );
                    let mut controls = ui.get_history_top_controls();
                    controls.period = "March 2024".into();
                    controls.total = "13 plays".into();
                    controls.can_next = true;
                    ui.set_history_top_controls(controls);
                    let mut row = ui.get_history_top_rows().row_data(0).unwrap();
                    row.detail = "8 plays".into();
                    ui.get_history_top_rows().set_row_data(0, row);
                }
                2 => {
                    capture("past-refresh");
                    if wide {
                        // Double-click the row body, then Play through the same row's menu.
                        click(&ui, 535.0, 356.0);
                        click(&ui, 535.0, 356.0);
                        assert_eq!(events.borrow_mut().pop(), Some(("play".into(), "".into())));
                        click(&ui, 928.0, 356.0);
                        capture("track-menu");
                        key(&ui, Key::Return.into());
                        assert_eq!(events.borrow_mut().pop(), Some(("play".into(), "".into())));
                        click(&ui, 928.0, 356.0);
                        key(&ui, Key::DownArrow.into());
                        key(&ui, Key::Return.into());
                        assert_eq!(events.borrow_mut().pop(), Some(("queue".into(), "".into())));
                        click(&ui, 535.0, 415.0);
                        click(&ui, 535.0, 415.0);
                        assert!(events.borrow().is_empty(), "unavailable row cannot Play");
                    }
                    if height > 440 {
                        let (x, y) = if wide { (830.0, 304.0) } else { (382.0, 278.0) };
                        click(&ui, x, y);
                    }
                }
                3 => {
                    if height > 440 {
                        key(&ui, "n".into());
                        key(&ui, "y".into());
                    }
                }
                4 => {
                    if height > 440 {
                        capture("zone-search");
                        key(&ui, Key::Return.into());
                        assert_eq!(
                            events.borrow_mut().pop(),
                            Some(("zone".into(), "America/New_York".into()))
                        );
                    }
                }
                5 => {
                    // A detached offline view can Play a verified row, but cannot Queue.
                    let mut controls = ui.get_history_top_controls();
                    controls.local_audio = true;
                    ui.set_history_top_controls(controls);
                    ui.set_saved_queue_enabled(false);
                    let mut rows: Vec<_> = ui.get_history_top_rows().iter().collect();
                    rows[1].title = "Undownloaded track".into();
                    rows[1].detail = "3 plays · Not downloaded".into();
                    if !wide {
                        rows.extend((0..10).map(|i| BrowseRow {
                            title: format!("Later ranked track {i}").into(),
                            kind: "track".into(),
                            occurrence_key: format!("later-{i}").into(),
                            detail: "1 play".into(),
                            ..Default::default()
                        }));
                    }
                    ui.set_history_top_rows(ModelRc::new(VecModel::from(rows)));
                    if !wide {
                        ui.window().dispatch_event(WindowEvent::PointerScrolled {
                            position: LogicalPosition::new(320.0, height as f32 - 170.0),
                            delta_x: 0.0,
                            delta_y: -175.0,
                        });
                    }
                }
                6 => {
                    let x = if wide { 535.0 } else { width as f32 - 80.0 };
                    let y = if wide {
                        356.0
                    } else {
                        330.0 + ui.get_catalog_scroll_y()
                    };
                    let menu_x = if wide { 928.0 } else { width as f32 - 34.0 };
                    ui.window().dispatch_event(WindowEvent::PointerMoved {
                        position: LogicalPosition::new(x, y),
                    });
                    capture("offline-rows");
                    click(&ui, menu_x, y);
                    capture("offline-track-menu");
                    key(&ui, Key::DownArrow.into());
                    key(&ui, Key::Return.into());
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("play".into(), "".into())),
                        "Queue is absent while detached"
                    );
                    if !wide {
                        // Arm keyboard Play, then scroll its row away before another key.
                        click(&ui, x, y);
                        key(&ui, Key::Return.into());
                        assert_eq!(events.borrow_mut().pop(), Some(("play".into(), "".into())));
                        ui.window().dispatch_event(WindowEvent::PointerScrolled {
                            position: LogicalPosition::new(320.0, height as f32 - 170.0),
                            delta_x: 0.0,
                            delta_y: -620.0,
                        });
                    }
                }
                7 => {
                    if !wide {
                        assert!(ui.get_catalog_scroll_y() < -350.0);
                        capture("scrolled");
                        key(&ui, Key::Return.into());
                        assert!(
                            events.borrow().is_empty(),
                            "a clipped row cannot Play by keyboard"
                        );
                        ui.window().dispatch_event(WindowEvent::PointerScrolled {
                            position: LogicalPosition::new(320.0, height as f32 - 170.0),
                            delta_x: 0.0,
                            delta_y: 800.0,
                        });
                    }
                    let mut controls = ui.get_history_top_controls();
                    controls.play_failure = "Saved track couldn’t be played".into();
                    ui.set_history_top_controls(controls);
                }
                8 => {
                    capture("offline-failure");
                    ui.set_page_kind("album".into());
                }
                9 => {
                    assert!(!ui.get_history_top_visible());
                    ui.set_page_kind("history".into());
                    let mut controls = ui.get_history_top_controls();
                    controls.total = "".into();
                    controls.message = "No plays in this period".into();
                    controls.year = true;
                    controls.can_next = true;
                    controls.period = "2025".into();
                    controls.kind = "genres".into();
                    controls.play_failure = "".into();
                    ui.set_history_top_controls(controls);
                    ui.set_history_top_rows(ModelRc::default());
                }
                10 => {
                    assert!(ui.get_history_top_visible());
                    capture("empty");
                    let mut controls = ui.get_history_top_controls();
                    controls.can_write = false;
                    controls.zone = "".into();
                    controls.message = "Top history unavailable".into();
                    ui.set_history_top_controls(controls);
                }
                _ => {
                    capture("unavailable");
                    slint::quit_event_loop().unwrap();
                }
            }
            step.set(step.get() + 1);
        },
    );
    ui.run()?;
    Ok(())
}
