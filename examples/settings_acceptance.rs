//! Disposable native UI fixture: no authentication, network, playback, or storage workers.
//! Run only in a private display using scripts/acceptance/settings.py.
#[path = "../src/build_version.rs"]
mod build_version;
slint::include_modules!();

const COLLECTION: &str = "Synthetic Mix";

fn show(ui: &AppWindow, route: &str) {
    ui.set_page_kind(route.into());
    ui.set_can_back(matches!(route, "offline" | "saved-collection"));
    ui.set_page_title(if route == "saved-collection" {
        COLLECTION.into()
    } else {
        Default::default()
    });
    // Use the unavailable scenario to cover an empty library as well.
    let rows = if route == "offline" && !ui.get_connection_unavailable() {
        vec![BrowseRow {
            kind: "saved-collection".into(),
            title: COLLECTION.into(),
            subtitle: "12 songs".into(),
            can_open: true,
            ..Default::default()
        }]
    } else {
        Vec::new()
    };
    ui.set_browse_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = build_version::new_window()?;
    ui.set_signed_in(true);
    ui.set_rest_available(true);
    ui.set_reconnecting(std::env::var_os("SETTINGS_FIXTURE_RECONNECTING").is_some());
    ui.set_connection_unavailable(std::env::var_os("SETTINGS_FIXTURE_UNAVAILABLE").is_some());
    show(&ui, "settings");
    ui.set_account_label("SyntheticSettingsUserWithLongUnbrokenName".into());
    ui.set_music_storage(if ui.get_connection_unavailable() {
        "0 downloads · 0 B".into()
    } else {
        "12 downloads · 164.7 MiB".into()
    });
    ui.global::<AccountProfile>().on_initials(|_| "SY".into());
    let weak = ui.as_weak();
    ui.global::<ApiTokens>().on_open(move || {
        let ui = weak.unwrap();
        assert_eq!(ui.get_page_kind(), "settings");
        assert!(ui.get_settings_account());
        let panel = ui.global::<ApiTokens>();
        panel.invoke_show(TokenPage::List);
        panel.set_loaded(true);
        let rows = ["Home dashboard", "Playlist sync"]
            .into_iter()
            .map(|name| TokenRow {
                id: name.into(),
                name: name.into(),
                permissions: "Read".into(),
                expiry: "Never expires".into(),
                created: "Dec 17, 2026 · 10:24".into(),
                last_used: "Never".into(),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        panel.set_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
    });
    let weak = ui.as_weak();
    ui.global::<ApiTokens>().on_close(move || {
        let ui = weak.unwrap();
        let panel = ui.global::<ApiTokens>();
        panel.invoke_show(TokenPage::Closed);
        panel.set_loaded(false);
        panel.set_rows(Default::default());
    });
    let errors = std::env::var_os("SETTINGS_FIXTURE_ERRORS").is_some();

    let weak = ui.as_weak();
    ui.on_seekbar_style_changed(move |style| weak.unwrap().set_seekbar_style(style));
    let weak = ui.as_weak();
    ui.on_crossfade_changed(move |enabled| {
        let ui = weak.unwrap();
        if errors {
            ui.set_crossfade_status(
                "Couldn’t save Crossfade on this desktop. The setting hasn’t changed.".into(),
            );
        } else {
            ui.set_crossfade_enabled(enabled);
        }
    });
    let weak = ui.as_weak();
    ui.on_navigate(move |route| {
        let ui = weak.unwrap();
        match route.as_str() {
            "back" if ui.get_page_kind() == "saved-collection" => show(&ui, "offline"),
            "back" => show(&ui, "settings"),
            route => show(&ui, route),
        }
    });
    let weak = ui.as_weak();
    ui.on_row_action(move |operation, index| {
        let ui = weak.unwrap();
        assert_eq!(ui.get_page_kind(), "offline");
        assert_eq!((operation.as_str(), index), ("open", 0));
        show(&ui, "saved-collection");
    });
    let weak = ui.as_weak();
    ui.on_page_action(move |operation, request| {
        if operation == "offline" {
            let ui = weak.unwrap();
            assert_eq!(ui.get_page_kind(), "offline");
            ui.set_manual_offline(request == "on");
        }
    });
    let weak = ui.as_weak();
    ui.on_sign_out(move || weak.unwrap().set_signed_in(false));
    ui.run()
}
