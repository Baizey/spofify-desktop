//! Headless native rail acceptance: playlist_mix_preview OUTPUT_DIR.
//! Uses the production Slint window, keyboard and pointer dispatch, no display
//! server, audio device, account credentials or network connection.
use slint::{
    ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, SharedString, VecModel,
    platform::{
        self, Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::MinimalSoftwareWindow,
    },
};
use std::{cell::RefCell, path::PathBuf, rc::Rc};

slint::include_modules!();
#[path = "../src/playlist_view.rs"]
mod playlist_view;

struct Headless(Rc<MinimalSoftwareWindow>);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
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
    platform::set_platform(Box::new(Headless(window.clone())))?;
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
    let folder = point(110., 374.);
    capture("rail");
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
    key(Key::Space);
    key(Key::End);
    key(Key::Return);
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
    let saved = point(82., 274.);
    press(saved);
    release(saved);
    assert_eq!(edits.take(), [("filter".into(), "Saved".into(), "".into())]);
    press(first);
    hover(folder);
    release(folder);
    assert!(edits.take().is_empty());
    let all = point(33., 274.);
    press(all);
    release(all);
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
    Ok(())
}
