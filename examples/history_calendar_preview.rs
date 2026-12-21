//! Native production History bindings with a disposable synthetic catalog and command sink.
use slint::{
    ComponentHandle, LogicalPosition, Model, ModelRc, Timer, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};

use spofify_ui::*;
#[path = "../src/history_picker.rs"]
mod history_picker;
#[path = "../src/queue_view.rs"]
mod queue_view;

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
fn check_rank_highlight(ui: &AppWindow, first: f32) {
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
        (first as usize - 24..first as usize + 8).any(|y| (left..right).any(|x| {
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
    let dock = if width >= 1136 {
        (width as f32 * 0.229).clamp(304., 390.)
    } else {
        0.
    };
    let rail = if narrow { 164. } else { 224. };
    let content = width as f32 - dock - rail;
    let inset = (content * 0.038).clamp(14., 38.);
    let left = rail + inset;
    let menu_x = width as f32 - dock - inset - 22.;
    let compact = content - 2. * inset < 460.;
    let toolbar = if narrow { 57. } else { 65. };
    let hero = if height < 500 {
        76.
    } else if compact {
        102.
    } else {
        139.
    };
    let bar = if height < 500 {
        44.
    } else if compact {
        52.
    } else {
        60.
    };
    let filter_y = toolbar + hero + bar / 2.;
    let first = toolbar + hero + bar + 32.;
    let date_y = toolbar + hero / 2. + if compact { 16. } else { 30. };
    let (right, upper, lower) = if narrow {
        (120., 89., 118.)
    } else {
        (160., 128., 174.)
    };
    let ui = AppWindow::new()?;
    history_picker::install(&ui);
    queue_view::install(&ui);
    ui.set_inspection_width(width as f32);
    ui.set_inspection_height(height as f32);
    ui.set_signed_in(true);
    ui.set_page_kind("history".into());
    ui.set_page_title("History".into());
    let covers = [
        "drive", "tide", "eclipse", "forest", "waves", "shapes", "orbit", "peaks",
    ]
    .map(|name| {
        slint::Image::load_from_path(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join(format!("assets/playlist-covers/{name}.png")),
        )
        .unwrap()
    });
    ui.set_browse_artwork(ModelRc::new(VecModel::from(covers.to_vec())));
    let mut recent = rows();
    for (i, row) in recent.iter_mut().enumerate() {
        row.detail = format!("2026-12-{:02} {:02}:35", 6 - i / 2, 20 - i).into();
    }
    recent[3].playable = false;
    recent[3].track_unavailable = true;
    recent[3].actions = Default::default();
    ui.set_history_recent_controls(RecentControls {
        selected: Default::default(),
        selected_index: -1,
        period: "Dec 1 – Dec 6, 2026".into(),
        count: "12 tracks".into(),
        days: ModelRc::new(VecModel::from(
            ["Today", "Yesterday", "Dec 4", "Dec 3", "Dec 2", "Dec 1"]
                .into_iter()
                .enumerate()
                .map(|(i, label)| RecentDay {
                    key: format!("2026-12-0{}", 6 - i).into(),
                    label: label.into(),
                })
                .collect::<Vec<_>>(),
        )),
    });
    let recent = ModelRc::new(VecModel::from(recent));
    ui.set_browse_rows(recent.clone());
    let days = Rc::new(RefCell::new(Vec::new()));
    let selected = days.clone();
    let weak = ui.as_weak();
    ui.on_history_day(move |key| {
        let ui = weak.unwrap();
        let mut controls = ui.get_history_recent_controls();
        controls.selected = key.clone();
        controls.selected_index = if key.is_empty() {
            ui.set_browse_rows(recent.clone());
            controls.period = "Dec 1 – Dec 6, 2026".into();
            controls.count = "12 tracks".into();
            -1
        } else {
            let index = controls
                .days
                .iter()
                .position(|date| date.key == key)
                .unwrap();
            ui.set_browse_rows(ModelRc::new(VecModel::from(
                recent.iter().skip(2 * index).take(2).collect::<Vec<_>>(),
            )));
            controls.period = format!("December {}, 2026", 6 - index).into();
            controls.count = "2 tracks".into();
            index as i32
        };
        ui.set_history_recent_controls(controls);
        selected.borrow_mut().push(key.to_string());
    });
    ui.set_history_top_rows(ModelRc::new(VecModel::from(rows())));
    let weak = ui.as_weak();
    ui.on_history_rank_selection(move |leaf| {
        let ui = weak.unwrap();
        ui.set_artwork_ranked(!leaf.is_empty());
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
            total: history_picker::play_total(match key {
                "2026-12" => 4621,
                "2026" => 17143,
                _ => 42462,
            })
            .into(),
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
    let recent_play = Rc::new(RefCell::new(None));
    let played = recent_play.clone();
    ui.on_row_action(move |op, index| *played.borrow_mut() = Some((op.to_string(), index)));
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
    let waits = std::cell::Cell::new(0);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(500),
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
                    ui.set_now_track_id("track-2".into());
                    capture("recent");
                    let x = left + 16.;
                    ui.window().dispatch_event(WindowEvent::PointerMoved {
                        position: LogicalPosition::new(x, first),
                    });
                    let window = ui.as_weak();
                    Timer::single_shot(Duration::from_millis(30), move || {
                        click(&window.unwrap(), x, first);
                    });
                }
                1 => {
                    // Encoding a full-resolution snapshot can overrun one timer interval.
                    if recent_play.borrow().is_none() && waits.get() < 3 {
                        waits.set(waits.get() + 1);
                        return;
                    }
                    waits.set(0);
                    assert_eq!(recent_play.borrow_mut().take(), Some(("play".into(), 0)));
                    let shown = if content - 2. * inset < 340. { 2. } else { 3. };
                    let pitch = if compact { 84. } else { 114. };
                    let calendar = left + shown * pitch + 18.;
                    click(&ui, left + 38., filter_y);
                    key(&ui, Key::Space.into());
                    key(&ui, Key::Tab.into());
                    key(&ui, Key::Return.into());
                    assert_eq!(days.take(), ["2026-12-06", "", "2026-12-05"]);
                    click(&ui, calendar, filter_y);
                    capture("days");
                    key(&ui, Key::End.into());
                    key(&ui, Key::Return.into());
                    assert_eq!(days.take(), ["2026-12-01"]);
                    capture("older-day");
                    // Closing returns to the calendar. Backtab reaches the promoted day.
                    key(&ui, Key::Backtab.into());
                    key(&ui, Key::Space.into());
                    assert_eq!(days.take(), [""]);
                    // Reopening highlights the chosen day, including an older date.
                    click(&ui, calendar, filter_y);
                    key(&ui, Key::End.into());
                    key(&ui, Key::Space.into());
                    key(&ui, Key::Return.into());
                    key(&ui, Key::Home.into());
                    key(&ui, Key::Escape.into());
                    assert_eq!(days.take(), ["2026-12-01"]);
                    key(&ui, Key::Return.into());
                    key(&ui, Key::Return.into());
                    assert_eq!(days.take(), [""]);
                    // The popup's pointer path must toggle too.
                    for _ in 0..2 {
                        click(&ui, calendar, filter_y);
                        click(&ui, calendar - 40., toolbar + hero + bar + 132.);
                    }
                    assert_eq!(days.take(), ["2026-12-03", ""]);
                    click(&ui, 55., if narrow { 56. } else { 83. });
                    click(&ui, right, lower);
                }
                2 => {
                    assert_eq!(ui.get_history_top_controls().period_key, "2026-12");
                    check_rank_highlight(&ui, first);
                    capture("month");
                    click(&ui, left + if compact { 108. } else { 167. }, filter_y);
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("kind".into(), "artists".into(), "".into()))
                    );
                }
                3 => {
                    click(&ui, left + 85., date_y);
                    capture("month-jump");
                    // The grid and typed jump both use the same validated period command.
                    click(&ui, left + 134., date_y + 84.);
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("jump".into(), "2026-02".into(), "".into()))
                    );
                    click(&ui, left + 85., date_y);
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
                    click(&ui, 55., lower);
                }
                4 => {
                    assert_eq!(ui.get_history_top_controls().period_key, "2026");
                    assert_eq!(ui.get_history_top_controls().kind, "artists");
                    // Exercise the same Year layout with its track filter.
                    let artist_filter = ui.get_history_top_controls();
                    ui.set_history_top_controls(HistoryTopControls {
                        kind: "tracks".into(),
                        ..artist_filter.clone()
                    });
                    check_rank_highlight(&ui, first);
                    ui.set_history_top_controls(artist_filter);
                    let artists = rows()
                        .into_iter()
                        .map(|track| BrowseRow {
                            kind: "artist".into(),
                            title: track.subtitle,
                            detail: track.detail,
                            occurrence_key: track.occurrence_key,
                            can_open: true,
                            ..Default::default()
                        })
                        .collect::<Vec<_>>();
                    ui.set_history_top_rows(ModelRc::new(VecModel::from(artists)));
                    capture("year");
                    click(&ui, right, upper);
                }
                5 => {
                    assert_eq!(ui.get_history_top_controls().period_key, "all");
                    click(&ui, left + 35., filter_y);
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("kind".into(), "tracks".into(), "".into()))
                    );
                    key(&ui, Key::Tab.into());
                    key(&ui, Key::Return.into());
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("kind".into(), "artists".into(), "".into()))
                    );
                    click(&ui, left + 35., filter_y);
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("kind".into(), "tracks".into(), "".into()))
                    );
                    ui.set_history_top_rows(ModelRc::new(VecModel::from(rows())));
                    check_rank_highlight(&ui, first);
                    ui.window().dispatch_event(WindowEvent::PointerMoved {
                        position: LogicalPosition::new(12., 13.),
                    });
                    capture("top");
                    if narrow {
                        click(&ui, width as f32 - 175.0, height as f32 - 119.0);
                        assert!(!ui.get_history_top_visible(), "compact Queue covers Top");
                        capture("compact-queue");
                        click(&ui, right, lower);
                        assert!(
                            ui.get_history_top_visible(),
                            "sidebar Month dismisses Queue"
                        );
                        assert_eq!(ui.get_history_ranked_leaf(), "month");
                        assert_eq!(ui.get_history_top_controls().period_key, "2026-12");
                        capture("month-from-queue");
                        click(&ui, right, upper);
                        assert_eq!(ui.get_history_ranked_leaf(), "top");
                    }
                }
                6 => {
                    let (x, y) = (if narrow { 330.0 } else { 520.0 }, first);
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
                7 => {
                    ui.set_reconnecting(true);
                    ui.set_initial_connection(true);
                    capture("initial-connection");
                    ui.set_manual_offline(true);
                    ui.set_initial_connection(false);
                    ui.set_reconnecting(false);
                    capture("offline-rows");
                    click(&ui, menu_x, first);
                    capture("offline-track-menu");
                    key(&ui, Key::DownArrow.into());
                    key(&ui, Key::Return.into());
                    assert_eq!(
                        events.borrow_mut().pop(),
                        Some(("play".into(), "".into(), "rank-0".into()))
                    );
                    if narrow {
                        click(&ui, 330.0, first);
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
                8 => {
                    if narrow {
                        // ScrollView may cap each wheel tick to a fraction of its viewport.
                        let offset = ui.get_catalog_scroll_y();
                        if offset > -(first - toolbar + 32.) && waits.get() < 4 {
                            waits.set(waits.get() + 1);
                            ui.window().dispatch_event(WindowEvent::PointerScrolled {
                                position: LogicalPosition::new(330., first),
                                delta_x: 0.,
                                delta_y: -540.,
                            });
                            return;
                        }
                        assert!(offset < -(first - toolbar + 27.), "offset {offset}");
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
