//! Native Queue preview: queue_mix_preview OUTPUT_DIR WIDTH HEIGHT.
use slint::{
    ComponentHandle, LogicalPosition, ModelRc, SharedString, Timer, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

slint::include_modules!();
#[path = "../src/queue_view.rs"]
mod queue_view;

fn row(key: &str, title: &str, artists: &str, current: bool, upcoming: bool) -> QueueRow {
    let credits = artists
        .split(", ")
        .map(|name| ArtistCredit {
            id: format!("artist-{name}").into(),
            name: name.into(),
        })
        .collect::<Vec<_>>();
    QueueRow {
        key: key.into(),
        track_id: format!("track-{title}").into(),
        title: title.into(),
        subtitle: artists.into(),
        credits: ModelRc::new(VecModel::from(credits)),
        album_id: format!("release-{title}").into(),
        album_name: title.into(),
        current,
        upcoming,
    }
}

fn populate(ui: &AppWindow) {
    let played = [
        ("Uebok Gotta Run", "Apashe, INSTASAMKA"),
        ("Not Enough", "Rezz, Alice Glass"),
        ("Miracle", "Nitepunk"),
        (
            "Living Hell (feat. Blvkstn)",
            "Skan, Lox Chatterbox, M.I.M.E, Blvkstn",
        ),
        (
            "Revenge of the Orchestra - Stooki Sound Remix",
            "Apashe, Magugu, Stooki Sound",
        ),
        ("Tweakrrs Revenge", "Moody Good"),
        ("Essa Ta Quente", "Chase & Status, Skrillex"),
        ("Ghost", "Delta Heavy"),
        ("Remember", "Friction"),
        ("Witchcraft", "Pendulum"),
        ("Eastern Jam", "Chase & Status"),
        ("Take You Higher", "Wilkinson"),
        ("Frame of Mind", "Tristam, Braken"),
        ("Valhalla", "MUZZ"),
        ("Take Me Away", "Kanine, Nu-La"),
        ("Smoke", "Au5, Fractal"),
    ];
    let upcoming = [
        ("Wasteland", "HVDES"),
        ("Reset", "Gesaffelstein"),
        ("Toccata", "OVERWERK"),
        ("Dream Within a Dream", "Lazerhawk"),
        ("Turbo Killer", "Carpenter Brut"),
    ];
    let current = row("now", "Days Go By - 2019 Mix", "High Contrast", true, false);
    ui.set_now_track_id(current.track_id.clone());
    ui.set_now_title(current.title.clone());
    ui.set_now_detail(current.subtitle.clone());
    ui.set_now_credits(current.credits.clone());
    ui.set_now_album_id(current.album_id.clone());
    ui.set_now_album_name(current.album_name.clone());
    let cover = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/playlist-covers/orbit.png");
    ui.set_cover_art(slint::Image::load_from_path(&cover).unwrap());
    ui.set_playing(true);
    ui.set_wants_pause(true);
    ui.set_can_control(true);
    ui.set_remote_controls(true);
    ui.set_can_seek(true);
    ui.set_duration(276.);
    ui.set_elapsed(113.);
    ui.set_repeat_mode("all".into());
    ui.set_output_name("This desktop".into());
    ui.set_output_glyph("desktop-output".into());
    ui.set_local_volume(0.65);
    ui.set_queue_room_key("preview-room".into());
    ui.set_queue_order_token("preview-order".into());
    ui.set_queue_order_writable(true);

    // Feed the engine's occurrence order into the production section and reorder models.
    let mut rows = Vec::new();
    for (i, (title, artists)) in played.into_iter().enumerate() {
        rows.push(row(&format!("played-{i}"), title, artists, false, false));
    }
    rows.push(current);
    for (i, (title, artists)) in upcoming.into_iter().enumerate() {
        rows.push(row(&format!("next-{i}"), title, artists, false, true));
    }
    ui.set_queue_rows(ModelRc::new(VecModel::from(rows)));
}

fn hover(ui: &AppWindow, position: LogicalPosition) {
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
}

fn click(ui: &AppWindow, position: LogicalPosition) {
    hover(ui, position);
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
}

fn press(ui: &AppWindow, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().unwrap());
    let width: u32 = args.next().unwrap().parse()?;
    let height: u32 = args.next().unwrap().parse()?;
    std::fs::create_dir_all(&dir)?;
    let (w, h) = (width as f32, height as f32);
    let ui = AppWindow::new()?;
    queue_view::install(&ui);
    ui.set_inspection_width(w);
    ui.set_inspection_height(h);
    ui.set_signed_in(true);
    ui.set_page_kind("now".into());
    populate(&ui);

    let wide = width >= 1136;
    let narrow = width < 820;
    let (left, top) = if wide {
        (w - (w * 0.229).clamp(304., 390.), 0.)
    } else if narrow {
        (164., 57.)
    } else {
        (224., 65.)
    };
    let (tab_y, list_y) = if h - top - if narrow { 149. } else { 100. } < 450. {
        (118., 137.)
    } else if w - left < 345. {
        (172., 198.)
    } else if w - left > 590. {
        (206., 232.)
    } else {
        (200., 226.)
    };
    let tab = |fraction| LogicalPosition::new(left + (w - left) * fraction, top + tab_y);
    let played = tab(0.75);
    let next = tab(0.25);
    let first = LogicalPosition::new(left + 30., top + list_y + 29.);
    let grip = LogicalPosition::new(w - 29., first.y);
    let target = LogicalPosition::new(w - 62., first.y + 118.);
    let moves = Rc::new(RefCell::new(Vec::new()));
    let drops = moves.clone();
    ui.on_queue_order_drop(move |token, key, after| {
        drops
            .borrow_mut()
            .push((token.to_string(), key.to_string(), after.to_string()));
    });
    let actions = Rc::new(RefCell::new(Vec::new()));
    let received = actions.clone();
    ui.on_queue_action(move |op, key| {
        received
            .borrow_mut()
            .push((op.to_string(), key.to_string()))
    });
    // PNG encoding on large desktops can starve the deferred click timer.
    let captures = Rc::new(RefCell::new(Vec::new()));
    let frames = captures.clone();
    let timer = Timer::default();
    let weak = ui.as_weak();
    let step = Cell::new(0);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(400),
        move || {
            let ui = weak.unwrap();
            let capture = |name| {
                let pixels = ui.window().take_snapshot().expect("native render");
                assert_eq!((pixels.width(), pixels.height()), (width, height));
                frames.borrow_mut().push((name, pixels));
            };
            match step.get() {
                0 => {
                    if !wide {
                        // Queue sits left of the output, mute and volume controls.
                        let edge = (w * 0.018).clamp(12., 24.);
                        let volume = (w * 0.085).clamp(64., 116.);
                        click(
                            &ui,
                            LogicalPosition::new(
                                w - edge - volume - 99.,
                                h - if narrow { 118. } else { 59. },
                            ),
                        );
                    }
                    hover(&ui, LogicalPosition::new(10., 10.));
                }
                1 => {
                    capture("up-next");
                    click(&ui, played);
                }
                2 => {
                    capture("played");
                    hover(&ui, first);
                }
                3 => {
                    click(&ui, first);
                    assert!(actions.borrow().is_empty(), "played history must not play");
                    click(&ui, next);
                }
                4 => hover(&ui, first),
                5 => {
                    capture("hover-play");
                    click(&ui, first);
                }
                6 => {
                    assert_eq!(
                        *actions.borrow(),
                        [("play".to_string(), "next-0".to_string())]
                    );
                    if height < 800 {
                        slint::quit_event_loop().unwrap();
                        return;
                    }
                    hover(&ui, grip);
                    ui.window().dispatch_event(WindowEvent::PointerPressed {
                        position: grip,
                        button: PointerEventButton::Left,
                    });
                    hover(&ui, target);
                }
                7 => {
                    capture("drag");
                    ui.window().dispatch_event(WindowEvent::PointerReleased {
                        position: target,
                        button: PointerEventButton::Left,
                    });
                    assert_eq!(
                        *moves.borrow(),
                        [("preview-order".into(), "next-0".into(), "next-2".into())]
                    );
                    ui.set_queue_order_token("refreshed".into());
                }
                8 => {
                    click(&ui, grip);
                    press(&ui, Key::Return);
                    press(&ui, Key::End);
                }
                9 => {
                    capture("keyboard");
                    press(&ui, Key::Escape);
                    assert_eq!(moves.borrow().len(), 1);
                    press(&ui, Key::Return);
                    press(&ui, Key::End);
                    press(&ui, Key::Return);
                    assert_eq!(moves.borrow().len(), 2);
                    assert_eq!(
                        moves.borrow()[1],
                        ("refreshed".into(), "next-0".into(), "next-4".into())
                    );
                    assert_eq!(actions.borrow().len(), 1);
                    slint::quit_event_loop().unwrap();
                }
                _ => unreachable!(),
            }
            step.set(step.get() + 1);
        },
    );
    ui.run()?;
    for (name, pixels) in captures.borrow().iter() {
        image::save_buffer(
            dir.join(format!("{width}x{height}-{name}.png")),
            pixels.as_bytes(),
            width,
            height,
            image::ColorType::Rgba8,
        )?;
    }
    Ok(())
}
