use crate::{
    desk::Access,
    history_calendar::{Calendar, PREFERENCES_PATH, TOP_PATH, View},
    pages::Route,
    personal_bridge::PersonalHub,
};
use serde_json::json;
use std::sync::atomic::{AtomicU64, AtomicUsize};

fn history_snapshot(hub: &PersonalHub, generation: u64) {
    hub.receive(1, generation, serde_json::from_value(json!({"snapshot":{"playlists":[],"recent":[{
        "id":"legacy-event", "playedAt":"2026-03-15T00:00:00Z", "track":{"kind":"track","id":"legacy-track","name":"Legacy song","hasAudio":false,
        "coverage":{"tracks":1,"inLibrary":0,"albums":0}}
    }]}})).unwrap()).unwrap();
}

fn bind(wire: &Wire, hub: &PersonalHub) -> (Access, Arc<AtomicU64>) {
    let api = Arc::new(wire.api());
    let session = api.test_session();
    let access = Access {
        api,
        session,
        epoch: 1,
        offline: false,
        personal: hub.access(),
    };
    let epoch = Arc::new(1.into());
    hub.bind_cache(Some(&access), &epoch);
    hub.begin(1, 1);
    history_snapshot(hub, 1);
    (access, epoch)
}

async fn advance(calendar: &mut Calendar, access: &Access) -> View {
    let result = tokio::time::timeout(Duration::from_secs(5), calendar.wait())
        .await
        .unwrap();
    assert!(result.is_some());
    calendar.complete(result);
    calendar.sync(Some(access), true)
}

#[tokio::test]
#[ignore = "requires scripts/acceptance/history_calendar.py --synthetic-only disposable profile"]
async fn synthetic_history_calendar_reader() {
    assert_eq!(
        std::env::var("SPOFIFY_HISTORY_CALENDAR_SYNTHETIC").unwrap(),
        "1"
    );
    assert_eq!(
        std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()),
        std::env::current_dir().unwrap().join("data")
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = calls.clone();
    let wire = Wire::with_responder(Vec::new(), move |request, _| {
        let path = request.first_line.split_ascii_whitespace().nth(1).unwrap();
        if path == PREFERENCES_PATH {
            return super::json(r#"{"timeZone":"UTC","revision":1}"#);
        }
        if path == crate::history_recent::PATH {
            return reply(404, &[], "legacy server without Recent endpoint");
        }
        let period = path
            .strip_prefix(&format!("{TOP_PATH}?period="))
            .unwrap()
            .strip_suffix("&kind=tracks")
            .unwrap();
        let call = requests.fetch_add(1, Ordering::SeqCst);
        if (1..=3).contains(&call) {
            return reply(503, &[], "transient");
        }
        let empty = call == 4;
        let items = if empty {
            json!([])
        } else {
            json!([{"id":"ranked-song","name":"","plays":7,"metadataMissing":true}])
        };
        super::json(&json!({"period":period,"kind":"tracks","timeZone":"UTC","startAt":"2026-03-01T00:00:00Z",
            "endAt":"2026-04-01T00:00:00Z","asOf":"2026-04-01T05:34:12Z","totalPlays": if empty { 0 } else { 7 }, "items":items}).to_string())
    });
    let hub = PersonalHub::default();
    let (a, _epoch) = bind(&wire, &hub);
    let mut calendar = Calendar::default();
    assert!(calendar.sync(Some(&a), false).data.is_none());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(wire.recorded().is_empty());
    assert!(calendar.sync(Some(&a), true).data.is_none());
    assert_eq!(advance(&mut calendar, &a).await.message, "Loading…");
    let good = advance(&mut calendar, &a).await.data.unwrap();
    assert_eq!(good.total, 7);
    assert_eq!(
        a.personal
            .cached_page(a.epoch, &Route::History)
            .unwrap()
            .rows[0]
            .title,
        "Legacy song"
    );
    calendar.sync(Some(&a), false);
    assert!(Arc::ptr_eq(
        &calendar.sync(Some(&a), true).data.unwrap(),
        &good
    ));
    assert!(Arc::ptr_eq(
        &advance(&mut calendar, &a).await.data.unwrap(),
        &good
    ));
    assert!(Arc::ptr_eq(
        &advance(&mut calendar, &a).await.data.unwrap(),
        &good
    ));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        4,
        "bounded retries preserve last-good"
    );

    calendar.sync(Some(&a), false);
    calendar.sync(Some(&a), true);
    advance(&mut calendar, &a).await;
    let empty = advance(&mut calendar, &a).await;
    assert_eq!(empty.message, "No plays in this period");
    assert!(empty.data.unwrap().items.is_empty());
    a.session.set_offline(true);
    let before = wire.recorded().len();
    let offline = calendar.sync(Some(&a), true);
    assert!(!offline.can_write && offline.data.unwrap().total == 0);
    calendar.set_zone(&a, &offline.scope, "America/Los_Angeles");
    calendar.select("unit", "year");
    let unknown = calendar.sync(Some(&a), true);
    assert_eq!(unknown.message, "Top history isn’t saved offline");
    assert!(unknown.data.is_none());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(wire.recorded().len(), before);
    calendar.select("unit", "month");
    a.session.set_offline(false);
    hub.begin(1, 2);
    history_snapshot(&hub, 2);
    calendar.sync(Some(&a), true);
    advance(&mut calendar, &a).await;
    assert_eq!(advance(&mut calendar, &a).await.data.unwrap().total, 7);
    let entered = calendar.sync(Some(&a), false);
    assert!(entered.data.is_some());
    calendar.sync(Some(&a), true); // cancellation before a preferences request can run
    calendar.sync(Some(&a), false);
    let before = wire.recorded().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(wire.recorded().len(), before);
    // Observe the existing Recent clear event; Top must drop all retained keys.
    hub.receive(
        1,
        2,
        serde_json::from_value(
            json!({"change":{"recent":{"removed":[{"id":"legacy-event"}],"inserted":[]}}}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        a.personal
            .history_calendar_stamp(&a, *a.session.network_changes().borrow())
            .unwrap()
            .0
            .is_some()
    );
    a.session.set_offline(true);
    assert!(calendar.sync(Some(&a), true).data.is_none());
    assert!(
        a.personal
            .cached_page(a.epoch, &Route::History)
            .unwrap()
            .rows
            .is_empty()
    );
    assert_eq!(wire.recorded().len(), before);
    for request in wire.recorded() {
        assert_eq!(request.header("cookie"), Some("spofify_session=synthetic"));
        assert_eq!(request.header("cache-control"), Some("no-cache, no-store"));
        assert!(request.first_line.starts_with("GET "));
        assert!(request.body.is_empty());
    }

    let old_wire = Wire::new(vec![reply(404, &[], "old"), reply(404, &[], "old")]);
    let old_hub = PersonalHub::default();
    let (old, _old_epoch) = bind(&old_wire, &old_hub);
    calendar.sync(Some(&old), true);
    let unavailable = advance(&mut calendar, &old).await;
    assert!(unavailable.data.is_none());
    assert_eq!(unavailable.message, "Top history unavailable");
    assert_eq!(
        old.api
            .history_recent(&old.session)
            .await
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(
        old.personal
            .cached_page(old.epoch, &Route::History)
            .unwrap()
            .rows[0]
            .title,
        "Legacy song"
    );
    assert_eq!(old_wire.recorded().len(), 2);
}
