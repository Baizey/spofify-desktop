//! Disposable native AppWindow fixture: no account, network, audio, or stores.
//! Run in a private scale-1 Cage session with a new frames directory:
//! cargo build --offline --locked --example seekbar_focus_acceptance
//! runtime=$(mktemp -d /dev/shm/seekbar.XXXXXX)
//! env -u DISPLAY -u WAYLAND_DISPLAY -u WAYLAND_SOCKET -u SLINT_MCP_PORT XDG_RUNTIME_DIR="$runtime" \
//!   WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_HEADLESS_OUTPUTS=1 SLINT_BACKEND=winit-software \
//!   cage -d -- sh -c 'wlr-randr --output HEADLESS-1 --custom-mode 1280x685@60Hz && exec "$@"' sh \
//!   target/debug/examples/seekbar_focus_acceptance /path/to/new-frames
//! rmdir "$runtime"
//! For a ~320px seekbar, set the headless mode to 950x685@60Hz and pass
//! `--narrow` after the frames directory. This runs the paint checks only.
//! At 1280x685, pass `--timeline` instead for a 60 Hz logical fixture clock,
//! numbered window snapshots, and events.tsv. No desktop capture is used.
use image::{Rgba, RgbaImage};
use slint::platform::{Key, PointerEventButton::Left, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, ModelRc, Timer, VecModel};
use std::{path::Path, time::Duration};

#[path = "../src/queue_view.rs"]
mod queue_view;
#[path = "../src/seekbar.rs"]
mod seekbar;

slint::include_modules!();

type Crop = [u32; 4]; // left, top, right, bottom (exclusive)
// The seek lane is centered below transport at this fixture's standard size.
const DOCK: Crop = [320, 637, 960, 665];
const SEEK_Y: u32 = 649;
const VOLUME: Crop = [1146, 605, 1258, 641];
const MUTE_BUTTON: Crop = [1107, 606, 1145, 645];
const PRIMARY: Rgba<u8> = Rgba([0x66, 0xe3, 0xb4, 255]);
const FOCUS: Rgba<u8> = Rgba([0xdf, 0xbd, 0x78, 255]);
const MUTED: Rgba<u8> = Rgba([0xb4, 0xbd, 0xcb, 255]);

fn press(ui: &AppWindow, key: Key) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
}

fn frame(ui: &AppWindow) -> RgbaImage {
    let pixels = ui
        .window()
        .take_snapshot()
        .expect("native software snapshot");
    RgbaImage::from_raw(pixels.width(), pixels.height(), pixels.as_bytes().to_vec()).unwrap()
}

fn points([x, y, right, bottom]: Crop) -> impl Iterator<Item = (u32, u32)> {
    (y..bottom).flat_map(move |y| (x..right).map(move |x| (x, y)))
}

fn ink(image: &RgbaImage, crop: Crop, color: Rgba<u8>) -> Vec<(u32, u32)> {
    points(crop)
        .filter(|&(x, y)| *image.get_pixel(x, y) == color)
        .collect()
}

fn focus(
    ui: &AppWindow,
    frames: &Path,
    label: &str,
    crop: Crop,
    resting: Rgba<u8>,
    zero: bool,
) -> RgbaImage {
    let before = frame(ui);
    assert!(
        ink(&before, crop, FOCUS).is_empty(),
        "{label}: already focused"
    );
    before
        .save(frames.join(format!("{label}-before.png")))
        .unwrap();
    let expected = ink(&before, crop, resting);
    assert!(!expected.is_empty(), "{label}: no resting accent");
    let left = expected.iter().map(|p| p.0).min().unwrap();
    let right = expected.iter().map(|p| p.0).max().unwrap();
    let top = expected.first().unwrap().1;
    let bottom = expected.last().unwrap().1;
    assert!(bottom - top >= 6, "{label}: missing waveform or thumb");
    assert_eq!(right - left < 10, zero, "{label}: resting fill geometry");
    for _ in 0..32 {
        press(ui, Key::Tab);
        let after = frame(ui);
        let painted = ink(&after, crop, FOCUS);
        if painted.is_empty() {
            continue;
        }
        after.save(frames.join(format!("{label}-tab.png"))).unwrap();
        assert!(
            painted == expected,
            "{label}: Tab must recolor the exact active pixels"
        );
        // A partially played capsule can extend two pixels beyond the last
        // fully opaque pixel. Solid accent pixels must still match exactly.
        let clipped_bar = crop == DOCK && ui.get_seekbar_style() == PlaybackSeekStyle::CapsuleBars;
        let right_edge = right + if clipped_bar { 2 } else { 1 };
        assert!(
            points(crop).all(|(x, y)| {
                (x >= left - 1 && x <= right_edge && y >= top - 1 && y <= bottom + 1)
                    || before.get_pixel(x, y) == after.get_pixel(x, y)
            }),
            "{label}: Tab painted outside the accent (outline or layout shift)"
        );
        println!(
            "PASS {label}: {} Tab focus pixels, unchanged geometry and no outline",
            painted.len()
        );
        return after;
    }
    panic!("{label}: Tab never painted the focus color on the slider");
}

fn drag(ui: &AppWindow, frames: &Path, label: &str, crop: Crop, x: f32, y: f32, delta: f32) {
    let start = LogicalPosition::new(x, y);
    let end = LogicalPosition::new(x + delta, y);
    let window = ui.window();
    // Start unfocused so pointer focus is exercised independently of Tab.
    press(ui, Key::Tab);
    window.dispatch_event(WindowEvent::PointerMoved { position: start });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button: Left,
    });
    window.dispatch_event(WindowEvent::PointerMoved { position: end });
    let held = frame(ui);
    held.save(frames.join(format!("{label}-drag.png"))).unwrap();
    assert!(
        ink(&held, crop, FOCUS)
            .iter()
            .all(|&(_, py)| (py as f32 - y).abs() <= 11.0),
        "{label}: pointer drag painted an outline"
    );
    window.dispatch_event(WindowEvent::PointerReleased {
        position: end,
        button: Left,
    });
}

fn check_styles(ui: &AppWindow, frames: &Path, dock: Crop) {
    use PlaybackSeekStyle::*;

    let waveform = ui.get_dock_waveform();
    let styles = [
        (Plain, "plain"),
        (CapsuleBars, "capsule-bars"),
        (Ribbon, "ribbon"),
        (ThreadedRibbon, "threaded-ribbon"),
        (Intensity, "intensity"),
        (SparsePeaks, "sparse-peaks"),
    ];
    assert_eq!(ui.get_seekbar_style(), CapsuleBars);
    ui.set_seekbar_style(Plain);
    let plain = frame(ui);
    // The topmost active pixel is part of the thumb, not the thin plain track.
    let (thumb_x, _) = ink(&plain, dock, PRIMARY)[0];
    let thumb_core = [thumb_x - 2, SEEK_Y - 2, thumb_x + 3, SEEK_Y + 3];
    let has_thumb = |image: &RgbaImage, color| {
        points(thumb_core).all(|(px, py)| *image.get_pixel(px, py) == color)
    };
    let [x, y, right, bottom] = dock;
    let mut rendered = Vec::new();
    let mut pending = None;
    let mut downloads = Vec::new();
    for (style, name) in styles {
        ui.set_seekbar_style(style);
        let with_samples = frame(ui);
        assert_eq!(
            has_thumb(&with_samples, PRIMARY),
            style == Plain,
            "{name}: only Plain should have a thumb"
        );
        assert!(
            points([0, 0, plain.width(), plain.height()]).all(|(px, py)| {
                (px >= x && px < right && py >= y && py < bottom)
                    || plain.get_pixel(px, py) == with_samples.get_pixel(px, py)
            }),
            "{name}: changed paint or geometry outside the seek rail"
        );
        let crop = image::imageops::crop_imm(&with_samples, x, y, right - x, bottom - y).to_image();
        assert!(!rendered.contains(&crop), "{name}: not a distinct paint");
        crop.save(frames.join(format!("form-{name}.png"))).unwrap();
        rendered.push(crop);

        ui.set_dock_waveform(Default::default());
        let waiting = frame(ui);
        let crop = image::imageops::crop_imm(&waiting, x, y, right - x, bottom - y).to_image();
        if style != Plain {
            assert!(
                ink(&waiting, dock, PRIMARY).is_empty(),
                "{name}: progress rail or thumb appeared before the samples"
            );
            assert!(
                pending.get_or_insert_with(|| crop.clone()) == &crop,
                "{name}: displayed a substitute waveform"
            );
        }
        assert_eq!(
            waiting == with_samples,
            style == Plain,
            "{name}: waveform arrival"
        );
        crop.save(frames.join(format!("local-{name}.png"))).unwrap();
        let missing = DockWaveform {
            track_id: waveform.track_id.clone(),
            binding: waveform.binding.clone(),
            unavailable: true,
            ..Default::default()
        };
        ui.set_dock_waveform(missing.clone());
        assert!(
            frame(ui) == plain,
            "{name}: confirmed missing must paint Plain"
        );
        assert_eq!(ui.get_seekbar_style(), style);
        assert_eq!(ui.get_waveform().row_count(), 0);
        ui.set_local_playback(true);
        ui.set_manual_offline(true);
        let offline_missing = frame(ui);
        if style == CapsuleBars {
            offline_missing
                .save(frames.join("offline-missing.png"))
                .unwrap();
        }
        ui.set_seekbar_style(Plain);
        assert!(frame(ui) == offline_missing, "{name}: offline missing");
        ui.set_seekbar_style(style);
        ui.set_manual_offline(false);
        ui.set_local_playback(false);
        ui.set_dock_waveform(DockWaveform {
            binding: "retired".into(),
            ..missing
        });
        assert!(
            frame(ui) == waiting,
            "{name}: stale absence leaked into this visit"
        );
        ui.set_dock_waveform(DockWaveform {
            samples: ModelRc::new(VecModel::from(vec![0.0; 128])),
            ..waveform.clone()
        });
        assert_eq!(
            ui.get_waveform().row_count(),
            128,
            "{name}: silence is data"
        );
        assert_eq!(
            frame(ui) == plain,
            style == Plain,
            "{name}: silence became absence"
        );
        if style == CapsuleBars {
            frame(ui).save(frames.join("silent.png")).unwrap();
        }
        ui.set_dock_waveform(Default::default());
        ui.set_download_rail(ModelRc::new(VecModel::from(vec![0.5; 128])));
        let downloading = frame(ui);
        assert_eq!(
            has_thumb(&downloading, PRIMARY),
            style == Plain,
            "{name}: unexpected thumb state during download"
        );
        let online =
            image::imageops::crop_imm(&downloading, x, y, right - x, bottom - y).to_image();
        assert!(
            !downloads.contains(&online),
            "{name}: download lost the chosen style"
        );
        assert_eq!(
            online == crop,
            style == Plain,
            "{name}: local and network reads"
        );
        assert_eq!(
            ui.get_waveform().row_count(),
            0,
            "download rail counted as samples"
        );
        online
            .save(frames.join(format!("loading-{name}.png")))
            .unwrap();
        downloads.push(online);
        ui.set_dock_waveform(waveform.clone());
        assert!(
            frame(ui) == with_samples,
            "{name}: a download replaced the measured contour"
        );
        // Compare with and without a pending download in the same offline mode.
        ui.set_dock_waveform(Default::default());
        ui.set_manual_offline(true);
        let offline = frame(ui);
        ui.set_download_rail(Default::default());
        assert!(
            frame(ui) == offline,
            "{name}: download rail remained offline"
        );
        ui.set_manual_offline(false);
        ui.set_dock_waveform(waveform.clone());
    }

    // Inspect the same dock through failure, loss of a reserved owner and a
    // subsequent grant. These mirror the synthetic engine fixture's views.
    ui.set_elapsed(84.0);
    ui.set_seekbar_style(CapsuleBars);
    ui.set_dock_waveform(DockWaveform {
        track_id: waveform.track_id.clone(),
        binding: waveform.binding.clone(),
        unavailable: true,
        ..Default::default()
    });
    ui.set_output_glyph("mobile-output".into());
    ui.set_player_status("Playback could not start on the selected device.".into());
    frame(ui).save(frames.join("failed-mobile.png")).unwrap();
    ui.set_player_status(Default::default());
    ui.set_output_glyph("neutral-output".into());
    frame(ui).save(frames.join("disconnected.png")).unwrap();
    ui.set_output_glyph("desktop-output".into());
    ui.set_wants_pause(true);
    ui.set_playing(true);
    frame(ui).save(frames.join("recovered.png")).unwrap();
    ui.set_playing(false);
    ui.set_wants_pause(false);
    ui.set_output_glyph(Default::default());
    ui.set_dock_waveform(waveform.clone());
    ui.set_elapsed(96.0);

    // The dock can paint before the first playback snapshot restores the track.
    ui.set_now_track_id("".into());
    for (style, name) in styles {
        ui.set_seekbar_style(style);
        let initial = frame(ui);
        assert!(
            ink(&initial, dock, PRIMARY).is_empty(),
            "{name}: progress before the track"
        );
        let crop = image::imageops::crop_imm(&initial, x, y, right - x, bottom - y).to_image();
        if style != Plain {
            assert!(
                crop.pixels().all(|px| px == crop.get_pixel(0, 0)),
                "{name}: a waveform appeared before the first track"
            );
        }
        crop.save(frames.join(format!("initial-{name}.png")))
            .unwrap();
    }
    ui.set_now_track_id("fixture-track".into());
    for page in ["history", "search", "appearance", "now"] {
        ui.set_page_kind(page.into());
        for ((style, name), expected) in styles.into_iter().zip(&rendered) {
            ui.set_seekbar_style(style);
            let current = frame(ui);
            let painted =
                image::imageops::crop_imm(&current, x, y, right - x, bottom - y).to_image();
            assert!(
                painted == *expected,
                "{name}: page {page} changed the shared seekbar paint"
            );
        }
    }
    ui.set_page_kind("history".into());
    ui.set_seekbar_style(Ribbon);
    for (track, binding, duration) in [
        ("next-track", "fixture-visit", 240.0),
        ("fixture-track", "next-visit", 240.0),
        ("fixture-track", "fixture-visit", 0.0),
    ] {
        ui.set_now_track_id(track.into());
        ui.set_loudness_source_token(binding.into());
        ui.set_duration(duration);
        let fallback = frame(ui);
        assert_eq!(ui.get_seekbar_style(), Ribbon);
        ui.set_dock_waveform(Default::default());
        assert!(
            frame(ui) == fallback,
            "outdated waveform painted for {track} {binding} {duration}"
        );
        ui.set_dock_waveform(waveform.clone());
    }
    ui.set_now_track_id("fixture-track".into());
    ui.set_loudness_source_token("fixture-visit".into());
    ui.set_duration(220.0);
    let mismatch = frame(ui);
    assert_eq!(ui.get_waveform().row_count(), 0);
    assert_eq!(ui.get_seekbar_style(), Ribbon);
    ui.set_seekbar_style(Plain);
    assert!(
        frame(ui) == mismatch,
        "confirmed duration mismatch must paint Plain"
    );
    ui.set_duration(240.0);
    ui.set_page_kind("now".into());
    ui.set_seekbar_style(Plain);
    for _ in 0..32 {
        if *frame(ui).get_pixel(thumb_x, SEEK_Y) == FOCUS {
            break;
        }
        press(ui, Key::Tab);
    }
    for ((style, name), resting) in styles.into_iter().zip(rendered) {
        ui.set_seekbar_style(style);
        let focused = frame(ui);
        assert_eq!(
            has_thumb(&focused, FOCUS),
            style == Plain,
            "{name}: unexpected focused thumb state"
        );
        let differs = |px, py| resting.get_pixel(px - x, py - y) != focused.get_pixel(px, py);
        assert!(
            points([x, y, thumb_x - 8, bottom]).any(|(px, py)| differs(px, py)),
            "{name}: focus did not recolor the played waveform or track"
        );
        assert!(
            points([thumb_x + 8, y, right, bottom]).all(|(px, py)| !differs(px, py)),
            "{name}: focus changed paint beyond the playback position"
        );
    }
    press(ui, Key::Tab);
    ui.set_seekbar_style(CapsuleBars);
    println!(
        "PASS six dock forms across History, Search, Settings and Now Playing; Plain-only thumb, focus and stale waveform fallback"
    );
}

fn check_timeline(ui: &AppWindow, frames: &Path, label: &str, crop: Crop) -> u32 {
    ui.set_elapsed(96.0);
    let focused = focus(ui, frames, label, crop, PRIMARY, false);
    // Start the drag just inside the right edge of the played region.
    let drag_x = ink(&focused, crop, FOCUS)
        .into_iter()
        .map(|(x, _)| x)
        .max()
        .unwrap()
        - 4;
    press(ui, Key::RightArrow);
    assert!(
        (ui.get_elapsed() - 97.0).abs() < 0.01,
        "{label}: Right did not commit a seek"
    );
    drag(ui, frames, label, crop, drag_x as f32, SEEK_Y as f32, 50.0);
    assert!(
        ui.get_elapsed() > 107.0,
        "{label}: drag did not commit a seek"
    );
    press(ui, Key::Tab);
    println!("PASS {label}: arrow and drag seek");
    drag_x
}

fn check_seek_preview(ui: &AppWindow) {
    let seeks = std::rc::Rc::new(std::cell::Cell::new(0));
    let observed = seeks.clone();
    ui.on_seek(move |_| observed.set(observed.get() + 1));
    ui.set_can_seek(true);
    ui.set_elapsed(96.);
    ui.set_media_track_token("visit-1".into());
    let clock = |ui: &AppWindow| image::imageops::crop_imm(&frame(ui), 350, 638, 50, 22).to_image();
    let initial = clock(ui);
    let position = LogicalPosition::new(730., SEEK_Y as f32);
    let window = ui.window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: Left,
    });
    let preview = clock(ui);
    assert_ne!(initial, preview, "elapsed clock did not preview the target");
    ui.set_elapsed(97.);
    assert_eq!(clock(ui), preview, "playback tick interrupted the preview");
    assert_eq!(seeks.get(), 0, "pointer press committed before release");

    // Same track, duration and artwork, but a different queue occurrence.
    ui.set_media_track_token("visit-2".into());
    ui.set_elapsed(96.);
    assert_eq!(clock(ui), initial, "new occurrence kept a stale preview");
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: Left,
    });
    assert_eq!(seeks.get(), 0, "old drag sought the new occurrence");
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: Left,
    });
    assert_eq!(seeks.get(), 1, "fresh seek did not commit exactly once");
    println!("PASS seek preview survives ticks and retires on a new occurrence");
}

// Synthetic controller views, not a live socket or an audio clock. Drive the
// real dock button, then deliver a separate simulated ownership grant.
fn capture_timeline(ui: &AppWindow, frames: std::path::PathBuf) {
    // Yield to Slint between consecutive samples, even during the click.
    // Use fixed fixture time, independent of PNG encoding or render speed.
    fn advance(mut step: impl FnMut() -> bool + 'static) {
        if step() {
            Timer::single_shot(Duration::from_secs_f64(1. / 60.), move || advance(step));
        } else {
            slint::quit_event_loop().unwrap();
        }
    }
    use std::{cell::Cell, io::Write, rc::Rc};
    let mut events = std::fs::File::create(frames.join("events.tsv")).unwrap();
    writeln!(
        events,
        "frame\tfixture_ms\tposition_s\tplaying\twants_pause\ttoggles\tdownload_bins\tmeasured_bins\tevent"
    )
    .unwrap();
    let toggles = Rc::new(Cell::new(0));
    let count = toggles.clone();
    ui.on_toggle_play(move || count.set(count.get() + 1));
    let downloading = || ModelRc::new(VecModel::from(vec![0.5; seekbar::DISPLAY_BINS]));
    let ready = ui.get_dock_waveform();
    ui.set_queue_rows(ModelRc::new(VecModel::from(vec![QueueRow {
        key: "1".into(),
        track_id: ui.get_now_track_id(),
        title: ui.get_now_title(),
        current: true,
        ..Default::default()
    }])));
    ui.set_lyrics_track_id(ui.get_now_track_id());
    ui.set_lyrics_status("No lyrics available.".into());
    ui.set_dock_waveform(Default::default());
    ui.set_output_name("Mobile".into());
    ui.set_output_glyph("mobile-output".into());
    ui.set_playing(true);
    ui.set_wants_pause(true);
    ui.set_elapsed(83.0);
    let position = LogicalPosition::new(640., 614.);
    let weak = ui.as_weak();
    let mut tick = 0;
    let mut index = 0;
    advance(move || {
        let ui = weak.unwrap();
        let event = match tick {
            0 => "Mobile playing; waveform pending",
            30 => {
                ui.set_elapsed(83.5);
                ui.set_download_rail(downloading());
                "Mobile waveform downloading"
            }
            60 => {
                ui.set_elapsed(84.0);
                ui.set_download_rail(Default::default());
                ui.set_dock_waveform(DockWaveform {
                    track_id: ready.track_id.clone(),
                    binding: ready.binding.clone(),
                    unavailable: true,
                    ..Default::default()
                });
                "Settled unavailable; Plain rail"
            }
            90 => {
                ui.set_playing(false);
                ui.set_wants_pause(false);
                ui.set_player_status("Playback could not start on the selected device.".into());
                "Mobile failed; checkpoint retained"
            }
            120 => "Failure held; no automatic recovery",
            150 => {
                ui.set_player_status(Default::default());
                ui.set_output_name("Output disconnected".into());
                ui.set_output_glyph("neutral-output".into());
                "Mobile left; lease reserved"
            }
            180 => "Disconnected; no selection or playback",
            205 => {
                ui.window()
                    .dispatch_event(WindowEvent::PointerMoved { position });
                "Hover Play"
            }
            208 => {
                ui.window().dispatch_event(WindowEvent::PointerPressed {
                    position,
                    button: Left,
                });
                "Pointer down on Play"
            }
            217 => {
                ui.window().dispatch_event(WindowEvent::PointerReleased {
                    position,
                    button: Left,
                });
                "Pointer release; one Resume requested, awaiting grant"
            }
            224 => {
                ui.window().dispatch_event(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(5., 5.),
                });
                "Pointer leaves; awaiting grant"
            }
            232 => {
                ui.set_output_glyph("desktop-output".into());
                ui.set_output_name("This desktop".into());
                ui.set_wants_pause(true);
                ui.set_loudness_source_token("desktop-binding".into());
                ui.set_dock_waveform(Default::default());
                "Desktop grant; new binding pending, not Playing"
            }
            238 => {
                ui.set_download_rail(downloading());
                "Desktop waveform downloading"
            }
            246 => {
                ui.set_playing(true);
                "Desktop started at checkpoint; still downloading"
            }
            276 => {
                ui.set_elapsed(84.5);
                ui.set_download_rail(Default::default());
                ui.set_dock_waveform(DockWaveform {
                    binding: ui.get_loudness_source_token(),
                    ..ready.clone()
                });
                "Settled ready; verified waveform"
            }
            306 | 336 | 366 => {
                ui.set_elapsed(84. + (tick - 246) as f32 / 60.);
                "Desktop playing"
            }
            28..=32 | 58..=62 | 202..=252 | 274..=278 => "hold",
            _ => {
                tick += 1;
                return true;
            }
        };
        assert_eq!(toggles.get(), i32::from(tick >= 217));
        assert_eq!(ui.get_seekbar_style(), PlaybackSeekStyle::CapsuleBars);
        let file = format!("{index:03}.png");
        frame(&ui).save(frames.join(&file)).unwrap();
        writeln!(
            events,
            "{file}\t{:.3}\t{}\t{}\t{}\t{}\t{}\t{}\t{event}",
            tick as f64 * 1000. / 60.,
            ui.get_elapsed(),
            ui.get_playing(),
            ui.get_wants_pause(),
            toggles.get(),
            ui.get_download_rail().row_count(),
            ui.get_waveform().row_count()
        )
        .unwrap();
        index += 1;
        tick += 1;
        if tick == 367 {
            println!("PASS synthetic waveform and recovery timeline; one Resume click");
        }
        tick <= 366
    });
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let frames = std::path::PathBuf::from(args.next().expect("new frame directory"));
    let mode = args.next();
    let narrow = mode.as_ref().is_some_and(|arg| arg == "--narrow");
    let timeline = mode.is_some_and(|arg| arg == "--timeline");
    let width = if narrow { 950 } else { 1280 };
    std::fs::create_dir(&frames)?;
    let ui = AppWindow::new()?;
    queue_view::install(&ui);
    ui.set_inspection_width(width as f32);
    ui.set_inspection_height(685.0);
    ui.set_page_kind("now".into());
    ui.set_signed_in(true);
    ui.set_can_control(true);
    ui.set_remote_controls(true);
    ui.set_can_seek(true);
    ui.set_now_track_id("fixture-track".into());
    ui.set_now_title("Synthetic track".into());
    ui.set_duration(240.0);
    ui.set_elapsed(96.0);
    ui.set_local_volume(0.65);
    ui.set_loudness_source_token("fixture-visit".into());
    // A full-scale transient in every slice would flatten a max-only reduction.
    let mut bins = [0; 2048];
    for (i, slice) in bins.chunks_mut(16).enumerate() {
        let swell = (0.5 + 0.5 * (i as f32 * 0.18).sin()).powi(3);
        slice.fill((swell * (0.76 + 0.04 * (i % 7) as f32) * 255.0).round() as u8);
        slice[0] = 255;
    }
    ui.set_dock_waveform(DockWaveform {
        track_id: ui.get_now_track_id(),
        binding: ui.get_loudness_source_token(),
        unavailable: false,
        min_seconds: 239.75,
        max_seconds: 240.25,
        samples: ModelRc::new(VecModel::from(seekbar::timeline_levels(&bins))),
    });
    let weak = ui.as_weak();
    ui.on_seek(move |position| weak.unwrap().set_elapsed(position));
    let weak = ui.as_weak();
    // Match Desktop: adjusting the level does not change the separate mute flag.
    ui.on_local_volume_change(move |level| weak.unwrap().set_local_volume(level));
    let weak = ui.as_weak();
    Timer::single_shot(Duration::from_millis(300), move || {
        let ui = weak.unwrap();
        assert_eq!(frame(&ui).dimensions(), (width, 685));
        if timeline {
            capture_timeline(&ui, frames);
            return;
        }
        let dock = if narrow { [235, 637, 715, 665] } else { DOCK };
        check_styles(&ui, &frames, dock);
        if narrow {
            slint::quit_event_loop().unwrap();
            return;
        }
        check_timeline(&ui, &frames, "now-dock-waveform", DOCK);
        ui.set_page_kind("history".into());
        ui.set_seekbar_style(PlaybackSeekStyle::Plain);
        let thumb_x = check_timeline(&ui, &frames, "dock", DOCK);
        let unmuted = focus(&ui, &frames, "volume", VOLUME, PRIMARY, false);
        press(&ui, Key::RightArrow);
        assert!(
            (ui.get_local_volume() - 0.7).abs() < 0.001,
            "volume: Right did not step by 5%"
        );
        drag(&ui, &frames, "volume", VOLUME, 1222.0, 623.0, -40.0);
        assert!(
            ui.get_local_volume() < 0.50,
            "volume: drag did not change the level"
        );
        press(&ui, Key::Tab);
        println!("PASS volume: arrow and drag adjustment");
        ui.set_local_volume(0.65);
        ui.set_local_muted(true);
        let muted = focus(&ui, &frames, "muted-volume", VOLUME, MUTED, false);
        assert!(ui.get_local_muted());
        assert!(
            points(MUTE_BUTTON).any(|(x, y)| unmuted.get_pixel(x, y) != muted.get_pixel(x, y)),
            "muted volume lost its separate visible mute indicator"
        );
        press(&ui, Key::Tab);
        ui.set_local_volume(0.0);
        ui.set_local_muted(false);
        focus(&ui, &frames, "zero-volume", VOLUME, PRIMARY, true);
        assert!(!ui.get_local_muted());
        press(&ui, Key::Tab);
        ui.set_local_muted(true);
        focus(&ui, &frames, "muted-zero-volume", VOLUME, MUTED, true);
        press(&ui, Key::Tab);
        ui.set_elapsed(96.0);
        ui.set_can_seek(false);
        let disabled = frame(&ui);
        disabled.save(frames.join("disabled-dock.png")).unwrap();
        assert_eq!(
            *disabled.get_pixel(thumb_x, SEEK_Y),
            MUTED,
            "disabled seek thumb lost its muted styling"
        );
        for _ in 0..25 {
            press(&ui, Key::Tab);
            assert!(
                ink(&frame(&ui), DOCK, FOCUS).is_empty(),
                "disabled seek took focus"
            );
        }
        println!("PASS disabled dock timeline: muted thumb and skipped by Tab");
        check_seek_preview(&ui);
        slint::quit_event_loop().unwrap();
    });
    ui.run()?;
    Ok(())
}
