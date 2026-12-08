//! Synthetic compact Now Playing screenshots and synchronous stale-label checks.
//! Run under a local software compositor; argument is an empty evidence directory.

use std::{path::PathBuf, time::Duration};

use image::RgbaImage;
use slint::{ComponentHandle, Timer};

slint::include_modules!();

fn save(ui: &AppWindow, path: PathBuf) {
    let pixels = ui
        .window()
        .take_snapshot()
        .expect("native software snapshot");
    RgbaImage::from_raw(pixels.width(), pixels.height(), pixels.as_bytes().to_vec())
        .unwrap()
        .save(path)
        .unwrap();
}

fn measurement(binding: &str) -> TrackLoudness {
    TrackLoudness {
        binding: binding.into(),
        text: "−12.4 LUFS".into(),
        min_seconds: 91.75,
        max_seconds: 92.25,
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let evidence = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("need evidence directory")?,
    );
    let ui = AppWindow::new()?;
    ui.set_inspection_width(1080.0);
    ui.set_inspection_height(700.0);
    ui.set_signed_in(true);
    ui.set_page_kind("now".into());
    ui.set_now_track_id("tone".into());
    ui.set_now_title("Synthetic tone".into());
    ui.set_now_detail("Fixture artist".into());
    ui.set_now_album_name("Fixture album".into());
    ui.set_duration(92.0);
    ui.set_loudness_source_token("output-a:occurrence-a".into());
    ui.set_track_loudness(measurement("output-a:occurrence-a"));
    let weak = ui.as_weak();
    Timer::single_shot(Duration::from_millis(300), move || {
        let ui = weak.unwrap();
        assert_eq!(ui.get_current_track_loudness(), "−12.4 LUFS");
        save(&ui, evidence.join("available.png"));
        ui.set_duration(170.0);
        assert!(ui.get_current_track_loudness().is_empty());
        ui.set_duration(92.0);
        ui.set_loudness_source_token("output-b:occurrence-a".into());
        assert!(ui.get_current_track_loudness().is_empty());
        ui.set_loudness_source_token("output-b:occurrence-b".into());
        ui.set_track_loudness(measurement("output-b:occurrence-a"));
        assert!(ui.get_current_track_loudness().is_empty());
        ui.set_track_loudness(measurement("output-b:occurrence-b"));
        assert_eq!(ui.get_current_track_loudness(), "−12.4 LUFS");
        ui.set_manual_offline(true);
        assert!(ui.get_current_track_loudness().is_empty());
        ui.set_track_loudness(TrackLoudness::default());
        ui.set_manual_offline(false);
        assert!(ui.get_current_track_loudness().is_empty());
        Timer::single_shot(Duration::from_millis(150), move || {
            save(&ui, evidence.join("absent.png"));
            slint::quit_event_loop().unwrap();
        });
    });
    ui.run()?;
    Ok(())
}
