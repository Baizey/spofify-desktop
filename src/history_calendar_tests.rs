use super::*;
use crate::api::{Api, Origin};
use serde_json::{Value, json};

fn now(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .unwrap()
        .with_timezone(&Utc)
}

fn envelope(period: &str, zone: &str) -> Value {
    let mut value = json!({"period":period,"kind":"tracks","timeZone":zone,
    "asOf":"2026-03-01T04:31:00Z","totalPlays":5,"items":[
        {"id":"first","name":"Same title","plays":2,"metadataMissing":true},
        {"id":"second","name":"Same title","plays":2,"metadataMissing":true}
    ]});
    if period != "all" {
        value["startAt"] = "2026-02-01T05:00:00Z".into();
        value["endAt"] = "2026-03-01T05:00:00Z".into();
    }
    value
}

fn project(value: Value, period: &str, zone: &Zone) -> Option<Snapshot> {
    serde_json::from_value::<WireTop>(value)
        .ok()?
        .project(period, Kind::Tracks, zone)
}

#[test]
fn week_requires_seven_counts_and_a_real_date_without_overflow() {
    let project = |value| serde_json::from_value::<WireWeek>(value).ok()?.project();
    for counts in [
        json!([1, 2]),
        json!([0, 0, 0, 0, 0, 0, -1]),
        json!([u64::MAX, 0, 0, 0, 0, 0, 1]),
    ] {
        assert!(project(json!({"today":"2026-01-01","counts":counts})).is_none());
    }
    assert!(project(json!({"today":"2026-02-29","counts":[0,0,0,0,0,0,0]})).is_none());
    let zero = project(json!({"today":"2026-01-01","counts":[0,0,0,0,0,0,0]})).unwrap();
    assert_eq!(zero.total, 0);
}

#[test]
fn exact_zone_and_all_time_envelope_preserve_rank_order() {
    let utc = Zone::parse("UTC").unwrap();
    let fixed = Zone::parse("+05:45").unwrap();
    let all = project(envelope("all", "+05:45"), "all", &fixed).unwrap();
    assert!(all.bounds.is_none());
    assert_eq!(all.total, 5);
    assert_eq!(
        all.items
            .iter()
            .map(|rank| rank.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert!(project(envelope("all", "+05:45"), "all", &utc).is_none());
    let mut invalid = envelope("all", "UTC");
    invalid["startAt"] = Value::Null;
    assert!(project(invalid, "all", &utc).is_none());
    let mut invalid = envelope("all", "UTC");
    invalid["endAt"] = "2026-03-01T00:00:00Z".into();
    assert!(project(invalid, "all", &utc).is_none());
    let cal = envelope("2026-02", "UTC");
    assert!(
        project(cal.clone(), "2026-02", &utc)
            .unwrap()
            .bounds
            .is_some()
    );
    let mut invalid = cal.clone();
    invalid.as_object_mut().unwrap().remove("endAt");
    assert!(project(invalid, "2026-02", &utc).is_none());
    let mut invalid = cal;
    invalid["asOf"] = "2026-03-01T04:31:00+05:45".into();
    assert!(project(invalid, "2026-02", &utc).is_none());
}

#[test]
fn period_and_zone_boundaries_are_exact() {
    for value in ["all", "0001", "9998", "2026-01", "2026-12"] {
        assert!(valid_period(value));
    }
    for value in [
        "",
        "ALL",
        "0000",
        "9999",
        "2026-1",
        "2026-00",
        "2026-13",
        "2026-12-01",
    ] {
        assert!(!valid_period(value));
    }
    for value in ["UTC", "US/Pacific", "+14:00", "-14:00", "+05:45", "+00:00"] {
        assert_eq!(Zone::parse(value).unwrap().as_str(), value);
    }
    for value in [
        "+14:01", "-14:30", "+00:60", "+2:00", "03:00", "+03.00", " Mars ",
    ] {
        assert!(Zone::parse(value).is_none(), "{value}");
    }
}

#[test]
fn explicit_calendar_jumps_are_pinned_and_direct_unit_switches_keep_the_anchor() {
    let zone = Zone::parse("America/Los_Angeles").unwrap();
    let mut cal = Calendar::default();
    let midnight = now("2026-03-01T00:04:00Z");
    assert_eq!(
        cal.sync_at(None, Some(Leaf::Month), &zone, midnight)
            .period_key,
        "2026-02"
    );
    cal.select_at("jump", "2026-03", midnight); // future in device zone
    assert_eq!(
        cal.sync_at(None, Some(Leaf::Month), &zone, midnight)
            .period_key,
        "2026-02"
    );
    cal.select_at("jump", "2019-04", midnight);
    cal.select_at("kind", "albums", midnight);
    let past = cal.sync_at(None, Some(Leaf::Month), &zone, midnight);
    assert_eq!(past.period_key, "2019-04");
    let top = cal.sync_at(None, Some(Leaf::Top), &zone, midnight);
    assert_eq!((top.period_key.as_str(), top.kind), ("all", "albums"));
    cal.sync_at(None, None, &zone, midnight);
    assert_eq!(
        cal.sync_at(None, Some(Leaf::Month), &zone, midnight)
            .period_key,
        "2019-04"
    );
    assert_eq!(
        cal.sync_at(None, Some(Leaf::Year), &zone, midnight)
            .period_key,
        "2019"
    );
    assert_eq!(
        cal.sync_at(None, Some(Leaf::Month), &zone, midnight)
            .period_key,
        "2019-12"
    );
    cal.sync_at(None, Some(Leaf::Year), &zone, midnight);
    cal.select_at("jump", "2026", midnight);
    assert_eq!(
        cal.sync_at(None, Some(Leaf::Month), &zone, midnight)
            .period_key,
        "2026-02"
    );
    let after = now("2026-03-01T09:00:00Z");
    assert_eq!(
        cal.sync_at(None, Some(Leaf::Month), &zone, after)
            .period_key,
        "2026-03"
    );
}

#[tokio::test]
async fn timezone_change_discards_a_ready_obsolete_fetch_and_does_not_read_its_cache_key() {
    let utc = Zone::parse("UTC").unwrap();
    let west = Zone::parse("America/Los_Angeles").unwrap();
    let instant = now("2026-03-01T04:30:00Z");
    let mut cal = Calendar::default();
    let before = cal.sync_at(None, Some(Leaf::Month), &utc, instant);
    cal.week.task = Some((1, tokio::spawn(std::future::pending())));
    cal.week.done = Some(Ok(WeekSnapshot {
        today: utc.date(instant),
        counts: [1; 7],
        total: 7,
    }));
    cal.top.task = Some((1, tokio::spawn(std::future::pending())));
    cal.top.done = Some(Ok(
        project(envelope("2026-03", "UTC"), "2026-03", &utc).unwrap()
    ));
    let after = cal.sync_at(None, Some(Leaf::Month), &west, instant);
    assert_eq!(after.period_key, "2026-02");
    assert_ne!(before.scope, after.scope);
    assert!(cal.top.cache.is_empty());
    assert!(cal.top.task.is_none() && cal.top.done.is_none());
    assert!(cal.week.cache.is_empty() && cal.week.task.is_none() && cal.week.done.is_none());
    assert_eq!(cal.week.key, Some((west.clone(), west.date(instant))));
    let tomorrow = instant + chrono::Days::new(1);
    cal.sync_at(None, None, &west, tomorrow);
    assert_eq!(cal.week.key, Some((west.clone(), west.date(tomorrow))));
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountLogin {
    username: String,
    password: String,
    user_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ready {
    origin: String,
    #[serde(flatten)]
    account: AccountLogin,
    other_account: AccountLogin,
    history_device_top: DeviceTop,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceTop {
    top_path: String,
    month: Bucket,
    year: Bucket,
    all: Bucket,
    utc_month: Bucket,
    fixed_offset_month: Bucket,
    other_month: Bucket,
    other_year: Bucket,
    other_all: Bucket,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bucket {
    period: String,
    time_zone: String,
    start_at: Option<String>,
    end_at: Option<String>,
    total_plays: u64,
    rankings: std::collections::HashMap<String, Vec<ExpectedRank>>,
}
#[derive(Deserialize)]
struct ExpectedRank {
    id: String,
    plays: u64,
}

async fn check_bucket(api: &Api, session: &Session, expected: &Bucket) {
    let zone = Zone::parse(&expected.time_zone).unwrap();
    let bounds = expected
        .start_at
        .as_deref()
        .zip(expected.end_at.as_deref())
        .map(|(start, end)| {
            (
                OffsetDateTime::parse(start, &Rfc3339).unwrap(),
                OffsetDateTime::parse(end, &Rfc3339).unwrap(),
            )
        });
    for kind in [Kind::Tracks, Kind::Artists, Kind::Albums, Kind::Genres] {
        let data = api
            .history_top(session, &expected.period, kind, &zone)
            .await
            .unwrap();
        assert_eq!(data.bounds, bounds);
        assert_eq!(data.total, expected.total_plays);
        assert_eq!(
            data.items
                .iter()
                .map(|rank| (rank.id.as_str(), rank.plays))
                .collect::<Vec<_>>(),
            expected.rankings[kind.as_str()]
                .iter()
                .map(|rank| (rank.id.as_str(), rank.plays))
                .collect::<Vec<_>>()
        );
    }
}

async fn login(api: &Api, account: &AccountLogin) -> Session {
    let session = api
        .login_remembered(&account.username, &account.password)
        .await
        .unwrap();
    assert_eq!(
        api.authenticated_account(&session).unwrap().1,
        account.user_id
    );
    session
}

#[tokio::test]
#[ignore = "requires scripts/acceptance/history_calendar.py and exact Go --history-device-top fixture"]
async fn real_go_history_calendar() {
    let ready: Ready =
        serde_json::from_str(&std::env::var("SPOFIFY_HISTORY_CALENDAR_FIXTURE").unwrap()).unwrap();
    assert!(
        ready
            .origin
            .strip_prefix("http://127.0.0.1:")
            .and_then(|p| p.parse::<u16>().ok())
            .is_some_and(|p| p != 0)
    );
    let api = Api::new(Origin::parse(&ready.origin).unwrap()).unwrap();
    let primary = login(&api, &ready.account).await;
    let other = login(&api, &ready.other_account).await;
    let fixture = ready.history_device_top;
    assert_eq!(fixture.top_path, "/api/me/history/v1/top");
    assert_eq!(
        [
            fixture.month.total_plays,
            fixture.year.total_plays,
            fixture.all.total_plays,
            fixture.utc_month.total_plays,
            fixture.fixed_offset_month.total_plays
        ],
        [6, 11, 15, 7, 7]
    );
    for expected in [
        &fixture.month,
        &fixture.year,
        &fixture.all,
        &fixture.utc_month,
        &fixture.fixed_offset_month,
    ] {
        check_bucket(&api, &primary, expected).await;
    }
    for expected in [
        &fixture.other_month,
        &fixture.other_year,
        &fixture.other_all,
    ] {
        check_bucket(&api, &other, expected).await;
    }
}
