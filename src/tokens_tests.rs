use super::*;
use crate::api::{Api, Origin};

#[test]
fn configuration_uses_the_canonical_origin_and_the_issued_bearer_only() {
    let origin = Origin::parse("https://Music.Example:8443/").unwrap();
    let endpoint = "https://music.example:8443/mcp";
    let secret = "synthetic-only_42-abc";
    let copy = |what, page| copy_text(what, page, origin.as_str(), secret).unwrap();
    let json = |what, page| serde_json::from_str::<serde_json::Value>(&copy(what, page)).unwrap();
    let expected = |token: &str| {
        serde_json::json!({"mcpServers": {"spofify": {
            "url": endpoint,
            "headers": {"Authorization": format!("Bearer {token}")}
        }}})
    };
    assert_eq!(
        json(TokenCopy::Configuration, TokenPage::Issued),
        expected(secret)
    );
    assert_eq!(
        json(TokenCopy::Template, TokenPage::List),
        expected("<token>")
    );
    assert_eq!(copy(TokenCopy::Token, TokenPage::Issued), secret);
    for page in [TokenPage::Issued, TokenPage::List] {
        assert_eq!(copy(TokenCopy::Endpoint, page), endpoint);
    }
    for target in [TokenCopy::Configuration, TokenCopy::Token] {
        for page in [
            TokenPage::Closed,
            TokenPage::List,
            TokenPage::Create,
            TokenPage::Confirm,
        ] {
            assert!(copy_text(target, page, origin.as_str(), secret).is_none());
        }
        assert!(copy_text(target, TokenPage::Issued, origin.as_str(), "").is_none());
    }
}

#[test]
fn permissions_names_and_calendar_expiry_use_local_time_and_unix_seconds() {
    let zone = chrono_tz::America::New_York;
    let now = zone.with_ymd_and_hms(2024, 2, 29, 11, 12, 13).unwrap();
    let mut form = TokenForm {
        name: "  Desk  ".into(),
        read: true,
        ..Default::default()
    };
    for (lifetime, expected) in [
        (
            TokenLifetime::Month,
            zone.with_ymd_and_hms(2024, 3, 30, 11, 12, 13),
        ),
        (
            TokenLifetime::Quarter,
            zone.with_ymd_and_hms(2024, 5, 29, 11, 12, 13),
        ),
        (
            TokenLifetime::Year,
            zone.with_ymd_and_hms(2025, 2, 28, 11, 12, 13),
        ),
        (
            TokenLifetime::Custom,
            zone.with_ymd_and_hms(2024, 5, 1, 0, 0, 0),
        ),
    ] {
        form.lifetime = lifetime;
        form.date = "2024-05-01".into();
        let payload = serde_json::to_value(draft(form.clone(), now).unwrap()).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"name":"Desk", "permissions":["read"], "expiresAt":expected.unwrap().timestamp()})
        );
    }
    for date in ["2024-02-29", "2025-02-29", "2024-13-01", "2024-3-4", ""] {
        form.date = date.into();
        assert!(draft(form.clone(), now).is_err());
    }
    form.lifetime = TokenLifetime::Never;
    form.read = false;
    assert!(draft(form.clone(), now).is_err());
    form.write = true;
    for bad in ["  ".to_owned(), "bad\u{85}name".to_owned(), "🎵".repeat(81)] {
        form.name = bad.into();
        assert!(draft(form.clone(), now).is_err());
    }
    let name = "🎵".repeat(80);
    form.name = name.as_str().into();
    let payload = serde_json::to_value(draft(form, now).unwrap()).unwrap();
    assert_eq!(
        payload,
        serde_json::json!({"name":name, "permissions":["write"], "expiresAt":null})
    );
}

#[test]
fn full_unicode_names_and_duplicate_identity_survive_projection() {
    let make = |id: &str| {
        row(Token {
            name: "🎵".repeat(80),
            id: id.into(),
            created_at: 1700000000,
            permissions: vec!["read".into(), "future".into()],
            expires_at: Some(1700000010),
            last_used_at: None,
        })
    };
    let mut rows = vec![make("one-12345678"), make("two-12345678")];
    mark_duplicates(&mut rows);
    assert!(rows.iter().all(|r| r.name.chars().count() == 80
        && r.duplicate
        && r.permissions == "Read, future"
        && r.expiry.starts_with("Expired ")
        && r.last_used == "Never"));
    assert_ne!(rows[0].identifier, rows[1].identifier);
    rows.pop();
    mark_duplicates(&mut rows);
    assert!(!rows[0].duplicate);
}

#[test]
fn token_dates_use_local_time_and_keep_the_year_for_older_activity() {
    let created = Local.with_ymd_and_hms(2020, 3, 5, 10, 24, 0).unwrap();
    let make = |last: DateTime<Local>, expiry| {
        row(Token {
            name: "Playlist sync".into(),
            id: "token-12345678".into(),
            created_at: created.timestamp(),
            permissions: vec!["read".into(), "write".into()],
            expires_at: expiry,
            last_used_at: Some(last.timestamp()),
        })
    };
    let old = make(created, None);
    assert_eq!(old.permissions, "Read, Write");
    assert_eq!(old.created, "Mar 5, 2020 · 10:24");
    assert_eq!(old.last_used, old.created);
    assert_eq!(old.expiry, "Never expires");
    let now = Local::now();
    let future = Local.with_ymd_and_hms(2100, 3, 18, 12, 0, 0).unwrap();
    let recent = make(now, Some(future.timestamp()));
    assert_eq!(recent.last_used, now.format("%b %-d, %H:%M").to_string());
    assert_eq!(recent.expiry, "Expires Mar 18, 2100");
    assert_eq!(recent.identifier, "…12345678");
}

#[test]
fn cookie_fence_is_independent_of_playback_but_not_logout_or_offline_roundtrips() {
    let api = Arc::new(Api::new(Origin::parse("https://example.invalid").unwrap()).unwrap());
    let session = api.test_session();
    let (tx, access) = watch::channel(Some(Access {
        epoch: 5,
        api: api.clone(),
        session: session.clone(),
        offline: false,
        personal: Default::default(),
    }));
    let scope = Scope {
        access,
        epoch: Arc::new(AtomicU64::new(5)),
    };
    let owner = Grant::current(&scope.access).unwrap();
    tx.send_modify(|a| a.as_mut().unwrap().offline = true);
    assert!(scope.current(&owner));
    session.set_offline(true);
    session.set_offline(false);
    assert!(!scope.current(&owner));
    let next = Grant::current(&scope.access).unwrap();
    assert!(scope.current(&next));
    scope.epoch.store(6, Ordering::SeqCst);
    assert!(!scope.current(&next));
    scope.epoch.store(5, Ordering::SeqCst);
    tx.send_modify(|a| a.as_mut().unwrap().session = api.test_session());
    assert!(!scope.current(&next));
}
