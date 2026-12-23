use crate::{
    desk::Access,
    pages::Route,
    personal_bridge::PersonalHub,
    personal_cache::{
        Scope,
        receipts::{Origin as PlayOrigin, Pending, Qualification, Receipt},
    },
};

fn play(id: &str, when: u64) -> Pending {
    let track = serde_json::from_value::<library::WireHistory>(serde_json::json!({
        "id":"source", "playedAt":"2026-06-10T10:00:00Z",
        "track":{"kind":"track","id":"song","name":"Song","hasAudio":true,
        "coverage":{"tracks":1,"inLibrary":1,"albums":0}},
    }))
    .unwrap()
    .project()
    .unwrap()
    .track;
    Pending::new(
        id.into(),
        PlayOrigin::Offline,
        Qualification {
            occurred_at_ms: when,
            progressed_ms: 31_250,
        },
        track,
    )
}

fn account(wire: &Wire, hub: &PersonalHub, principal: &str, offline: bool) -> Access {
    let api = Arc::new(wire.api());
    let session = api.test_session_for(principal, Instant::now() + Duration::from_secs(60));
    session.set_offline(offline);
    Access {
        api,
        session,
        epoch: 1,
        offline,
        personal: hub.access(),
    }
}

fn ack(id: &str, duplicate: bool) -> Vec<u8> {
    json(
        &serde_json::json!({"eventId":id,"receivedAtMs":1777000000000i64,"duplicate":duplicate})
            .to_string(),
    )
}

async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(9), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_full_recent_window_does_not_limit_the_durable_play_queue() {
    let wire = Wire::new(vec![]);
    let hub = PersonalHub::default();
    let local = account(&wire, &hub, "many-plays", true);
    let epoch = Arc::new(1.into());
    hub.bind_cache(Some(&local), &epoch);
    let scope = Scope::new(&local).unwrap();
    let mut track = play("source", 1_776_000_000_000).track;
    for index in 0..110 {
        track.id = format!("song-{}", index % 105);
        hub.record_play(
            1,
            Pending::new(
                format!("visit-{index}"),
                PlayOrigin::Offline,
                Qualification {
                    occurred_at_ms: 1_776_000_000_000 + 60_000 * index,
                    progressed_ms: 31_250,
                },
                track.clone(),
            ),
        );
    }
    hub.bind_cache(None, &epoch);
    hub.bind_cache(Some(&local), &epoch);
    let rows = local.personal.cached_page(1, &Route::History).unwrap().rows;
    assert_eq!(rows.len(), 100);
    assert_eq!(rows[0].id, "song-4");
    let pending = scope.pending();
    assert_eq!(pending.len(), 110);
    assert_eq!(pending[0].receipt.event_id, "visit-0");
    assert_eq!(wire.request_count(), 0);
    let root = Scope::play_directory().unwrap();
    for item in pending {
        scope.unlink_play(&root, &item.receipt).unwrap();
    }
}

#[tokio::test]
async fn restart_retries_lost_ack_retains_repeats_and_retires_overlay_without_a_socket_edit() {
    let wire = Wire::new(vec![Vec::new(), ack("first", true), ack("repeat", false)]);
    let epoch = Arc::new(1.into());
    let scope = {
        let hub = PersonalHub::default();
        let local = account(&wire, &hub, "plays", true);
        let scope = Scope::new(&local).unwrap();
        hub.bind_cache(Some(&local), &epoch);
        hub.record_play(1, play("first", 1_776_000_000_000));
        hub.record_play(1, play("repeat", 1_776_000_060_000));
        hub.record_play(1, play("first", 1_776_000_099_000)); // Never overwrite.
        let page = local.personal.cached_page(1, &Route::History).unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(
            page.rows[0].key,
            crate::pages::RowKey::HistoryEvent("offline:repeat".into())
        );
        assert_eq!(scope.pending().len(), 2);
        hub.bind_cache(None, &epoch); // No async projection flush required.
        scope
    };
    let hub = PersonalHub::default();
    let other = account(&wire, &hub, "other", false);
    hub.bind_cache(Some(&other), &epoch);
    assert!(other.personal.cached_page(1, &Route::History).is_none());
    assert!(Scope::new(&other).unwrap().pending().is_empty());
    assert_eq!(wire.request_count(), 0);
    let online = account(&wire, &hub, "plays", false);
    hub.bind_cache(Some(&online), &epoch);
    assert_eq!(
        online
            .personal
            .cached_page(1, &Route::History)
            .unwrap()
            .rows
            .len(),
        1
    );
    let before = online.personal.history_stamp(&online, 0).unwrap();
    until(|| scope.pending().is_empty()).await;
    assert_eq!(wire.request_count(), 3);
    let sent = wire.recorded();
    assert_eq!(sent[0].body, sent[1].body);
    assert_eq!(
        sent[1].body,
        serde_json::to_vec(&play("first", 1_776_000_000_000).receipt).unwrap()
    );
    assert_eq!(
        sent[2].body,
        serde_json::to_vec(&play("repeat", 1_776_000_060_000).receipt).unwrap()
    );
    assert_eq!(
        online.personal.history_stamp(&online, 0),
        Some((before.0 + 2, before.1))
    );
    assert!(online.personal.cached_page(1, &Route::History).is_none());
    hub.bind_cache(None, &epoch);
    let cold = account(&wire, &hub, "plays", true);
    hub.bind_cache(Some(&cold), &epoch);
    assert!(cold.personal.cached_page(1, &Route::History).is_none());
}

#[tokio::test]
async fn confirmed_then_cleared_play_never_resurfaces_while_waiting_for_a_duplicate_ack() {
    for confirmed_by_rest in [false, true] {
        let wire = Wire::new(vec![ack("unrelated", false), ack("visit", true)]);
        let hub = PersonalHub::default();
        let online = account(&wire, &hub, "plays", false);
        let epoch = Arc::new(1.into());
        let scope = Scope::new(&online).unwrap();
        hub.bind_cache(Some(&online), &epoch);
        hub.begin(1, 1);
        let evidence = play("visit", 1_776_000_000_000);
        hub.record_play(1, evidence.clone());
        until(|| wire.request_count() == 1).await;
        let tail = if confirmed_by_rest {
            "another"
        } else {
            "visit"
        };
        hub.receive(1, 1, serde_json::from_value(serde_json::json!({"snapshot": {
            "playlists":[], "recent":[{"id":tail,"origin":"offline","playedAt":"2026-06-10T10:00:00Z",
                "track":{"kind":"track","id":"song","name":"Song","hasAudio":true,
                "coverage":{"tracks":1,"inLibrary":1,"albums":0}}}]
        }})).unwrap()).unwrap();
        if confirmed_by_rest {
            online
                .personal
                .publish_history(&online, 0, None, vec![evidence.split().1]);
        }
        assert!(scope.pending()[0].confirmed);
        hub.receive(
            1,
            1,
            serde_json::from_value(serde_json::json!({"change":{"recent":{
                "removed":[{"id":tail,"origin":"offline"}]
            }}}))
            .unwrap(),
        )
        .unwrap();
        hub.flush_cache().await;
        hub.bind_cache(None, &epoch);
        let cold = account(&wire, &hub, "plays", true);
        hub.bind_cache(Some(&cold), &epoch);
        assert!(
            cold.personal
                .cached_page(1, &Route::History)
                .unwrap()
                .rows
                .is_empty()
        );
        assert_eq!(scope.pending().len(), 1);
        let fresh = account(&wire, &hub, "plays", false);
        hub.bind_cache(Some(&fresh), &epoch);
        until(|| scope.pending().is_empty()).await;
        let sent = wire.recorded();
        assert_eq!(sent[0].body, sent[1].body);
        assert!(
            fresh
                .personal
                .cached_page(1, &Route::History)
                .unwrap()
                .rows
                .is_empty()
        );
    }
}

#[tokio::test]
async fn delayed_ack_cannot_retire_a_play_after_a_grant_switch() {
    let (release, recv) = std::sync::mpsc::channel();
    let started = Arc::new(AtomicBool::new(false));
    let arrived = started.clone();
    let wire = Wire::with_responder(
        vec![ack("old", false), ack("old", true)],
        move |_, response| {
            if !arrived.swap(true, Ordering::SeqCst) {
                recv.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            response
        },
    );
    let hub = PersonalHub::default();
    let original = account(&wire, &hub, "first", false);
    let scope = Scope::new(&original).unwrap();
    let epoch = Arc::new(1.into());
    hub.bind_cache(Some(&original), &epoch);
    hub.record_play(1, play("old", 1_776_000_000_000));
    until(|| started.load(Ordering::SeqCst)).await;
    original.session.set_offline(true);
    let other = account(&wire, &hub, "second", false);
    hub.bind_cache(Some(&other), &epoch);
    release.send(()).unwrap();
    until(|| wire.request_count() == 1).await;
    assert_eq!(scope.pending().len(), 1);
    assert!(other.personal.cached_page(1, &Route::History).is_none());
    let fresh = account(&wire, &hub, "first", false);
    hub.bind_cache(Some(&fresh), &epoch);
    until(|| scope.pending().is_empty()).await;
    assert_eq!(wire.request_count(), 2);
    let requests = wire.recorded();
    assert_eq!(requests[0].body, requests[1].body);
}

#[tokio::test]
async fn exhausted_transient_budget_parks_until_new_play_then_resumes_oldest_first() {
    let mut replies = vec![reply(503, &[], ""); 4];
    replies.extend([ack("first", false), ack("next", false)]);
    let wire = Wire::new(replies);
    let hub = PersonalHub::default();
    let online = account(&wire, &hub, "outage", false);
    let scope = Scope::new(&online).unwrap();
    let epoch = Arc::new(1.into());
    hub.bind_cache(Some(&online), &epoch);
    hub.record_play(1, play("first", 1_776_000_000_000));
    until(|| wire.request_count() == 4).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(wire.request_count(), 4);
    assert_eq!(scope.pending().len(), 1);
    hub.record_play(1, play("next", 1_776_000_060_000));
    until(|| scope.pending().is_empty()).await;
    assert_eq!(wire.request_count(), 6);
    let requests = wire.recorded();
    assert!(requests[..5].iter().all(|r| r.body == requests[0].body));
    assert_ne!(requests[5].body, requests[0].body);
}

#[tokio::test]
async fn posts_exact_immutable_receipt_and_requires_matching_committed_ack() {
    let good = |id: &str, duplicate: bool| serde_json::json!({"eventId":id,"receivedAtMs":1777000000000i64,"duplicate":duplicate});
    let ack = good("event", false).to_string();
    let wire = Wire::new(vec![
        json(&ack),
        json(&good("event", true).to_string()),
        json(&good("other", false).to_string()),
        json(r#"{"eventId":"event","receivedAtMs":1000}"#),
        json(r#"{"eventId":"event","duplicate":false,"receivedAtMs":-1}"#),
        reply(201, &[("Content-Type", "application/json")], &ack),
        reply(409, &[], ""),
    ]);
    let api = wire.api();
    let session = api.test_session();
    let payload = serde_json::json!({"eventId":"event","trackId":"song","origin":"offline",
        "occurredAtMs":1776000000000i64,"elapsedMs":30001,"progressedMs":30001});
    let receipt: Receipt = serde_json::from_value(payload.clone()).unwrap();
    let post = || api.post_play_receipt(&session, &receipt);
    session.set_offline(true);
    assert_eq!(post().await, Err(OFFLINE));
    session.set_offline(false);
    assert!(
        wire.api()
            .post_play_receipt(&session, &receipt)
            .await
            .is_err()
    );
    assert_eq!(wire.request_count(), 0);
    post().await.unwrap();
    post().await.unwrap();
    for _ in 0..4 {
        assert_eq!(post().await, Err(INVALID_RESPONSE));
    }
    assert_eq!(post().await.unwrap_err().status, 409);
    assert_eq!(wire.request_count(), 7);
    for request in wire.recorded() {
        assert_eq!(
            request.first_line,
            "POST /api/me/offline/v1/play-receipts HTTP/1.1"
        );
        assert_eq!(request.header("Origin"), Some(wire.origin.as_str()));
        assert_eq!(request.header("Content-Type"), Some("application/json"));
        assert_eq!(
            request.header("Cookie"),
            session.cookie().unwrap().to_str().ok()
        );
        assert_eq!(
            request.header("X-CSRF-Token"),
            session.csrf().unwrap().to_str().ok()
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
            payload
        );
    }
}
