//! Real-wire Desktop acceptance using only the disposable Go fixtures.

use super::{Account, Description, login, visible_ids};
use crate::{
    api::Origin,
    desk::{
        Access,
        playback_fixture::{DeskHarness, top_fixture_play},
    },
    engine::Command,
    history_recent::PATH,
    pages::{self, Route},
    personal_bridge::PersonalHub,
    playback_sync::Projection,
    player::{LocalQueue, Selection},
    playlist_pins,
    socket::{self, DeviceIdentity, EventKind, ResultStatus, Socket},
};
use serde::Deserialize;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{sync::watch, time::timeout};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ordered {
    path: String,
    expected_track_ids: Vec<String>,
    selected_track_id: String,
    unavailable_track_id: String,
    expected_queue_track_ids: Vec<String>,
    other_expected_track_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ready {
    origin: String,
    #[serde(flatten)]
    account: Account,
    other_account: Account,
    history_row_play: Option<Ordered>,
    history_recent: Option<Description>,
}

async fn open(
    access: &Access,
    id: &str,
    can_play: bool,
    ordered: bool,
) -> (Socket, u64, Projection) {
    let mut peer = socket::spawn(
        access.api.clone(),
        access.session.clone(),
        DeviceIdentity {
            device_id: id.into(),
            name: id.into(),
            can_play,
        },
    )
    .unwrap();
    let mut room = Projection::default();
    let generation = timeout(Duration::from_secs(8), async {
        loop {
            let event = peer.events.recv().await.unwrap();
            match event.kind {
                EventKind::ClaimRequested(reply) => {
                    reply.send(socket::Claim::default()).unwrap_or_default()
                }
                EventKind::Snapshot(snapshot) => {
                    assert_eq!(snapshot.ordered_track_play, ordered);
                    assert!(room.apply_snapshot(snapshot).applied());
                    break event.generation;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("Go fixture opening snapshot");
    (peer, generation, room)
}

async fn replacement(peer: &mut Socket, room: &mut Projection, id: &str, selected: &str) {
    timeout(Duration::from_secs(8), async {
        loop {
            if let EventKind::State(frame) = peer.events.recv().await.unwrap().kind
                && let Some(echo) = &frame.command
                && echo.id == id
            {
                let selection = serde_json::to_value(&echo.action).unwrap();
                assert_eq!(
                    selection["selection"],
                    serde_json::json!({"kind":"track","track":{"id":selected}})
                );
                assert!(room.apply_state(frame).applied());
                break;
            }
        }
    })
    .await
    .expect("Go fixture canonical Play delta");
}

#[tokio::test]
#[ignore = "requires scripts/acceptance/history_row_play.py and disposable Go fixtures"]
async fn desktop_history_row_play() {
    let ready: Ready =
        serde_json::from_str(&std::env::var("SPOFIFY_HISTORY_ROW_PLAY_FIXTURE").unwrap()).unwrap();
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
    let hub = PersonalHub::default();
    let access = login(&origin, &ready.account, &hub).await;
    let entries = access.api.history_recent(&access.session).await.unwrap();
    let page = pages::recent(&entries);
    let ordered = ready.history_row_play.is_some();
    let (path, expected, other_expected, selected, queue) =
        if let Some(desc) = &ready.history_row_play {
            assert_eq!(desc.expected_track_ids.len(), 4);
            assert_eq!(desc.expected_track_ids[1], desc.unavailable_track_id);
            assert_eq!(desc.expected_track_ids[2], desc.selected_track_id);
            assert_eq!(
                desc.expected_queue_track_ids,
                [
                    &desc.expected_track_ids[0],
                    &desc.expected_track_ids[2],
                    &desc.expected_track_ids[3]
                ]
                .map(|id| id.as_str())
            );
            (
                &desc.path,
                &desc.expected_track_ids,
                &desc.other_expected_track_ids,
                desc.selected_track_id.clone(),
                desc.expected_queue_track_ids.clone(),
            )
        } else {
            let desc = ready.history_recent.as_ref().unwrap();
            let selected = page
                .rows
                .iter()
                .filter(|row| row.playable)
                .nth(1)
                .unwrap()
                .id
                .clone();
            (
                &desc.path,
                &desc.expected_track_ids,
                &desc.other_expected_track_ids,
                selected.clone(),
                vec![selected],
            )
        };
    assert_eq!(path, PATH);
    assert_eq!(&visible_ids(&page, &entries), expected);
    let selected_index = page.rows.iter().position(|row| row.id == selected).unwrap();
    let (_, access_rx) = watch::channel(None);
    let (pins, _updates) = playlist_pins::start(access_rx, Arc::new(access.epoch.into()));
    let mut desk = DeskHarness::on_page(access.clone(), pins, Route::History, page.clone());
    desk.act("play", Some(selected_index)).await;
    let Some(Command::Scoped(1, command)) = desk.command() else {
        panic!("expected scoped Desk command")
    };
    let Command::Playback(action) = *command else {
        panic!("expected Desk Play")
    };
    let action = action.wire().unwrap();
    let sent = serde_json::to_value(&action).unwrap();
    let order = &sent["selection"]["orderedTrackIds"];
    assert!(order.is_array());
    if ordered {
        assert_eq!(*order, serde_json::json!(expected));
    }
    let selected_position = queue.iter().position(|id| id == &selected).unwrap();

    let (mut owner, _, mut owner_room) = open(&access, "fixture-owner", true, ordered).await;
    let (mut controller, generation, mut room) =
        open(&access, "fixture-controller", false, ordered).await;
    let other_hub = PersonalHub::default();
    let other = login(&origin, &ready.other_account, &other_hub).await;
    let other_entries = other.api.history_recent(&other.session).await.unwrap();
    assert_eq!(
        &visible_ids(&pages::recent(&other_entries), &other_entries),
        other_expected
    );
    let (_outside, _, outside_room) = open(&other, "fixture-owner", true, ordered).await;
    assert_ne!(outside_room.session_id(), room.session_id());
    assert_eq!(
        room.owner().unwrap().device_id.as_deref(),
        Some("fixture-owner")
    );
    let basis = room.basis(&action).unwrap();
    let id = controller
        .command(generation, basis.clone(), action.clone())
        .unwrap();
    assert!(room.register(id.clone(), basis, action));
    for (peer, room) in [(&mut owner, &mut owner_room), (&mut controller, &mut room)] {
        replacement(peer, room, &id, &selected).await;
        let state = room.confirmed().unwrap();
        assert_eq!(
            state
                .queue
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            queue
        );
        assert_eq!(state.current().unwrap().id, selected);
        assert_eq!(state.cursor.key, state.queue[selected_position].key);
        assert_eq!(state.collection_first, 0);
        assert!(state.queue.iter().all(|r| r.playback_context.is_none()
            && r.entry_id.is_none()
            && r.target_id.is_none()
            && r.occurrence_id.is_none()));
    }

    if let Some(desc) = ready.history_row_play {
        let bad_action = crate::player::Action::Play {
            selection: Selection::from(pages::track_selection(&desc.unavailable_track_id, None))
                .with_ordered_track_ids(desc.expected_track_ids),
            shuffle: false,
        }
        .wire()
        .unwrap();
        let basis = room.basis(&bad_action).unwrap();
        let revision = basis.revision;
        let bad_id = controller.command(generation, basis, bad_action).unwrap();
        timeout(Duration::from_secs(8), async {
            loop {
                match controller.events.recv().await.unwrap().kind {
                    EventKind::Result(result)
                        if result.id == bad_id && result.status.is_terminal() =>
                    {
                        assert_eq!(result.status, ResultStatus::Failed);
                        assert_eq!(result.revision, revision);
                        break;
                    }
                    EventKind::State(update) => {
                        room.apply_state(update);
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("Go fixture rejects unavailable selected track");
        assert_eq!(room.confirmed().unwrap().current().unwrap().id, selected);

        if std::env::var_os("SPOFIFY_HISTORY_ROW_PLAY_TOP").is_some() {
            use crate::history_calendar::{Kind, Zone};
            let utc = Zone::parse("UTC").unwrap();
            let offset = Zone::parse("+05:45").unwrap();
            let all = access
                .api
                .history_top(&access.session, "all", Kind::Tracks, &offset)
                .await
                .unwrap();
            assert!(all.bounds.is_none());
            assert!(all.items.iter().any(|rank| rank.id == selected));
            let top = access
                .api
                .history_top(&access.session, "2024", Kind::Tracks, &utc)
                .await
                .unwrap();
            assert!(top.bounds.is_some());
            assert!(all.total >= top.total);
            // Tie order is authoritative: compute the expected traversal from the displayed response.
            let expected = top
                .items
                .iter()
                .filter(|rank| rank.item.as_ref().is_some_and(|item| item.has_audio))
                .map(|rank| rank.id.clone())
                .collect::<Vec<_>>();
            assert!(top.items.len() >= 3 && expected.len() >= 2);
            let offset = expected.iter().position(|id| id == &selected).unwrap();
            let play = top_fixture_play(top, &selected).wire().unwrap();
            let basis = room.basis(&play).unwrap();
            let id = controller
                .command(generation, basis.clone(), play.clone())
                .unwrap();
            assert!(room.register(id.clone(), basis, play));
            for (peer, room) in [(&mut owner, &mut owner_room), (&mut controller, &mut room)] {
                replacement(peer, room, &id, &selected).await;
                let state = room.confirmed().unwrap();
                assert_eq!(state.current().unwrap().id, selected);
                assert_eq!(
                    state
                        .queue
                        .iter()
                        .map(|r| r.id.as_str())
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(state.cursor.key, state.queue[offset].key);
                assert_eq!(state.collection_first, 0);
            }
        }

        // In the private profile, download the real fixture recordings, then gate all HTTP.
        for row in page.rows.iter().filter(|row| row.playable) {
            crate::saved::save(&access, row).await.unwrap();
        }
        access.session.set_offline(true);
        let offline = Access {
            offline: true,
            ..access
        };
        let records = crate::saved::inventory(&offline).await.unwrap();
        let mut page = page;
        for row in &mut page.rows {
            row.local_recording = records.get(&row.id).map(|record| record.recording);
            row.playable = row.local_recording.is_some();
        }
        let Command::PlaySaved {
            queue: local,
            index,
            ..
        } = crate::saved::play(
            &offline,
            &Route::History,
            &page,
            Some(selected_index),
            false,
        )
        .await
        .unwrap()
        else {
            panic!("expected local Play")
        };
        let mut local_queue = LocalQueue::default();
        assert_eq!(
            local_queue.replace(local, index, false),
            crate::player::Change::Start
        );
        assert_eq!(
            local_queue
                .entries
                .iter()
                .map(|r| r.track.id.as_str())
                .collect::<Vec<_>>(),
            queue
        );
        assert_eq!(local_queue.position, Some(selected_position));
        assert_eq!(local_queue.current().unwrap().track.id, selected);
        crate::saved::remove(&offline, &page.rows[selected_index])
            .await
            .unwrap();
        assert!(
            crate::saved::play(
                &offline,
                &Route::History,
                &page,
                Some(selected_index),
                false
            )
            .await
            .is_err()
        );
    }
}
