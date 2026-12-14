use library::RuleDefinition;
use serde_json::{Value, json};

fn draft() -> RuleDefinition {
    serde_json::from_value(json!({
        "version":1,
        "sources":[{"slotId":"s_0123456789abcdef0123456789abcdef","kind":"allSaved"}],
        "duplicates":"unique","sort":"sourceOrder"
    }))
    .unwrap()
}

fn page() -> Value {
    json!({
        "items":[{"position":0,"occurrenceId":"o1_pick","selectionToken":null,
            "track":{"kind":"track","id":"picked","name":"Example","hasAudio":true,
                "artists":[{"id":"a","name":"Artist"}],"genres":["folk"],
                "coverage":{"tracks":1,"inLibrary":1,"albums":0}}}],
        "complete":true,"total":1,"availableTotal":1,"limit":40,"nextCursor":null,
        "revision":null,"fence":"f1_snapshot"
    })
}

#[tokio::test]
async fn rule_picker_and_preview_use_scoped_reads_without_saving() {
    let source = json!({
        "items":[{"id":"tracked","name":"Tracked","state":"ready","trackCount":3,"savedAt":"2026-01-01T00:00:00Z"},
                 {"id":"pending","name":"Pending","state":"not-ready","trackCount":null,"savedAt":null}],
        "offset":0,"limit":100,"total":2
    });
    let mut existing = page();
    existing["revision"] = json!(7);
    existing["total"] = json!(41);
    existing["availableTotal"] = json!(41);
    existing["items"][0]["position"] = json!(40);
    let wire = Wire::new(vec![
        json(&source.to_string()),
        reply(429, &[("Retry-After", "0")], ""),
        json(&page().to_string()),
        json(&existing.to_string()),
    ]);
    let api = wire.api();
    let session = api.test_session();
    let sources = api.rule_sources(&session, 0).await.unwrap();
    assert_eq!(sources.items[0].track_count, Some(3));
    assert_eq!(sources.items[1].track_count, None);
    let rows = api
        .rule_preview(&session, None, &draft(), None)
        .await
        .unwrap();
    rows.check_preview(0, None).unwrap();
    assert_eq!(rows.items[0].track.id, "picked");
    assert_eq!(rows.items[0].track.genres, ["folk"]);
    let more = api
        .rule_preview(&session, Some(("editing", 7)), &draft(), Some("c1_next"))
        .await
        .unwrap();
    more.check_preview(40, Some(("f1_snapshot", 41))).unwrap();
    assert!(more.check_preview(40, Some(("changed", 41))).is_err());
    assert!(more.check_preview(39, Some(("f1_snapshot", 41))).is_err());
    let calls = wire.recorded();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls[0].first_line,
        "GET /api/me/playlists/sources?limit=100&offset=0 HTTP/1.1"
    );
    assert_eq!(calls[1].body, calls[2].body);
    for call in &calls {
        assert_eq!(call.header("cookie"), Some("spofify_session=synthetic"));
        assert_eq!(call.header("cache-control"), Some("no-cache, no-store"));
    }
    for call in &calls[1..] {
        assert_eq!(call.first_line, "POST /api/me/playlists/preview HTTP/1.1");
        assert_eq!(call.header("content-type"), Some("application/json"));
        assert_eq!(call.header("x-csrf-token"), Some("synthetic"));
    }
    let body = |i: usize| serde_json::from_slice::<Value>(&calls[i].body).unwrap();
    assert_eq!(body(1), json!({"definition":draft(),"limit":40}));
    assert_eq!(
        body(3),
        json!({"definition":draft(),"targetPlaylistId":"editing","expectedRevision":7,"cursor":"c1_next","limit":40})
    );
}

#[tokio::test]
async fn preview_rejects_foreign_or_invalid_edits_and_mismatched_results() {
    let mut token = page();
    token["items"][0]["selectionToken"] = json!("q1_play");
    let wire = Wire::new(vec![json(&page().to_string()), json(&token.to_string())]);
    let api = wire.api();
    let session = api.test_session();
    let foreign = wire.api().test_session();
    assert!(
        api.rule_preview(&foreign, None, &draft(), None)
            .await
            .is_err()
    );
    assert!(
        api.rule_preview(&session, Some(("editing", 0)), &draft(), None)
            .await
            .is_err()
    );
    assert!(
        api.rule_preview(&session, None, &draft(), Some(""))
            .await
            .is_err()
    );
    session.set_offline(true);
    assert!(api.rule_sources(&session, 0).await.is_err());
    assert!(
        api.rule_preview(&session, None, &draft(), None)
            .await
            .is_err()
    );
    assert!(wire.recorded().is_empty());
    session.set_offline(false);
    assert!(
        api.rule_preview(&session, Some(("editing", 2)), &draft(), None)
            .await
            .is_err()
    );
    assert!(
        api.rule_preview(&session, None, &draft(), None)
            .await
            .is_err()
    );
    assert_eq!(wire.recorded().len(), 2);
}
