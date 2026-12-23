use crate::{
    desk::Access,
    history_calendar::{Calendar, Kind, Leaf, Zone},
    pages::Route,
    personal_bridge::PersonalHub,
};
use serde_json::json;

#[tokio::test]
async fn top_v1_builds_only_exact_authenticated_no_store_queries() {
    let api = Origin::parse("http://127.0.0.1:12345").and_then(Api::new).unwrap();
    let session = api.test_session();
    for (period, kind, zone, encoded) in [
        ("all", Kind::Tracks, "+05:45", "%2B05%3A45"),
        ("2024", Kind::Albums, "UTC", "UTC"),
        ("2024-12", Kind::Artists, "America/Los_Angeles", "America%2FLos_Angeles"),
        ("2024-01", Kind::Genres, "-03:30", "-03%3A30"),
    ] {
        let zone = Zone::parse(zone).unwrap();
        let request = api.history_top_request(&session, period, kind, &zone).unwrap().build().unwrap();
        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(request.url().path(), "/api/me/history/v1/top");
        assert_eq!(request.url().query().unwrap(), format!("period={period}&kind={}&timeZone={encoded}", kind.as_str()));
        assert_eq!(request.headers()[header::COOKIE], "spofify_session=synthetic");
        assert_eq!(request.headers()[header::CACHE_CONTROL], "no-cache, no-store");
        assert!(request.body().is_none());
    }
}

fn bind(wire: &Wire, hub: &PersonalHub) -> (Access, Arc<std::sync::atomic::AtomicU64>) {
    let api = Arc::new(wire.api());
    let access = Access { session: api.test_session(), api, epoch: 1, offline: false, personal: hub.access() };
    let epoch = Arc::new(1.into());
    hub.bind_cache(Some(&access), &epoch);
    hub.begin(1, 1);
    hub.receive(1, 1, serde_json::from_value(json!({"snapshot":{"playlists":[],"recent":[{
        "id":"legacy-event", "playedAt":"2026-03-15T00:00:00Z", "track":{"kind":"track","id":"legacy-track","name":"Legacy song","hasAudio":false,
        "coverage":{"tracks":1,"inLibrary":0,"albums":0}}
    }]}})).unwrap()).unwrap();
    (access, epoch)
}

#[tokio::test]
#[ignore = "requires scripts/acceptance/history_calendar.py --synthetic-only disposable profile"]
async fn synthetic_history_calendar_reader() {
    assert_eq!(std::env::var("SPOFIFY_HISTORY_CALENDAR_SYNTHETIC").unwrap(), "1");
    assert_eq!(std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()), std::env::current_dir().unwrap().join("data"));
    let mut weekly_reads = 0;
    let wire = Wire::with_responder(Vec::new(), move |request, _| {
        assert_eq!(request.header("cookie"), Some("spofify_session=synthetic"));
        assert_eq!(request.header("cache-control"), Some("no-cache, no-store"));
        assert!(request.body.is_empty());
        if request.first_line == "GET /api/me/history/v1/week?timeZone=%2B05%3A45 HTTP/1.1" {
            weekly_reads += 1;
            return super::json(&json!({"today":"2026-03-15", "counts":[110,0,2,0,0,0,weekly_reads]}).to_string());
        }
        assert_eq!(request.first_line, "GET /api/me/history/v1/top?period=all&kind=tracks&timeZone=%2B05%3A45 HTTP/1.1");
        super::json(r#"{"period":"all","kind":"tracks","timeZone":"+05:45","asOf":"2026-04-01T05:34:12Z","totalPlays":7,"items":[{"id":"ranked-song","name":"","plays":7,"metadataMissing":true}]}"#)
    });
    let hub = PersonalHub::default();
    let (a, _epoch) = bind(&wire, &hub);
    let mut calendar = Calendar::default();
    let east = Zone::parse("+05:45").unwrap();
    let utc = Zone::parse("UTC").unwrap();
    assert!(calendar.sync(Some(&a), None, &east).data.is_none());
    // The rail reads all plays without a visit to History. The raw socket has just one row.
    tokio::time::timeout(Duration::from_secs(5), calendar.wait()).await.unwrap();
    calendar.sync(Some(&a), Some(Leaf::Top), &east);
    assert_eq!(calendar.weekly.as_ref().unwrap().total, 113);
    tokio::time::timeout(Duration::from_secs(5), calendar.wait()).await.unwrap();
    assert_eq!(calendar.sync(Some(&a), Some(Leaf::Top), &east).data.unwrap().total, 7);
    // An upload older than the socket tail still changes the calendar projections.
    hub.receive(1, 1, serde_json::from_value(json!({"change":{"recent":{}}})).unwrap()).unwrap();
    calendar.sync(Some(&a), Some(Leaf::Top), &east);
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(5), calendar.wait()).await.unwrap();
        calendar.sync(Some(&a), Some(Leaf::Top), &east);
    }
    assert_eq!(calendar.weekly.as_ref().unwrap().total, 114);
    a.session.set_offline(true);
    assert_eq!(calendar.sync(Some(&a), Some(Leaf::Top), &east).data.unwrap().total, 7);
    assert!(calendar.sync(Some(&a), Some(Leaf::Top), &utc).data.is_none());
    assert!(calendar.sync(Some(&a), Some(Leaf::Month), &east).data.is_none());
    assert_eq!(wire.recorded().len(), 4);
    assert_eq!(a.api.history_week(&a.session, &east).await.unwrap_err(), OFFLINE);

    let old_wire = Wire::new(vec![reply(404, &[], "unavailable"); 2]);
    let old_hub = PersonalHub::default();
    let (old, _epoch) = bind(&old_wire, &old_hub);
    calendar.sync(Some(&old), Some(Leaf::Top), &east);
    assert!(calendar.weekly.is_none());
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(5), calendar.wait()).await.unwrap();
        calendar.sync(Some(&old), Some(Leaf::Top), &east);
    }
    assert_eq!(calendar.sync(Some(&old), Some(Leaf::Top), &east).message, "Rankings unavailable");
    assert_eq!(old_wire.recorded().len(), 2);
    assert!(calendar.weekly.is_none());
    assert_eq!(old.personal.cached_page(old.epoch, &Route::History).unwrap().rows[0].title, "Legacy song");
}
