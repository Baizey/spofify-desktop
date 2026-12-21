//! Dispatch real input to the production window without a display or account.
use crate::{AppWindow, BrowseRow, PlaylistActions, playlist_view, queue_view, spotlight};
use slint::{
    ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, SharedString, VecModel,
    platform::{
        self, Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::MinimalSoftwareWindow,
    },
};
use std::{cell::RefCell, rc::Rc};

struct Headless(Rc<MinimalSoftwareWindow>);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn queue_readiness_follows_the_playback_source_without_refreshing_rows() {
    let window = MinimalSoftwareWindow::new(Default::default());
    platform::set_platform(Box::new(Headless(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    playlist_view::install(&ui);
    queue_view::install(&ui);
    spotlight::install(&ui);
    ui.set_signed_in(true);
    ui.set_browse_local_audio(true);
    ui.set_manual_offline(true);
    let actions = || ModelRc::new(VecModel::from(vec!["play".into(), "queue".into()]));
    let events = Rc::new(RefCell::new(Vec::new()));
    let log = events.clone();
    ui.on_page_action(move |op, _| log.borrow_mut().push(op.to_string()));
    let log = events.clone();
    ui.on_row_action(move |op, index| log.borrow_mut().push(format!("{op}:{index}")));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(960, 1080));
    let click = |x, y| {
        platform::update_timers_and_animations();
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { button, position });
        window.dispatch_event(WindowEvent::PointerReleased { button, position });
    };
    let key = |k: Key| {
        let text: SharedString = k.into();
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
    };

    ui.set_page_actions(actions());
    for page in ["artist", "album"] {
        ui.set_page_kind(page.into());
        ui.set_saved_queue_enabled(false);
        click(475., 223.); // Play must still work when detached.
        click(600., 223.);
        assert_eq!(events.take(), ["play"], "{page}");
        ui.set_saved_queue_enabled(true);
        click(600., 223.);
        assert_eq!(events.take(), ["queue"], "{page}");
    }

    // A retained album has no local admission just because the engine is ready.
    ui.set_browse_local_audio(false);
    click(600., 223.);
    assert!(events.take().is_empty());
    ui.set_browse_local_audio(true);
    ui.set_page_actions(Default::default());
    ui.set_page_kind("search".into());
    ui.set_browse_rows(ModelRc::new(VecModel::from(vec![BrowseRow {
        kind: "album".into(),
        title: "Coast".into(),
        playable: true,
        can_open: true,
        actions: actions(),
        ..Default::default()
    }])));
    // Detaching while Add to queue is highlighted must not dispatch the old
    // action or silently turn Return into a different menu choice.
    click(901., 215.);
    key(Key::End);
    ui.set_saved_queue_enabled(false);
    platform::update_timers_and_animations();
    key(Key::Return);
    assert!(events.take().is_empty());
    key(Key::Escape);

    // The local entity menu keeps Play. Reattaching restores queue for the
    // same source index; online actions don't use the local readiness gate.
    for (local, ready, expected) in [
        (true, false, "play:0"),
        (true, true, "queue:0"),
        (false, false, "queue:0"),
    ] {
        ui.set_browse_local_audio(local);
        ui.set_manual_offline(local);
        ui.set_saved_queue_enabled(ready);
        click(901., 215.);
        key(Key::End);
        key(Key::Return);
        assert_eq!(events.take(), [expected]);
    }

    ui.set_page_kind("playlist-manual".into());
    ui.set_active_playlist("mix".into());
    ui.set_playlist_actions(PlaylistActions {
        play: true,
        queue: true,
        ..Default::default()
    });
    ui.set_browse_local_audio(true);
    ui.set_manual_offline(true);
    ui.set_browse_rows(ModelRc::new(VecModel::from(vec![BrowseRow {
        kind: "track".into(),
        title: "Tide".into(),
        track_id: "track".into(),
        playable: true,
        actions: ModelRc::new(VecModel::from(vec!["queue".into()])),
        ..Default::default()
    }])));
    click(420., 268.);
    click(913., 338.);
    key(Key::Return);
    assert!(!events.take().iter().any(|op| op.starts_with("queue")));
    ui.set_saved_queue_enabled(true);
    click(420., 268.);
    click(913., 338.);
    key(Key::Return);
    assert_eq!(events.take(), ["queue", "queue:0"]);

    // At minimum width the two icon-only actions must stay distinct.
    ui.set_manual_offline(false);
    ui.set_browse_local_audio(false);
    ui.set_saved_queue_enabled(false);
    ui.set_playlist_add_songs(true);
    ui.set_playlist_order_scope("revision".into());
    window.set_size(PhysicalSize::new(480, 660));
    click(270., 212.);
    click(413., 212.);
    assert_eq!(events.take(), ["queue", "add-songs"]);
}
