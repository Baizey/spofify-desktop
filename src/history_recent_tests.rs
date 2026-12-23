use std::{path::PathBuf, sync::Arc, time::Duration};

use serde::Deserialize;
use serde_json::json;
use tokio::time::timeout;

use super::{Reader, rows};

#[path = "history_row_play_fixture.rs"]
mod history_row_play_fixture;
use crate::{
    api::{Api, Origin, RememberedLogin, library::HistoryEntry},
    desk::{Access, cached_local_page},
    pages::{Page, Route},
    personal::PersonalUpdate,
    personal_bridge::PersonalHub,
    socket::{self, DeviceIdentity, EventKind},
};

fn entry(event: &str, track: &str, origin: Option<&str>, nanos: u32) -> HistoryEntry {
    serde_json::from_value::<crate::api::library::WireHistory>(json!({
        "id":event, "origin":origin, "playedAt":format!("2026-06-10T10:00:00.{nanos:09}Z"),
        "track":{"kind":"track", "id":track, "name":"Same title", "hasAudio":true,
        "coverage":{"tracks":1,"inLibrary":1,"albums":0}},
    }))
    .unwrap()
    .project()
    .unwrap()
}

#[test]
fn exact_event_precedes_nanos_sort_and_track_identity_dedup() {
    let feed = [
        entry("overlap", "song-a", None, 10),
        entry("prior", "song-b", None, 8),
    ];
    let local = [
        entry("overlap", "song-a", Some("online"), 99),
        entry("overlap", "song-c", Some("offline"), 11),
        entry("new", "song-b", Some("offline"), 13),
    ];
    let result = rows(Some(&feed), &[], &local);
    assert_eq!(
        result,
        [local[2].clone(), local[1].clone(), feed[0].clone()]
    );
}

#[test]
fn full_recent_owns_remote_rows_even_when_empty() {
    let feed = [
        entry("a", "song-a", None, 11),
        entry("b", "song-b", None, 10),
    ];
    let legacy = [
        entry("old", "old-track", None, 99),
        entry("b", "song-b", None, 98), // Stale data for an event in both sources.
        entry("repeat", "old-track", None, 97),
    ];
    let local = [entry("local", "local-track", Some("offline"), 9)];
    assert_eq!(rows(None, &legacy, &[]), legacy[..2]);
    assert!(rows(Some(&[]), &legacy, &[]).is_empty());
    assert_eq!(rows(Some(&[]), &legacy, &local), local);
    assert_eq!(rows(Some(&feed), &legacy, &[]), feed);
}

#[test]
fn history_is_capped_only_after_combining_and_deduping_identities() {
    let feed: Vec<_> = (0..100)
        .map(|i| entry(&format!("event-{i}"), &format!("track-{i}"), None, 900 - i))
        .collect();
    let mut local: Vec<_> = (0..39)
        .map(|i| entry(&format!("repeat-{i}"), "track-0", Some("offline"), 950 - i))
        .collect();
    local.insert(0, entry("extra", "extra-track", Some("offline"), 999));
    let result = rows(Some(&feed), &[], &local);
    assert_eq!(result.len(), 100);
    assert_eq!(result[..2], local[..2]);
    assert_eq!(result[2..], feed[1..99]);
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    username: String,
    password: String,
    user_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Description {
    path: String,
    expected_track_ids: Vec<String>,
    excluded_track_id: String,
    other_expected_track_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ready {
    origin: String,
    #[serde(flatten)]
    account: Account,
    other_account: Account,
    history_recent: Description,
}

async fn login(origin: &Origin, account: &Account, hub: &PersonalHub) -> Access {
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

fn visible_ids<'a>(page: &'a Page, entries: &'a [HistoryEntry]) -> Vec<&'a str> {
    page.rows
        .iter()
        .map(|row| {
            let crate::pages::RowKey::HistoryEvent(key) = &row.key else {
                panic!("expected HistoryEvent")
            };
            let entry = entries
                .iter()
                .find(|e| key == &format!("{}:{}", super::origin(e), e.id))
                .unwrap();
            if entry.metadata_missing || !entry.track.has_audio {
                assert!(!row.playable);
            }
            entry.track.id.as_str()
        })
        .collect()
}

pub(crate) async fn until_history(access: &Access, ready: impl Fn(&Page) -> bool) -> Page {
    let mut updates = access.personal.changes();
    timeout(Duration::from_secs(8), async {
        loop {
            if let Some(page) = access.personal.cached_page(access.epoch, &Route::History)
                && ready(&page)
            {
                return page;
            }
            updates.changed().await.unwrap();
        }
    })
    .await
    .expect("History projection did not become ready")
}

#[tokio::test]
#[ignore = "requires scripts/acceptance/history_recent.py and the real Go --history-recent fixture"]
async fn real_go_history_recent() {
    let ready: Ready =
        serde_json::from_str(&std::env::var("SPOFIFY_HISTORY_RECENT_FIXTURE").unwrap()).unwrap();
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
    let origin = Origin::parse(&ready.origin).unwrap();
    let desc = ready.history_recent;
    assert_eq!(desc.path, super::PATH);
    assert_eq!(desc.expected_track_ids.len(), 100);
    assert!(!desc.expected_track_ids.contains(&desc.excluded_track_id));
    let epoch = Arc::new(1.into());
    let hub = PersonalHub::default();
    let access = login(&origin, &ready.account, &hub).await;
    hub.bind_cache(Some(&access), &epoch);
    let entries = access.api.history_recent(&access.session).await.unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|e| e.track.id.as_str())
            .collect::<Vec<_>>(),
        desc.expected_track_ids
    );
    let mut peer = socket::spawn(
        access.api.clone(),
        access.session.clone(),
        DeviceIdentity {
            device_id: "desktop-recent-fixture".into(),
            name: "Desktop Recent fixture".into(),
            can_play: true,
        },
    )
    .unwrap();
    timeout(Duration::from_secs(8), async {
        loop {
            let event = peer.events.recv().await.unwrap();
            match event.kind {
                EventKind::ClaimRequested(reply) => {
                    reply.send(socket::Claim::default()).unwrap_or_default()
                }
                EventKind::Snapshot(_) => hub.begin(access.epoch, event.generation),
                EventKind::Personal(update) => {
                    let update = serde_json::from_value(update).unwrap();
                    if let PersonalUpdate::Snapshot(snapshot) = &update {
                        assert_eq!(snapshot.recent.len(), 40);
                        hub.receive_stamped(
                            access.epoch,
                            event.generation,
                            update,
                            event.personal_stamp,
                        )
                        .unwrap();
                        peer.mark_personal_applied(event.personal_stamp.unwrap());
                        break;
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .expect("Go socket initial account history");
    let mut reader = Reader::default();
    reader.update(Some(&access));
    let page = until_history(&access, |p| p.rows.len() == 100).await;
    assert_eq!(visible_ids(&page, &entries), desc.expected_track_ids);
    reader.update(None);
    hub.flush_cache().await;

    let other_hub = PersonalHub::default();
    let other = login(&origin, &ready.other_account, &other_hub).await;
    other_hub.bind_cache(Some(&other), &epoch);
    assert!(
        other
            .personal
            .cached_page(other.epoch, &Route::History)
            .is_none()
    );
    let other_entries = other.api.history_recent(&other.session).await.unwrap();
    assert_eq!(
        other_entries
            .iter()
            .map(|e| e.track.id.as_str())
            .collect::<Vec<_>>(),
        desc.other_expected_track_ids
    );
    reader.update(Some(&other));
    let page = until_history(&other, |p| p.rows.len() == other_entries.len()).await;
    assert_eq!(
        visible_ids(&page, &other_entries),
        desc.other_expected_track_ids
    );
    reader.update(None);

    let RememberedLogin::Offline(grant) = access.api.remembered_login(&access.session).unwrap()
    else {
        panic!("fixture login did not make a local grant")
    };
    let (api, session) = grant.admit(&origin, &ready.account.username).unwrap();
    assert!(session.is_local_only() && session.is_offline());
    let restored = PersonalHub::default();
    let offline = Access {
        api: Arc::new(api),
        session,
        epoch: 1,
        offline: true,
        personal: restored.access(),
    };
    restored.bind_cache(Some(&offline), &epoch);
    reader.update(Some(&offline));
    let page = cached_local_page(&offline, &Route::History).await.unwrap();
    assert_eq!(visible_ids(&page, &entries), desc.expected_track_ids);
    assert!(page.local_audio && page.rows.iter().all(|row| !row.playable));

    // Simulate another computer going offline, playing the same recording twice,
    // then quitting. A third, older backfill lies outside the 40-row socket tail.
    use crate::{
        history_calendar::{Kind, Zone},
        personal_cache::{
            Listening, Scope,
            receipts::{Origin as PlayOrigin, Pending},
        },
    };
    let zone = Zone::parse("UTC").unwrap();
    let before = access
        .api
        .history_top(&access.session, "all", Kind::Tracks, &zone)
        .await
        .unwrap()
        .total;
    let track = entries[0].track.clone();
    assert!(track.duration_ms >= 31_000);
    let yesterday = chrono::Utc::now().date_naive().pred_opt().unwrap();
    let at = yesterday
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis() as u64;
    let scope = Scope::new(&offline).unwrap();
    let mut listening = Listening::default();
    let shared = format!("v3:{}", "a".repeat(64));
    for (event, origin, when) in [
        (shared.as_str(), PlayOrigin::Online, 1_600_000_000_000),
        ("repeat-1", PlayOrigin::Offline, at),
        ("repeat-2", PlayOrigin::Offline, at + 60_000),
    ] {
        assert!(listening.observe(event, Some((1, 0)), true).is_none());
        assert!(listening.observe(event, Some((1, 30_000)), true).is_none());
        let mut qualification = listening.observe(event, Some((1, 31_000)), true).unwrap();
        qualification.occurred_at_ms = when;
        restored.record_play(
            offline.epoch,
            Pending::new(event.into(), origin, qualification, track.clone()),
        );
    }
    restored.flush_cache().await;
    let pending = scope.pending();
    assert_eq!(pending.len(), 3);
    assert_eq!(
        access.api.history_recent(&access.session).await.unwrap(),
        entries
    );
    restored.bind_cache(None, &epoch);
    drop(offline);
    drop(restored);

    reader.update(Some(&access));
    let uploader = PersonalHub::default();
    let online = login(&origin, &ready.account, &uploader).await;
    uploader.bind_cache(Some(&online), &epoch);
    timeout(Duration::from_secs(10), async {
        let mut edits = 0;
        let mut backfill = false;
        while edits < 3 {
            let event = peer.events.recv().await.unwrap();
            if let EventKind::Personal(update) = event.kind {
                let update = serde_json::from_value(update).unwrap();
                if let PersonalUpdate::Change(change) = &update
                    && let Some(edit) = &change.recent
                {
                    backfill |= edit.inserted.is_empty() && edit.removed.is_empty();
                    edits += 1;
                }
                hub.receive_stamped(access.epoch, event.generation, update, event.personal_stamp)
                    .unwrap();
                peer.mark_personal_applied(event.personal_stamp.unwrap());
            }
        }
        assert!(backfill);
        while !scope.pending().is_empty() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the second computer sees both repeats and the backfill");
    // A lost ACK must never duplicate history. Both accounts remain isolated.
    online
        .api
        .post_play_receipt(&online.session, &pending[2].receipt)
        .await
        .unwrap();
    let recent = access.api.history_recent(&access.session).await.unwrap();
    assert_eq!(recent.len(), 100);
    assert_eq!(recent[0].id, "repeat-2");
    assert_eq!(recent.iter().filter(|e| e.track.id == track.id).count(), 1);
    until_history(&access, |p| {
        p.rows.first().is_some_and(|row| {
            matches!(
                &row.key, crate::pages::RowKey::HistoryEvent(id) if id == "offline:repeat-2"
            )
        })
    })
    .await;
    let week = access
        .api
        .history_week(&access.session, &zone)
        .await
        .unwrap();
    let index = 6 - (week.today - yesterday).num_days() as usize;
    assert_eq!(week.counts[index], 2);
    assert_eq!(week.total, 2);
    let top = access
        .api
        .history_top(&access.session, "all", Kind::Tracks, &zone)
        .await
        .unwrap();
    assert_eq!(top.total, before + 3);
    // The old play belongs to September 2020, not the month of the upload.
    for period in ["2020", "2020-09"] {
        let bucket = access
            .api
            .history_top(&access.session, period, Kind::Tracks, &zone)
            .await
            .unwrap();
        assert_eq!(bucket.total, 1);
        assert_eq!(bucket.items[0].id, track.id);
    }
    assert_eq!(
        other.api.history_recent(&other.session).await.unwrap(),
        other_entries
    );
    assert_eq!(
        other
            .api
            .history_week(&other.session, &zone)
            .await
            .unwrap()
            .total,
        0
    );
}
