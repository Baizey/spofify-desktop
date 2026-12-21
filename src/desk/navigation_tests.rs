use super::{tests::sidebar_fixture, *};
use crate::{ApiTokens, TokenPage};
use slint::{
    LogicalPosition, PhysicalSize, SharedString,
    platform::{
        self, Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::MinimalSoftwareWindow,
    },
};
use std::{cell::Cell, rc::Rc};

fn send(b: &mut Browser, intent: Intent) {
    b.input(Input {
        epoch: 7,
        generation: b.generation,
        intent,
        catalog_position: None,
        title_origin: None,
    });
}

#[tokio::test]
async fn track_save_outlives_page_reads_without_taking_over_search() {
    let (_hub, mut desk) = sidebar_fixture(Route::Album("source".into()));
    let b = &mut desk.browser;
    // No item: running this exact job returns a validation error before disk or network.
    b.page = Arc::new(Page {
        kind: "album".into(),
        rows: vec![Default::default()],
        ..Default::default()
    });
    b.cache.put(Route::Offline, Arc::default());
    b.task = Some(tokio::spawn(std::future::pending()));
    b.continuation.loading = true;
    let source = b.serial;
    send(b, Intent::Row("save".into(), 0));
    assert!(b.track_save.is_some() && !b.writing && b.task.is_some() && b.continuation.loading);
    assert_eq!(b.serial, source);
    send(b, Intent::Navigate("settings".into()));
    assert_eq!(b.route, Route::Appearance);
    for query in ["ni", "night"] {
        send(b, Intent::Search(query.into()));
    }
    let search = b.serial;
    assert!(b.task.is_some() && b.busy);
    let result = TrackSave::wait(&mut b.track_save).await;
    assert_eq!(
        result.unwrap_err().message,
        "This item is not a saved track."
    );
    b.track_saved(result);
    assert_eq!(b.serial, search);
    assert_eq!(b.route, Route::Search("night".into()));
    assert!(b.task.is_some() && b.busy && !b.error && b.message.is_empty());
    assert!(!b.cache.get(&Route::Offline).unwrap().1);
    b.visit(Navigation::Back);
    assert_eq!(b.route, Route::Appearance);
}

#[tokio::test]
async fn track_save_reports_failure_at_source_and_is_cancelled_with_access() {
    let (_hub, mut desk) = sidebar_fixture(Route::Album("source".into()));
    let b = &mut desk.browser;
    b.save_track(b.access.clone().unwrap(), Default::default());
    let result = TrackSave::wait(&mut b.track_save).await;
    b.track_saved(result);
    assert!(b.error && !b.message.is_empty());
    b.track_save = Some(TrackSave {
        source: b.serial,
        mode: 0,
        task: tokio::spawn(std::future::pending()),
    });
    let handle = b.track_save.as_ref().unwrap().task.abort_handle();
    b.access_changed(None);
    tokio::task::yield_now().await;
    assert!(handle.is_finished() && b.track_save.is_none());
    assert!(!b.error && b.message.is_empty());
}

#[tokio::test]
async fn completing_a_save_cannot_finish_a_newer_write_or_steal_back() {
    let playlist = Route::Playlist("mix".into());
    let (_hub, mut desk) = sidebar_fixture(playlist.clone());
    let b = &mut desk.browser;
    let search = Route::Search("song".into());
    b.trail.visit(&search, &playlist);
    b.track_save = Some(TrackSave {
        source: b.serial,
        mode: 0,
        task: tokio::spawn(async { Ok(()) }),
    });
    send(b, Intent::Search("song".into()));
    assert_eq!(b.route, search);
    b.writing = true;
    let result = TrackSave::wait(&mut b.track_save).await;
    b.track_saved(result);
    assert!(b.writing && b.message.is_empty());
    assert_eq!(b.trail.pop(), Some(playlist));
    assert_eq!(b.trail.pop(), Some(search));
    b.cancel();
}

#[tokio::test]
async fn reserved_playlist_watch_keeps_only_the_last_edit_until_release() {
    let (_hub, mut desk) = sidebar_fixture(Route::Appearance);
    let b = &mut desk.browser;
    send(
        b,
        Intent::Rail {
            id: "mix".into(),
            revision: rail::fixture_revision(b),
            op: "pin-playlist".into(),
        },
    );
    for query in ["a", "ab", ""] {
        send(b, Intent::Search(query.into()));
        b.resume_search();
        assert!(b.saving_from_rail());
        assert_eq!(b.route, Route::Playlist("mix".into()));
    }
    b.personal_due = Some(tokio::time::Instant::now());
    b.personal_timeout();
    assert!(b.error && !b.saving_from_rail());
    b.resume_search();
    assert_eq!(b.route, Route::Search(Default::default()));
    b.visit(Navigation::Back);
    b.resume_search();
    assert_eq!(b.route, Route::Playlist("mix".into()));
}

#[tokio::test]
async fn deferred_edits_preserve_kind_and_never_cross_mode_or_account() {
    let original = Route::Search(SearchRoute {
        query: "old".into(),
        kind: Some(CatalogKind::Artist),
    });
    for interruption in ["none", "mode", "epoch", "logout"] {
        let (_hub, mut desk) = sidebar_fixture(original.clone());
        let b = &mut desk.browser;
        b.writing = true;
        for query in ["new", "newest"] {
            send(b, Intent::Search(query.into()));
        }
        match interruption {
            "mode" => {
                let session = &b.access.as_ref().unwrap().session;
                session.set_offline(true);
                session.set_offline(false);
            }
            "epoch" => b.epoch.store(8, Ordering::SeqCst),
            "logout" => b.access_changed(None),
            _ => (),
        }
        b.writing = false;
        b.resume_search();
        assert!(b.deferred_search.is_none());
        match interruption {
            "none" => {
                assert_eq!(b.route.search_query(), Some("newest"));
                assert_eq!(b.route.search_kind(), Some(CatalogKind::Artist));
            }
            "logout" => assert_eq!(b.route, INITIAL_ROUTE),
            _ => assert_eq!(b.route, original),
        }
        b.cancel();
    }
}

// Synthetic Slint events, no system display, account, storage, or clipboard.
#[derive(Clone)]
struct Headless(Rc<MinimalSoftwareWindow>, Rc<Cell<Duration>>);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.1.get()
    }
}
impl Headless {
    fn open() -> (Self, AppWindow) {
        let display = Self(
            MinimalSoftwareWindow::new(Default::default()),
            Rc::default(),
        );
        platform::set_platform(Box::new(display.clone())).unwrap();
        let ui = AppWindow::new().unwrap();
        crate::playlist_view::install(&ui);
        ui.set_signed_in(true);
        ui.set_account_label("Synthetic".into());
        ui.show().unwrap();
        display.0.set_size(PhysicalSize::new(1280, 940));
        (display, ui)
    }
    fn settle(&self) {
        for _ in 0..4 {
            self.1.set(self.1.get() + Duration::from_millis(100));
            platform::update_timers_and_animations();
        }
    }
    fn click(&self, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        self.0
            .dispatch_event(WindowEvent::PointerMoved { position });
        self.0
            .dispatch_event(WindowEvent::PointerPressed { button, position });
        self.0
            .dispatch_event(WindowEvent::PointerReleased { button, position });
        self.settle();
    }
    fn key(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.0
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.0.dispatch_event(WindowEvent::KeyReleased { text });
        self.settle();
    }
}

#[test]
fn offline_button_removes_wanted_pins_even_before_completion_and_undo_is_distinct() {
    use playlist_pins::{Phase, Status};
    let (screen, ui) = Headless::open();
    let summary = super::tests::editable_playlist();
    let detail = pages::personal_playlist(&summary, None, &[]);
    let route = Route::Playlist(summary.id.clone());
    ui.set_rest_available(true);
    ui.set_page_kind("playlist-manual".into());
    ui.set_page_key(summary.id.as_str().into());
    ui.set_active_playlist(summary.id.as_str().into());
    ui.set_page_title("Mix".into());
    ui.set_playlist_metadata("12 songs".into());
    let action = Rc::new(Cell::new(SharedString::default()));
    let received = action.clone();
    ui.on_page_action(move |op, _| received.set(op));
    let activate = |pin: Option<&Status>, expected: &str| {
        ui.set_playlist_actions(playlist_detail_actions(
            &route,
            &detail,
            PinState::of(pin),
            true,
        ));
        ui.set_playlist_offline_state(playlist_detail_offline(&route, &detail, pin));
        screen.settle();
        screen.click(520., 272.);
        assert_eq!(action.take(), expected);
    };
    activate(None, "pin-playlist");
    for phase in [
        Phase::Pending,
        Phase::Downloading {
            verified: 9,
            total: 12,
        },
        Phase::Retry,
        Phase::Saved,
    ] {
        for committed in [false, true] {
            if phase == Phase::Saved && !committed {
                continue;
            }
            let pin = Status::fixture(phase, committed, None);
            activate(Some(&pin), "unpin-playlist");
            assert_eq!(ui.get_playlist_offline_state().saved, committed);
        }
    }
    let mut removed = Status::fixture(Phase::Saved, true, None);
    removed.wanted = false;
    removed.undo_token = Some("removed".into());
    activate(Some(&removed), "undo-pin");
}

#[test]
fn only_in_flight_token_creation_holds_account_navigation() {
    let (screen, ui) = Headless::open();
    ui.set_rest_available(true);
    ui.set_page_kind("settings".into());
    ui.set_settings_account(true);
    ui.set_now_title("Current track".into());
    ui.set_now_track_id("playing".into());
    ui.set_now_album_id("record".into());
    ui.set_rail_playlists(ModelRc::new(VecModel::from(vec![crate::RailPlaylist {
        id: "mix".into(),
        key: "p:mix".into(),
        title: "Mix".into(),
        ..Default::default()
    }])));
    ui.set_rail_count(1);
    let exits = Rc::new(Cell::new(0));
    let count = exits.clone();
    ui.on_navigate(move |_| count.set(count.get() + 1));
    let count = exits.clone();
    ui.on_page_action(move |_, _| count.set(count.get() + 1));
    let count = exits.clone();
    ui.on_search_edited(move || count.set(count.get() + 1));
    let count = exits.clone();
    ui.on_rail_playlist_action(move |_, _, _| count.set(count.get() + 1));
    let panel = ui.global::<ApiTokens>();
    let weak = ui.as_weak();
    panel.on_close(move || {
        weak.unwrap()
            .global::<ApiTokens>()
            .invoke_show(TokenPage::Closed)
    });
    panel.invoke_show(TokenPage::Create);
    panel.set_busy(true);
    screen.settle();
    let attempt = || {
        screen.click(500., 32.); // Global Search
        screen.key("song");
        screen.click(45., 880.); // Now playing
        screen.click(140., 880.); // Title link
        screen.click(75., 142.); // Weekly chart opens Recent
        screen.click(80., 326.); // Playlist
    };
    attempt();
    screen.key(Key::Escape);
    assert_eq!(exits.get(), 0);
    assert!(ui.get_query().is_empty() && ui.get_tokens_allowed() && panel.get_busy());
    panel.invoke_show(TokenPage::Issued);
    panel.set_secret("synthetic".into());
    attempt();
    assert_eq!(exits.get(), 5);
    assert_eq!(ui.get_query(), "song");
    assert_eq!(panel.get_page(), TokenPage::Closed);
    assert!(panel.get_secret().is_empty());
    ui.set_settings_account(true);
    screen.settle();
    panel.invoke_show(TokenPage::Create);
    panel.set_busy(true);
    ui.set_manual_offline(true);
    screen.settle();
    assert_eq!(panel.get_page(), TokenPage::Closed);
    assert!(!panel.get_busy());
}

#[test]
fn back_from_global_search_restores_the_current_filter_and_position_not_the_prior_visit() {
    let (screen, ui) = Headless::open();
    let rows = ModelRc::new(VecModel::from(
        (0..200)
            .map(|i| BrowseRow {
                kind: "track".into(),
                title: if i % 2 == 0 { "Moon" } else { "Sun" }.into(),
                occurrence_key: i.to_string().into(),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    ));
    ui.set_page_kind("playlist-manual".into());
    ui.set_page_key("mix".into());
    ui.set_page_title("Mix".into());
    ui.set_active_playlist("mix".into());
    ui.set_playlist_add_songs(true);
    ui.set_browse_rows(rows.clone());
    screen.settle();
    for (first, query, delta_y) in [(0, "moon", -1800.), (1, "sun", -950.)] {
        if first == 0 {
            screen.click(795., 272.); // Find in playlist
        } else {
            screen.key(Key::Escape);
            screen.click(795., 100.); // The same control in its pinned position
        }
        screen.key(query);
        assert_eq!(ui.get_playlist_matches().row_data(0), Some(first));
        screen.0.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(500., 550.),
            delta_x: 0.,
            delta_y,
        });
        screen.settle();
        let y = ui.get_catalog_scroll_y();
        assert!(y < -500.);
        if first == 0 {
            screen.click(880., 100.); // Add songs
        } else {
            screen.click(500., 32.);
            screen.key("n");
        }
        ui.set_page_kind("search".into());
        ui.set_page_key("search".into());
        ui.set_browse_rows(Default::default());
        ui.set_can_back(true);
        screen.settle();
        screen.key("ight");
        screen.click(270., 32.); // Back
        ui.set_page_kind("playlist".into());
        ui.set_page_key("mix".into());
        ui.set_query(Default::default());
        ui.set_page_busy(true);
        screen.settle();
        ui.set_page_kind("playlist-manual".into());
        ui.set_browse_rows(rows.clone());
        ui.set_page_busy(false);
        screen.settle();
        assert_eq!(ui.get_playlist_matches().row_data(0), Some(first));
        assert_eq!(ui.get_catalog_scroll_y(), y);
    }
}
