use tokens::Draft;

#[test]
#[ignore = "requires a private headless display and disposable SPOFIFY_TOKEN_CAPTURE output directory"]
fn synthetic_token_settings_ui() {
    use crate::{ApiTokens, TokenCopy, TokenPage, desk::Access};
    use slint::{
        ComponentHandle, LogicalPosition, Model, Timer,
        platform::{Key, PointerEventButton, WindowEvent},
    };
    use std::{cell::Cell, path::PathBuf, sync::atomic::AtomicU64};
    let output = PathBuf::from(std::env::var_os("SPOFIFY_TOKEN_CAPTURE").unwrap());
    assert_eq!(std::env::var("WLR_BACKENDS").as_deref(), Ok("headless"));
    let wire = Wire::new(vec![
        json(r#"{"tokens":[]}"#),
        reply(
            201,
            &[("Content-Type", "application/json")],
            &format!(
                r#"{{"token":{TOKEN},"secret":"COPY-PREVIEW-ONLY-0123456789-abcdefghijklm-ABCDEFGHIJKLM-0123456789"}}"#
            ),
        ),
        reply(204, &[], ""),
        json(&format!(r#"{{"tokens":[{TOKEN}]}}"#)),
    ]);
    let endpoint = format!("{}/mcp", wire.origin.as_str());
    let api = Arc::new(wire.api());
    let session = api.test_session();
    let (access, rx) = watch::channel(Some(Access {
        epoch: 5,
        api,
        session: session.clone(),
        offline: false,
        personal: Default::default(),
    }));
    let ui = crate::build_version::new_window().unwrap();
    ui.set_inspection_width(1440.);
    ui.set_inspection_height(900.);
    ui.set_rest_available(true);
    ui.set_signed_in(true);
    ui.set_page_kind("settings".into());
    ui.set_account_label("SyntheticSettingsUserWithLongUnbrokenName".into());
    ui.set_music_storage("12 downloads · 164.7 MiB".into());
    let _worker = crate::tokens::install(&ui, rx, Arc::new(AtomicU64::new(5)));
    let weak = ui.as_weak();
    let timer = Timer::default();
    let step = Cell::new(0);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(220),
        move || {
            let ui = weak.unwrap();
            let panel = ui.global::<ApiTokens>();
            let capture = |name| {
                let pixels = ui.window().take_snapshot().unwrap();
                image::save_buffer(
                    output.join(format!("{name}.png")),
                    pixels.as_bytes(),
                    pixels.width(),
                    pixels.height(),
                    image::ColorType::Rgba8,
                )
                .unwrap();
            };
            let click = |x, y| {
                let position = LogicalPosition::new(x, y);
                let button = PointerEventButton::Left;
                ui.window()
                    .dispatch_event(WindowEvent::PointerMoved { position });
                ui.window()
                    .dispatch_event(WindowEvent::PointerPressed { position, button });
                ui.window()
                    .dispatch_event(WindowEvent::PointerReleased { position, button });
            };
            let key = |text: slint::SharedString| {
                ui.window()
                    .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                ui.window()
                    .dispatch_event(WindowEvent::KeyReleased { text });
            };
            if panel.get_busy() {
                return;
            }
            match step.get() {
                0 => {
                    assert!(!ui.get_tokens_allowed());
                    assert_eq!(panel.get_page(), TokenPage::Closed);
                    capture("player");
                    click(435., 172.); // Account
                }
                1 => {
                    assert_eq!(panel.get_page(), TokenPage::List);
                    capture("empty");
                    click(1020., 370.); // New token
                }
                2 => {
                    assert_eq!(panel.get_page(), TokenPage::Create);
                    capture("create");
                    key("Synthetic 🧪".into());
                }
                3 => {
                    capture("typed");
                    click(565., 480.); // Custom date
                }
                4 => key("2029-01-02".into()),
                5 => {
                    capture("custom");
                    click(665., 480.); // Never
                }
                6 => {
                    click(365., 408.); // Write
                    click(260., 408.); // Clear Read
                }
                7 => {
                    capture("write");
                    click(990., 542.); // Create
                    access.send_modify(|a| a.as_mut().unwrap().offline = true);
                    ui.set_reconnecting(true);
                }
                8 => {
                    assert_eq!(panel.get_page(), TokenPage::Issued);
                    capture("setup"); // Only this fixture's synthetic credential.
                    key(Key::Return.into()); // Copy configuration is initially focused.
                }
                9 => {
                    assert_eq!(panel.get_page(), TokenPage::Issued);
                    assert_eq!(panel.get_copied(), TokenCopy::Configuration);
                    let mut clipboard = arboard::Clipboard::new().unwrap();
                    let config: serde_json::Value =
                        serde_json::from_str(&clipboard.get_text().unwrap()).unwrap();
                    let server = &config["mcpServers"]["spofify"];
                    assert_eq!(server["url"], endpoint);
                    assert!(server["headers"]["Authorization"] == format!("Bearer {}", panel.get_secret()));
                    panel.invoke_copy(TokenCopy::Endpoint);
                    assert_eq!(clipboard.get_text().unwrap(), endpoint);
                    panel.invoke_copy(TokenCopy::Token);
                    assert!(clipboard.get_text().unwrap() == panel.get_secret().as_str());
                    key(Key::Escape.into());
                }
                10 => {
                    assert!(panel.get_secret().is_empty());
                    assert_eq!(panel.get_rows().row_count(), 1);
                    assert!(panel.get_expanded_id().is_empty());
                    assert_eq!(panel.get_copied(), TokenCopy::None);
                    capture("list");
                    panel.invoke_copy(TokenCopy::Template);
                    let template = arboard::Clipboard::new().unwrap().get_text().unwrap();
                    assert!(template.contains("Bearer <token>"));
                    assert!(!template.contains("COPY-PREVIEW-ONLY"));
                    click(345., 445.); // Expand the new row.
                }
                11 => {
                    assert_eq!(panel.get_expanded_id(), "t_A-a.1~");
                    capture("expanded");
                    click(1030., 522.);
                }
                12 => {
                    assert_eq!(panel.get_page(), TokenPage::Confirm);
                    capture("confirm");
                    key(Key::Escape.into());
                }
                13 => {
                    assert_eq!(panel.get_page(), TokenPage::List);
                    assert_eq!(panel.get_expanded_id(), "t_A-a.1~");
                    click(1030., 522.);
                }
                14 => {
                    assert_eq!(panel.get_page(), TokenPage::Confirm);
                    click(990., 458.);
                }
                15 => {
                    assert_eq!(panel.get_rows().row_count(), 0);
                    assert!(panel.get_expanded_id().is_empty());
                    click(310., 172.); // Player & device
                }
                16 => {
                    assert_eq!(panel.get_page(), TokenPage::Closed);
                    assert!(!ui.get_tokens_allowed());
                    capture("return");
                    click(435., 172.);
                }
                17 => {
                    assert_eq!(panel.get_rows().row_count(), 1);
                    session.set_offline(true);
                }
                _ => {
                    assert_eq!(panel.get_page(), TokenPage::Closed);
                    assert_eq!(panel.get_rows().row_count(), 0);
                    slint::quit_event_loop().unwrap();
                }
            }
            step.set(step.get() + 1);
        },
    );
    ui.run().unwrap();
    assert_eq!(wire.request_count(), 4);
}

const TOKEN: &str = r#"{"id":"t_A-a.1~","name":"Synthetic 🧪","permissions":["write"],"createdAt":1700000000,"expiresAt":null,"lastUsedAt":null}"#;

fn create_draft() -> Draft {
    Draft::new("  Synthetic 🧪  ", vec!["write"], None, 1).unwrap()
}

#[tokio::test]
async fn cookie_only_reads_and_csrf_writes_use_the_exact_contract() {
    let wire = Wire::new(vec![
        json(&format!(r#"{{"tokens":[{TOKEN}]}}"#)),
        reply(
            201,
            &[("Content-Type", "application/json")],
            &format!(r#"{{"token":{TOKEN},"secret":"synthetic-only"}}"#),
        ),
        reply(204, &[], ""),
    ]);
    let api = wire.api();
    let session = api.test_session();
    let list = api.tokens(&session).await.unwrap();
    assert_eq!(list.len(), 1);
    let issued = api.create_token(&session, &create_draft()).await.unwrap();
    assert!(!issued.secret.is_empty());
    assert_eq!(list[0].id, issued.token.id);
    api.revoke_token(&session, &issued.token.id).await.unwrap();
    let calls = wire.recorded();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].first_line, "GET /api/me/tokens HTTP/1.1");
    assert_eq!(calls[1].first_line, "POST /api/me/tokens HTTP/1.1");
    assert_eq!(
        calls[2].first_line,
        "DELETE /api/me/tokens/t_A-a.1~ HTTP/1.1"
    );
    for (i, request) in calls.iter().enumerate() {
        assert_eq!(request.header("cookie"), Some("spofify_session=synthetic"));
        assert_eq!(request.header("origin"), Some(wire.origin.as_str()));
        assert_eq!(
            request.header("x-csrf-token"),
            (i != 0).then_some("synthetic")
        );
        assert!(request.header("authorization").is_none());
    }
    assert!(calls[0].body.is_empty() && calls[2].body.is_empty());
    assert_eq!(calls[1].header("content-type"), Some("application/json"));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&calls[1].body).unwrap(),
        serde_json::json!({"name":"Synthetic 🧪", "permissions":["write"], "expiresAt":null})
    );
}

#[tokio::test]
async fn invalid_ids_offline_and_foreign_accounts_never_send_requests() {
    let wire = Wire::new(vec![]);
    let api = wire.api();
    let session = api.test_session();
    for id in ["", ".", "..", "bad/id", "%2e", "?oops", "token#"] {
        assert_eq!(api.revoke_token(&session, id).await, Err(INVALID_INPUT));
    }
    session.set_offline(true);
    for unavailable in [session, wire.api().test_session()] {
        assert!(api.tokens(&unavailable).await.is_err());
        assert!(
            api.create_token(&unavailable, &create_draft())
                .await
                .is_err()
        );
        assert!(api.revoke_token(&unavailable, "valid").await.is_err());
    }
    assert_eq!(wire.request_count(), 0);
}

#[tokio::test]
async fn only_token_reads_retry_and_errors_never_retain_bodies() {
    let wire = Wire::new(vec![
        reply(503, &[], "interrupted"),
        json(r#"{"tokens":[]}"#),
        reply(429, &[], "sensitive body"),
        reply(503, &[], "sensitive body"),
        reply(
            201,
            &[("Content-Type", "application/json")],
            r#"{"secret":"sensitive body"}"#,
        ),
        reply(401, &[], "sensitive body"),
    ]);
    let api = wire.api();
    let session = api.test_session();
    assert!(api.tokens(&session).await.unwrap().is_empty());
    assert_eq!(
        failure(api.create_token(&session, &create_draft()).await).status,
        429
    );
    assert_eq!(
        failure(api.revoke_token(&session, "valid").await).status,
        503
    );
    assert_eq!(
        failure(api.create_token(&session, &create_draft()).await),
        INVALID_RESPONSE
    );
    assert_eq!(failure(api.tokens(&session).await), EXPIRED);
    assert!(session.is_revoked());
    assert_eq!(wire.request_count(), 6);
}

#[tokio::test]
async fn issue_checks_scope_and_expiry_and_only_reconciles_with_reads() {
    let created = |token: String| {
        reply(
            201,
            &[("Content-Type", "application/json")],
            &format!(r#"{{"token":{token},"secret":"synthetic-only"}}"#),
        )
    };
    let wire = Wire::new(vec![
        created(TOKEN.replace("write", "read")),
        created(TOKEN.replace("null", "1891234567")),
        created(TOKEN.replace(r#""write""#, r#""write","read""#)),
        reply(503, &[("Retry-After", "60")], "busy"),
    ]);
    let api = wire.api();
    let session = api.test_session();
    for _ in 0..2 {
        assert_eq!(
            failure(api.create_token(&session, &create_draft()).await),
            INVALID_RESPONSE
        );
    }
    let both = Draft::new("Synthetic 🧪", vec!["read", "write"], None, 1).unwrap();
    assert!(api.create_token(&session, &both).await.is_ok());
    assert_eq!(failure(api.tokens(&session).await).status, 503);
    assert_eq!(wire.request_count(), 4);
}

#[tokio::test]
async fn rejects_ambiguous_or_malformed_token_lists() {
    let wire = Wire::new(vec![
        json(&format!(r#"{{"tokens":[{TOKEN},{TOKEN}]}}"#)),
        json(&format!(r#"{{"tokens":[{TOKEN}]}}"#).replace("t_A-a.1~", "..")),
        json(&format!(r#"{{"tokens":[{TOKEN}]}}"#).replace("1700000000", "9223372036854775807")),
        json(&format!(r#"{{"tokens":[{TOKEN}]}}"#).replace(r#","lastUsedAt":null"#, "")),
    ]);
    let api = wire.api();
    for _ in 0..4 {
        assert_eq!(
            failure(api.tokens(&api.test_session()).await),
            INVALID_RESPONSE
        );
    }
}

#[tokio::test]
#[ignore = "requires a fresh loopback cmd/offline-fixture descriptor in SPOFIFY_FIXTURE_JSON"]
async fn synthetic_go_token_round_trip() {
    #[derive(Deserialize)]
    struct Fixture {
        origin: String,
        username: String,
        password: String,
    }
    let path = std::env::var_os("SPOFIFY_FIXTURE_JSON").unwrap();
    let fixture: Fixture = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let origin = Origin::parse(&fixture.origin).unwrap();
    assert!(origin.as_str().starts_with("http://127.0.0.1:"));
    let api = Api::new(origin).unwrap();
    let session = api
        .login(&fixture.username, &fixture.password)
        .await
        .unwrap();
    assert!(api.tokens(&session).await.unwrap().is_empty());
    let now = chrono::Utc::now().timestamp();
    for (permissions, expiry) in [
        (vec!["read"], Some(now + 2_592_000)),
        (vec!["write"], None),
        (vec!["read", "write"], Some(now + 86_400)),
    ] {
        let draft = Draft::new("  Synthetic 🧪  ", permissions.clone(), expiry, now).unwrap();
        let issued = api.create_token(&session, &draft).await.unwrap();
        assert!(!issued.secret.is_empty());
        let tokens = api.tokens(&session).await.unwrap();
        assert_eq!(tokens.len(), 1);
        assert!(tokens[0].id == issued.token.id);
        assert_eq!(tokens[0].name, "Synthetic 🧪");
        assert_eq!(tokens[0].permissions, permissions);
        assert_eq!(tokens[0].expires_at, expiry);
        assert_eq!(tokens[0].last_used_at, None);
        api.revoke_token(&session, &tokens[0].id).await.unwrap();
        assert!(api.tokens(&session).await.unwrap().is_empty());
    }
    api.logout(&session).await.unwrap();
}
