use std::{path::PathBuf, sync::atomic::AtomicU64};

use serde_json::json;

use super::*;
use crate::{
    api::{Api, Origin},
    personal_bridge::PersonalHub,
};

fn at(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value).unwrap().to_utc()
}

#[test]
fn exact_month_and_year_use_account_zone_not_utc_or_device_time() {
    let ny = chrono_tz::America::New_York;
    let utc = chrono_tz::UTC;
    let month = Selection::default();
    let year = Selection {
        year: true,
        ..month
    };
    let bucket = |selection: Selection, instant, zone| {
        selection.bucket(at(instant), zone, Locale::fr_FR).unwrap()
    };
    let before = "2024-04-01T03:59:59.999999999Z";
    let boundary = "2024-04-01T04:00:00Z";
    let after = "2024-04-01T04:00:00.000000001Z";
    assert_eq!(bucket(month, before, utc).0.period, "2024-04");
    assert_eq!(bucket(month, before, ny).0.period, "2024-03");
    assert_eq!(bucket(month, before, ny).1, "mars 2024");
    assert_eq!(bucket(month, boundary, ny).0.period, "2024-04");
    assert_eq!(bucket(month, after, ny).0.period, "2024-04");
    let instant = "2025-01-01T02:00:00Z";
    assert_eq!(bucket(year, instant, utc).0.period, "2025");
    assert_eq!(bucket(year, instant, ny).0.period, "2024");
}

#[test]
fn previous_and_next_span_arbitrary_periods_without_entering_the_future() {
    let zone = chrono_tz::America::New_York;
    // UTC has reached February; the account is still in January.
    let now = at("2025-02-01T04:59:59Z");
    let period =
        |selection: Selection| selection.bucket(now, zone, Locale::en_US).unwrap().0.period;
    let mut selection = Selection::default();
    selection.step(now, zone, 1);
    assert_eq!(period(selection), "2025-01");
    for expected in ["2024-12", "2024-11", "2024-10"] {
        selection.step(now, zone, -1);
        assert_eq!(period(selection), expected);
    }
    selection.set_unit(true, now, Some(zone));
    assert_eq!(period(selection), "2024");
    selection.step(now, zone, -1);
    assert_eq!(period(selection), "2023");
    selection.set_unit(false, now, Some(zone));
    assert_eq!(period(selection), "2023-12");
    selection.set_unit(true, now, Some(zone));
    for expected in ["2024", "2025", "2025"] {
        selection.step(now, zone, 1);
        assert_eq!(period(selection), expected);
    }
    selection.set_unit(false, now, Some(zone));
    assert_eq!(period(selection), "2025-01");
    for _ in 0..10 {
        selection.step(now, zone, -1);
    }
    assert_eq!(period(selection), "2024-03");
    let rolled = at("2025-02-01T05:00:00Z");
    assert_eq!(
        selection
            .bucket(rolled, zone, Locale::en_US)
            .unwrap()
            .0
            .period,
        "2024-03"
    );
    assert_eq!(
        selection
            .bucket(rolled, chrono_tz::UTC, Locale::en_US)
            .unwrap()
            .0
            .period,
        "2024-03"
    );
    assert_eq!(
        Selection::default()
            .bucket(rolled, zone, Locale::en_US)
            .unwrap()
            .0
            .period,
        "2025-02"
    );
    let first = at("0001-01-02T00:00:00Z");
    let mut selection = Selection::default();
    selection.step(first, zone, -1);
    assert_eq!(
        selection
            .bucket(first, zone, Locale::en_US)
            .unwrap()
            .0
            .period,
        "0001-01"
    );
}

#[test]
fn periods_and_zone_picker_only_accept_contract_values() {
    for value in ["0001", "9998", "0001-01", "9998-12"] {
        assert!(valid_period(value));
    }
    for value in [
        "0000",
        "9999-01",
        "2026-1",
        "2026-00",
        "2026-13",
        "2026-11-02",
        " 2026",
        "２０２６",
    ] {
        assert!(!valid_period(value));
    }
    assert_eq!(zones("UTC")[0], "UTC");
    assert_eq!(zones("new york")[0], "America/New_York");
    assert_eq!(zones("etc/gmt+11")[0], "Etc/GMT+11");
    assert!(zones("not/a/valid/name").is_empty());
    assert!(zones("").len() <= 6);
    assert!(zones("").iter().all(|zone| zone.parse::<Tz>().is_ok()));
}

fn envelope(items: serde_json::Value, total: u64) -> serde_json::Value {
    json!({"period":"2024-03", "kind":"tracks", "timeZone":"America/New_York",
        "startAt":"2024-03-01T05:00:00Z", "endAt":"2024-04-01T04:00:00Z",
        "asOf":"2024-04-01T07:00:00.123456789Z", "totalPlays":total, "items":items})
}

#[test]
fn envelope_keeps_exact_ids_and_valid_partial_or_empty_results() {
    let row = |id| {
        json!({"id":id,"name":"Same title","plays":2,"item":{
            "id":id,"kind":"track","name":"Same title","hasAudio":true,
            "albumId":"release","albumName":"Release","coverage":{"tracks":1,"inLibrary":1,"albums":1}
        }})
    };
    let missing = json!({"id":"missing","name":"","plays":1,"metadataMissing":true});
    let project = |value| {
        serde_json::from_value::<WireTop>(value)
            .ok()?
            .project("2024-03", Kind::Tracks)
    };
    let data = project(envelope(json!([row("a"), row("b"), missing]), 5)).unwrap();
    assert_eq!(
        data.items
            .iter()
            .map(|rank| rank.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b", "missing"]
    );
    let rendered = crate::pages::calendar_row(&data.items[0]);
    assert!(!rendered.playable && rendered.playback.is_none() && rendered.item.is_none());
    assert_eq!(
        rendered.music.album.unwrap().target,
        Some(crate::pages::Route::Album("release".into()))
    );
    let missing = crate::pages::calendar_row(&data.items[2]);
    assert_eq!(missing.title, "Unavailable track");
    assert!(!missing.playable && missing.route.is_none() && missing.music.credits.is_empty());
    assert_eq!(project(envelope(json!([]), 5)).unwrap().total, 5);
    assert_eq!(project(envelope(json!([]), 0)).unwrap().total, 0);
    assert!(project(envelope(json!([row("a"), row("a")]), 5)).is_none());
    assert!(project(envelope(json!([row("a")]), 0)).is_none());
    assert!(project(envelope(json!(vec![row("a"); 101]), 5)).is_none());
    let mut invalid = envelope(json!([row("a")]), 5);
    invalid["items"][0]["item"]["id"] = json!("b");
    assert!(project(invalid).is_none());
    let mut invalid = envelope(json!([]), 0);
    invalid["startAt"] = json!("2024-03-01T00:00:00-05:00");
    assert!(project(invalid).is_none());
}

#[test]
fn last_good_is_bounded_and_exact_and_successful_empty_replaces_it() {
    let key = |year, kind, zone| Key {
        period: format!("{year:04}"),
        kind,
        zone,
    };
    let tracks = |year| key(year, Kind::Tracks, chrono_tz::UTC);
    let data = |total| Snapshot {
        zone: chrono_tz::UTC,
        start: OffsetDateTime::UNIX_EPOCH,
        end: OffsetDateTime::UNIX_EPOCH,
        total,
        items: Vec::new(),
    };
    let mut cache = Cache::default();
    for year in 2020..=2028 {
        cache.put(tracks(year), data(57));
    }
    assert_eq!(cache.0.len(), CACHE_BUCKETS);
    assert!(cache.get(&tracks(2020)).is_none());
    assert!(
        cache
            .get(&key(2028, Kind::Genres, chrono_tz::UTC))
            .is_none()
    );
    assert!(
        cache
            .get(&key(2028, Kind::Tracks, chrono_tz::America::New_York))
            .is_none()
    );
    assert_eq!(cache.get(&tracks(2028)).unwrap().total, 57);
    cache.put(tracks(2028), data(0));
    assert_eq!(cache.get(&tracks(2028)).unwrap().total, 0);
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
struct Bucket {
    period: String,
    start_at: String,
    end_at: String,
    total_plays: u64,
    rankings: std::collections::BTreeMap<String, Vec<ExpectedRank>>,
}

#[derive(Deserialize)]
struct ExpectedRank {
    id: String,
    plays: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Description {
    top_path: String,
    preferences_path: String,
    time_zone: String,
    default_preferences: WirePreferences,
    month: Bucket,
    year: Bucket,
    other_month: Bucket,
    other_year: Bucket,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ready {
    origin: String,
    #[serde(flatten)]
    account: AccountLogin,
    other_account: AccountLogin,
    history_calendar: Description,
}

async fn login(origin: &Origin, account: &AccountLogin, hub: &PersonalHub) -> Access {
    let api = Arc::new(Api::new(origin.clone()).unwrap());
    let session = api
        .login_remembered(&account.username, &account.password)
        .await
        .unwrap();
    assert_eq!(
        api.authenticated_account(&session).unwrap().1,
        account.user_id
    );
    Access {
        api,
        session,
        epoch: 1,
        offline: false,
        personal: hub.access(),
    }
}

async fn expect_bucket(a: &Access, expected: &Bucket, zone: Tz) -> Snapshot {
    let parse = |s| OffsetDateTime::parse(s, &Rfc3339).unwrap();
    let mut tracks = None;
    for kind in [Kind::Tracks, Kind::Artists, Kind::Albums, Kind::Genres] {
        let data = a
            .api
            .history_top(&a.session, &expected.period, kind)
            .await
            .unwrap();
        assert_eq!(
            (data.zone, data.start, data.end, data.total),
            (
                zone,
                parse(&expected.start_at),
                parse(&expected.end_at),
                expected.total_plays
            )
        );
        assert_eq!(
            data.items
                .iter()
                .map(|r| (r.id.as_str(), r.plays))
                .collect::<Vec<_>>(),
            expected.rankings[kind.as_str()]
                .iter()
                .map(|r| (r.id.as_str(), r.plays))
                .collect::<Vec<_>>()
        );
        assert!(
            data.items
                .iter()
                .all(|r| !crate::pages::calendar_row(r).playable)
        );
        if kind == Kind::Genres {
            assert!(data.items.iter().all(|r| r.item.is_none()));
        }
        if kind == Kind::Tracks {
            tracks = Some(data);
        }
    }
    tracks.unwrap()
}

async fn finish(calendar: &mut Calendar, a: &Access, instant: DateTime<Utc>) -> View {
    let result = tokio::time::timeout(Duration::from_secs(8), calendar.wait())
        .await
        .unwrap();
    assert!(result.is_some());
    calendar.complete(result);
    calendar.sync_at(Some(a), true, instant)
}

#[tokio::test]
#[ignore = "requires scripts/acceptance/history_calendar.py and exact Go --history-calendar fixture"]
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
    assert_eq!(
        PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()),
        std::env::current_dir().unwrap().join("data")
    );
    let fixture = ready.history_calendar;
    assert_eq!(fixture.top_path, TOP_PATH);
    assert_eq!(fixture.preferences_path, PREFERENCES_PATH);
    let zone = fixture.time_zone.parse::<Tz>().unwrap();
    let defaults = fixture.default_preferences.project().unwrap();
    assert_eq!(
        defaults,
        Preferences {
            zone: chrono_tz::UTC,
            revision: 1
        }
    );
    let origin = Origin::parse(&ready.origin).unwrap();
    let hub = PersonalHub::default();
    let access = login(&origin, &ready.account, &hub).await;
    let epoch = Arc::new(AtomicU64::new(1));
    hub.bind_cache(Some(&access), &epoch);
    hub.begin(1, 1);
    assert_eq!(
        access
            .api
            .history_preferences(&access.session)
            .await
            .unwrap(),
        defaults
    );
    assert_eq!(
        access
            .api
            .set_history_time_zone(&access.session, defaults.zone, 1)
            .await
            .unwrap(),
        defaults
    );
    let before = at("2024-03-01T04:59:59.999999999Z");
    let boundary = at("2024-03-01T05:00:00Z");
    let mut calendar = Calendar::default();
    assert!(
        calendar
            .sync_at(Some(&access), false, before)
            .data
            .is_none()
    );
    calendar.sync_at(Some(&access), true, before);
    let view = finish(&mut calendar, &access, before).await;
    assert_eq!(view.zone, Some(defaults.zone));
    assert_eq!(calendar.key.as_ref().unwrap().period, "2024-03");
    let initial = finish(&mut calendar, &access, before).await;
    let utc = initial.data.unwrap();
    assert_eq!(
        utc.start,
        OffsetDateTime::parse("2024-03-01T00:00:00Z", &Rfc3339).unwrap()
    );

    // Another writer moves the account zone. A stale desktop write must read
    // the new state, never replay its proposed zone over the new revision.
    let changed = access
        .api
        .set_history_time_zone(&access.session, zone, 1)
        .await
        .unwrap();
    assert_eq!(changed, Preferences { zone, revision: 2 });
    calendar.set_zone(&access, &initial.scope, "America/Los_Angeles");
    assert!(calendar.sync_at(Some(&access), true, before).saving);
    let conflict = finish(&mut calendar, &access, before).await;
    assert!(conflict.changed_elsewhere && conflict.data.is_none());
    assert_eq!(conflict.zone, Some(zone));
    assert_eq!(calendar.key.as_ref().unwrap().period, "2024-02");
    calendar.sync_at(Some(&access), true, boundary);
    assert_eq!(calendar.key.as_ref().unwrap().period, "2024-03");
    let march = finish(&mut calendar, &access, boundary).await;
    let tracks = expect_bucket(&access, &fixture.month, zone).await;
    assert_eq!(march.data.as_deref(), Some(&tracks));
    assert_ne!(utc.end, tracks.end);
    assert_ne!(utc.items, tracks.items);
    assert_eq!(tracks.total, 6);
    assert!(
        tracks
            .items
            .iter()
            .any(|r| r.metadata_missing && r.item.is_none())
    );
    let named: Vec<_> = tracks.items.iter().filter(|r| r.item.is_some()).collect();
    assert!(
        named
            .iter()
            .any(|a| named.iter().any(|b| a.id != b.id && a.name == b.name))
    );
    assert!(
        named
            .iter()
            .any(|r| r.item.as_ref().is_some_and(|item| !item.has_audio))
    );
    assert_eq!(expect_bucket(&access, &fixture.year, zone).await.total, 11);
    assert_eq!(
        access
            .api
            .history_preferences(&access.session)
            .await
            .unwrap(),
        changed
    );
    assert!(
        !access
            .api
            .history_recent(&access.session)
            .await
            .unwrap()
            .is_empty()
    );

    // Same process, distinct account: the memory result is not inherited even
    // before the replacement account has issued any Top request.
    let other_hub = PersonalHub::default();
    let other = login(&origin, &ready.other_account, &other_hub).await;
    other_hub.bind_cache(Some(&other), &epoch);
    other_hub.begin(1, 1);
    assert!(
        calendar
            .sync_at(Some(&other), false, boundary)
            .data
            .is_none()
    );
    assert_eq!(
        other.api.history_preferences(&other.session).await.unwrap(),
        defaults
    );
    assert_eq!(
        expect_bucket(&other, &fixture.other_month, defaults.zone)
            .await
            .total,
        2
    );
    assert_eq!(
        expect_bucket(&other, &fixture.other_year, defaults.zone)
            .await
            .total,
        2
    );
    assert_eq!(
        access
            .api
            .history_preferences(&access.session)
            .await
            .unwrap(),
        changed
    );
}
