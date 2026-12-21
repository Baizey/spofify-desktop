//! Headless native rail acceptance: playlist_mix_preview OUTPUT_DIR.
//! Uses the production Slint window, keyboard and pointer dispatch, no display
//! server, audio device, account credentials or network connection. Exercises
//! cover Play, row dragging, hover/Tab actions and keyboard insertion markers.
use slint::{
    ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, SharedString, VecModel,
    platform::{
        self, Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::MinimalSoftwareWindow,
    },
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use spofify_ui::*;
#[path = "../src/playlist_view.rs"]
mod playlist_view;

struct Headless(Rc<MinimalSoftwareWindow>, Rc<Cell<Duration>>);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.1.get()
    }
}

fn row(id: &str, title: &str, depth: i32, count: i32, saved: bool) -> RailPlaylist {
    let folder = id.starts_with("f:");
    RailPlaylist {
        key: id.into(),
        id: id.strip_prefix("p:").unwrap_or("").into(),
        title: title.into(),
        count: if folder {
            count.to_string()
        } else {
            format!("{count} songs")
        }
        .into(),
        depth,
        folder,
        expanded: id == "f:road",
        actions: ModelRc::new(VecModel::from(if folder {
            vec![
                "subfolder".into(),
                "rename-folder".into(),
                "reorder".into(),
                "dissolve".into(),
            ]
        } else {
            vec!["queue".into(), "reorder".into()]
        })),
        offline: PlaylistListOffline {
            mark: if saved {
                PlaylistOfflineMark::Saved
            } else {
                PlaylistOfflineMark::None
            },
            ..Default::default()
        },
        ..Default::default()
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = PathBuf::from(std::env::args_os().nth(1).expect("output directory"));
    std::fs::create_dir_all(&dir)?;
    let window = MinimalSoftwareWindow::new(Default::default());
    let clock = Rc::new(Cell::new(Duration::ZERO));
    platform::set_platform(Box::new(Headless(window.clone(), clock.clone())))?;
    let tick = || {
        clock.set(clock.get() + Duration::from_millis(10));
        platform::update_timers_and_animations();
    };
    let ui = AppWindow::new()?;
    playlist_view::install(&ui);
    ui.set_signed_in(true);
    ui.set_page_kind("playlist-manual".into());
    ui.set_page_title("Night Drive".into());
    ui.set_active_playlist("night".into());
    ui.set_rail_playlists(ModelRc::new(VecModel::from(vec![
        row("p:night", "Night Drive", 0, 21, true),
        row("f:road", "Road trips", 0, 4, false),
        row("f:dark", "After dark", 1, 2, false),
        row("p:home", "Driving Home", 1, 37, true),
        row("p:weekend", "Weekend Mix", 1, 121, false),
        row("p:hours", "After Hours", 0, 9, true),
        row("f:focus", "Focus", 0, 2, false),
        row("p:city", "City Lights", 0, 23, false),
        row("p:ambient", "Ambient Rotation", 0, 16, true),
        row("p:fresh", "Fresh Finds", 0, 51, false),
    ])));
    let art = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets");
    ui.global::<PlaylistArt>()
        .set_images(ModelRc::new(VecModel::from(vec![PlaylistImage {
            id: "night".into(),
            cover: slint::Image::load_from_path(&art.join("playlist-covers/drive.png"))?,
            banner: slint::Image::load_from_path(&art.join("playlist-banners/drive.png"))?,
        }])));
    ui.set_rail_count(11);
    ui.set_rail_can_create(true);
    ui.set_rail_account("1".into());
    ui.set_rail_scope("1:fixture".into());
    ui.set_rail_editable(true);
    let edits = Rc::new(RefCell::new(Vec::new()));
    let received = edits.clone();
    ui.on_rail_edit(move |_, op, key, value| {
        received
            .borrow_mut()
            .push((op.to_string(), key.to_string(), value.to_string()));
    });
    let actions = Rc::new(RefCell::new(Vec::new()));
    let received = actions.clone();
    ui.on_rail_playlist_action(move |id, _, op| {
        received.borrow_mut().push((id.to_string(), op.to_string()));
    });
    ui.show()?;
    window.set_size(PhysicalSize::new(1280, 940));
    let capture = |name: &str| {
        platform::update_timers_and_animations();
        let pixels = ui.window().take_snapshot().expect("native render");
        image::save_buffer(
            dir.join(format!("{name}.png")),
            pixels.as_bytes(),
            pixels.width(),
            pixels.height(),
            image::ColorType::Rgba8,
        )
        .unwrap();
        pixels
    };
    let marker = |name| {
        let pixels = capture(name);
        // Both horizontal scanlines must survive clipping by the scroll view.
        let lines = pixels
            .as_slice()
            .chunks_exact(pixels.width() as usize)
            .filter(|row| {
                row[72..184]
                    .iter()
                    .all(|p| (p.r, p.g, p.b) == (102, 227, 180))
            })
            .count();
        assert_eq!(lines, 2, "{name}: insertion line clipped");
    };
    let point = |x, y| LogicalPosition::new(x, y);
    let hover = |position| window.dispatch_event(WindowEvent::PointerMoved { position });
    let button = PointerEventButton::Left;
    let press = |position| {
        hover(position);
        window.dispatch_event(WindowEvent::PointerPressed { button, position });
    };
    let release =
        |position| window.dispatch_event(WindowEvent::PointerReleased { button, position });
    let key = |k: Key| {
        let text: SharedString = k.into();
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
    };
    let first = point(110., 326.);
    let cover = point(38., 326.);
    let more = point(193., 326.);
    let folder = point(110., 374.);
    capture("rail");
    hover(cover);
    capture("hover-cover");
    press(cover);
    release(cover);
    tick();
    assert_eq!(actions.take(), [("night".into(), "play".into())]);
    press(cover);
    release(cover);
    tick();
    assert!(actions.take().is_empty(), "double-click replayed the cover");
    hover(point(300., 326.));
    key(Key::Tab);
    capture("keyboard-cover");
    key(Key::Return);
    assert_eq!(actions.take(), [("night".into(), "play".into())]);
    key(Key::Tab);
    capture("keyboard-more");
    key(Key::Return);
    key(Key::Home);
    key(Key::Return);
    assert_eq!(actions.take(), [("night".into(), "queue".into())]);
    press(more);
    release(more);
    capture("actions");
    key(Key::End);
    key(Key::Return);
    key(Key::DownArrow);
    key(Key::Return);
    assert_eq!(
        edits.take(),
        [("inside".into(), "p:night".into(), "f:road".into())]
    );
    press(cover);
    hover(folder);
    release(folder);
    tick();
    assert!(
        actions.take().is_empty(),
        "dragging the cover must not play"
    );
    assert_eq!(
        edits.take(),
        [("inside".into(), "p:night".into(), "f:road".into())]
    );
    // Neither the heading nor a folder should append its own children.
    let heading = point(90., 235.);
    press(first);
    hover(heading);
    release(heading);
    let child = point(110., 418.);
    press(child);
    hover(folder);
    release(folder);
    assert!(edits.take().is_empty());
    key(Key::Space);
    key(Key::UpArrow);
    key(Key::Return);
    assert_eq!(
        edits.take(),
        [("before".into(), "f:dark".into(), "f:road".into())]
    );
    key(Key::UpArrow);
    tick();
    key(Key::Space);
    key(Key::Home);
    marker("keyboard-home");
    key(Key::Return);
    assert_eq!(
        edits.take(),
        [("before".into(), "f:road".into(), "p:night".into())]
    );
    press(first);
    capture("press");
    hover(folder);
    capture("drop");
    release(folder);
    assert_eq!(
        edits.take(),
        [("inside".into(), "p:night".into(), "f:road".into())]
    );
    key(Key::Space);
    key(Key::DownArrow);
    capture("keyboard");
    key(Key::Escape);
    assert!(edits.take().is_empty());
    // In a shorter viewport, moving back to Before Driving Home must scroll
    // upward far enough to include the preceding gap as well as the row.
    window.set_size(PhysicalSize::new(1280, 790));
    tick();
    key(Key::Space);
    key(Key::End);
    marker("keyboard-end");
    for _ in 0..9 {
        key(Key::UpArrow);
    }
    marker("keyboard-before");
    key(Key::Escape);
    assert!(edits.take().is_empty());
    // Escape returns to the offscreen source, ready to lift again.
    key(Key::Space);
    key(Key::End);
    key(Key::Return);
    window.set_size(PhysicalSize::new(1280, 940));
    tick();
    assert_eq!(
        edits.take(),
        [("after".into(), "p:night".into(), "p:fresh".into())]
    );
    // The toolbar replaces the filters during a drag. Its cancel target
    // must not be interpreted as dropping on the top-level heading.
    let sort = point(193., 274.);
    press(first);
    hover(sort);
    release(sort);
    assert!(edits.take().is_empty());
    press(sort);
    release(sort);
    capture("sort");
    key(Key::Home);
    key(Key::Return);
    assert_eq!(edits.take(), [("sort".into(), "".into(), "Name".into())]);
    ui.set_rail_order("Name".into());
    press(first);
    hover(folder);
    release(folder);
    assert!(edits.take().is_empty());
    ui.set_rail_order("Custom order".into());
    let saved = point(50., 274.);
    press(saved);
    release(saved);
    assert_eq!(edits.take(), [("filter".into(), "Saved".into(), "".into())]);
    press(first);
    hover(folder);
    release(folder);
    assert!(edits.take().is_empty());
    press(saved);
    release(saved);
    assert_eq!(edits.take(), [("filter".into(), "".into(), "".into())]);
    // The same focused control can select and clear. Tab switches facets, not sort.
    key(Key::Space);
    assert_eq!(edits.take(), [("filter".into(), "Saved".into(), "".into())]);
    key(Key::Tab);
    key(Key::Return);
    assert_eq!(edits.take(), [("filter".into(), "Rules".into(), "".into())]);
    key(Key::Return);
    assert_eq!(edits.take(), [("filter".into(), "".into(), "".into())]);
    let search = point(161., 235.);
    press(search);
    release(search);
    capture("search");
    key(Key::Escape);
    assert_eq!(edits.take(), [("filter".into(), "".into(), "".into())]);
    ui.set_manual_offline(true);
    capture("offline");
    press(first);
    hover(folder);
    release(folder);
    assert!(edits.take().is_empty());
    window.set_size(PhysicalSize::new(760, 640));
    capture("compact");
    hover(point(24., 227.));
    capture("compact-hover");
    Ok(())
}
