//! Opt-in acceptance with the Go offline fixture's real HTTP/account router.
use std::{collections::HashSet, sync::Arc, time::Duration};

use serde::Deserialize;
use serde_json::Value;
use tokio::{sync::watch, time::timeout};

use crate::{
    api::{Api, Origin},
    collections,
    desk::{Access, playback_fixture::DeskHarness},
    engine::Command,
    pages::{self, Route},
    personal::{Part, PersonalCommand, PersonalUpdate},
    personal_bridge::PersonalHub,
    player, playlist_browser,
    playlist_pin_store::{Record, Store, Target},
    playlist_pins::{self, Phase},
    saved,
    socket::{self, EventKind, Socket},
};

#[path = "personal_layout_go_tests.rs"]
mod playlist_mix;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    username: String,
    password: String,
    user_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ready {
    origin: String,
    #[serde(flatten)]
    account: Account,
    other_account: Account,
    other_playlist_id: String,
    targets: Vec<SeedTarget>,
    track_ids: Vec<String>,
    duplicate_track_id: String,
    metadata_only_track_id: String,
    missing_file_track_id: String,
    media: SeedMedia,
    parity: Parity,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OfflineContentReady {
    origin: String,
    #[serde(flatten)]
    account: Account,
    other_account: Account,
    state_root: std::path::PathBuf,
    offline_track_content: FixtureContent,
    parity: Parity,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FixtureContent {
    track_id: String,
    plain_track_id: String,
    audio_path: std::path::PathBuf,
    replacement_path: std::path::PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeedTarget {
    id: String,
    playlist_kind: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeedMedia {
    track_id: String,
    media_version: String,
    content_type: String,
    byte_length: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Parity {
    complete_playlist_id: String,
    complete_track_ids: Vec<String>,
    display_only_track_id: String,
    display_only_artist_name: String,
}

async fn login(origin: &str, account: &Account, hub: &PersonalHub) -> Access {
    let api = Arc::new(Api::new(Origin::parse(origin).unwrap()).unwrap());
    let session = api
        .login(&account.username, &account.password)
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

async fn event(peer: &mut Socket) -> socket::Event {
    loop {
        let event = timeout(Duration::from_secs(8), peer.events.recv())
            .await
            .expect("Go account socket event timed out")
            .expect("Go account socket closed");
        if let EventKind::ClaimRequested(reply) = event.kind {
            reply
                .send(socket::Claim::default())
                .expect("claim receiver");
        } else {
            return event;
        }
    }
}

async fn personal_event(peer: &mut Socket) -> (socket::Generation, Option<u64>, PersonalUpdate) {
    loop {
        let event = event(peer).await;
        if let EventKind::Personal(update) = event.kind {
            return (
                event.generation,
                event.personal_stamp,
                serde_json::from_value(update).unwrap(),
            );
        }
    }
}

async fn connect(
    access: &Access,
    hub: &PersonalHub,
) -> (Socket, socket::Generation, socket::Snapshot) {
    connect_device(access, hub, "desktop-parity-synthetic", true).await
}

async fn connect_device(
    access: &Access,
    hub: &PersonalHub,
    device_id: &str,
    can_play: bool,
) -> (Socket, socket::Generation, socket::Snapshot) {
    let mut peer = socket::spawn(
        access.api.clone(),
        access.session.clone(),
        socket::DeviceIdentity {
            device_id: device_id.into(),
            name: "Desktop parity".into(),
            can_play,
        },
    )
    .expect("spawn production account socket");
    let event = event(&mut peer).await;
    let EventKind::Snapshot(snapshot) = event.kind else {
        panic!("expected opening playback snapshot")
    };
    let generation = event.generation;
    hub.begin(access.epoch, generation);
    let (observed, stamp, update) = personal_event(&mut peer).await;
    assert_eq!(observed, generation);
    assert!(matches!(update, PersonalUpdate::Snapshot(_)));
    hub.receive_stamped(access.epoch, generation, update, stamp)
        .unwrap();
    peer.mark_personal_applied(stamp.unwrap());
    (peer, generation, snapshot)
}

async fn playlist_part(peer: &mut Socket, generation: socket::Generation, id: &str) -> Part {
    peer.personal(
        generation,
        &PersonalCommand::SyncPlaylist {
            playlist_id: id.into(),
            known: None,
            offset: 0,
            local_request: Arc::new(()),
        },
    )
    .unwrap();
    loop {
        let (_, _, update) = personal_event(peer).await;
        if let PersonalUpdate::Part(part) = update {
            assert_eq!(part.summary.id, id);
            assert_eq!(part.offset, 0);
            assert!(!part.more);
            return part;
        }
    }
}

async fn manifest_status(access: &Access, id: &str) -> u16 {
    access
        .api
        .offline_collection_manifest(&access.session, "playlists", id, None)
        .await
        .unwrap_err()
        .status
}

async fn manifest_page(access: &Access, id: &str, cursor: Option<&str>) -> Value {
    let body = access
        .api
        .offline_collection_manifest(&access.session, "playlists", id, cursor)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn record(access: &Access, key: &str) -> Record {
    Store::open_default(access)
        .unwrap()
        .get(access, key)
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires scripts/acceptance/offline_track_content.py and the real Go fixture"]
async fn real_go_offline_track_content() {
    use crate::{media::LyricsState, offline::OfflineStore};
    use rodio::Source;

    let fixture: OfflineContentReady =
        serde_json::from_str(&std::env::var("SPOFIFY_TRACK_CONTENT_FIXTURE").unwrap()).unwrap();
    assert!(
        fixture
            .origin
            .strip_prefix("http://127.0.0.1:")
            .and_then(|port| port.parse::<u16>().ok())
            .is_some_and(|port| port > 0)
    );
    let private = std::env::current_dir().unwrap();
    assert_eq!(
        std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()),
        private.join("data")
    );
    assert_eq!(fixture.state_root, private.join("fixture/offline-fixture"));
    let hub = PersonalHub::default();
    let access = login(&fixture.origin, &fixture.account, &hub).await;
    let other = login(
        &fixture.origin,
        &fixture.other_account,
        &PersonalHub::default(),
    )
    .await;
    let epoch = Arc::new(access.epoch.into());
    hub.bind_cache(Some(&access), &epoch);
    let content = &fixture.offline_track_content;
    let pid = &fixture.parity.complete_playlist_id;
    let descriptor = async |track: &str| {
        let bundle = access
            .api
            .offline_bundle(&access.session, track)
            .await
            .unwrap()
            .expect("Go bundle");
        serde_json::from_slice::<Value>(&bundle).unwrap()
    };
    for (id, state) in [
        (&content.track_id, "timed"),
        (&content.plain_track_id, "plain"),
    ] {
        let bundle = descriptor(id).await;
        let media = access
            .api
            .offline_manifest(&access.session, id)
            .await
            .unwrap();
        assert_eq!(
            bundle["media"],
            serde_json::from_slice::<Value>(&media).unwrap()
        );
        let lyrics = crate::media::lyrics(&access.api, &access.session, id)
            .await
            .expect("Go lyrics GET");
        let bundled = &bundle["content"]["lyrics"];
        assert_eq!(bundled["state"], state);
        assert_eq!(bundled["offlineTransferAllowed"], true);
        assert_eq!(bundled["state"], serde_json::json!(lyrics.state));
        assert_eq!(bundled["plainText"].as_str(), lyrics.plain_text.as_deref());
        assert_eq!(bundled["lines"], serde_json::json!(lyrics.lines));
        let waveform = &bundle["content"]["waveform"];
        assert_eq!(waveform["algorithmVersion"], "energy-u8-v1");
        assert!(waveform["integratedLoudnessLufs"].is_number());
        assert!(bundle["content"]["artwork"]["base64"].is_string());
    }

    let (mut peer, generation, _) = connect(&access, &hub).await;
    let part = playlist_part(&mut peer, generation, pid).await;
    let target = Target {
        id: pid.clone(),
        title: part.summary.name,
        kind: collections::Kind::Manual,
    };
    let (_access_out, access_in) = watch::channel(Some(access.clone()));
    let (controller, mut view) = playlist_pins::start(access_in, epoch);
    controller.set(&access, target.clone(), true).await.unwrap();
    let key = collections::playlist_key(&access, pid).unwrap();
    timeout(
        Duration::from_secs(15),
        view.wait_for(|v| v.records.get(&key).is_some_and(|s| s.phase == Phase::Saved)),
    )
    .await
    .expect("pin timed out")
    .unwrap();
    let route = Route::SavedCollection(key.clone());
    let page = playlist_browser::detail(&access, &key).await.unwrap();
    assert_eq!(page.rows.len(), 3); // two occurrences of the same download
    saved::save(&access, &page.rows[0]).await.unwrap(); // shares that audio publication
    drop(page);

    access.session.set_offline(true);
    other.session.set_offline(true);
    let offline = Access {
        offline: true,
        ..access.clone()
    };
    let cold_page = playlist_browser::detail(&offline, &key).await.unwrap();
    let Command::PlaySaved { input, .. } =
        saved::play(&offline, &route, &cold_page, Some(1), false)
            .await
            .unwrap()
    else {
        panic!("expected offline playback")
    };
    let old_duration = rodio::Decoder::builder()
        .with_data(input.source.reader())
        .with_byte_len(input.source.len())
        .build()
        .unwrap()
        .total_duration()
        .unwrap();
    let saved_content = input.source.saved_content().unwrap();
    let timed = saved_content.read(&offline.api, &offline.session);
    assert_eq!(timed.lyrics.unwrap().state, LyricsState::Timed);
    assert!(timed.artwork.is_some() && timed.waveform.unwrap().integrated_loudness_lufs.is_some());
    assert!(
        saved_content
            .read(&other.api, &other.session)
            .lyrics
            .is_none()
    );
    assert!(saved::page(&other).await.unwrap().rows.is_empty());
    let Command::PlaySaved { input: plain, .. } =
        saved::play(&offline, &route, &cold_page, Some(2), false)
            .await
            .unwrap()
    else {
        panic!("expected offline playback")
    };
    assert_eq!(
        plain
            .source
            .saved_content()
            .unwrap()
            .read(&offline.api, &offline.session)
            .lyrics
            .unwrap()
            .state,
        LyricsState::Plain
    );
    let old_recording = input.recording;

    for path in [&content.audio_path, &content.replacement_path] {
        assert!(
            path.canonicalize()
                .unwrap()
                .starts_with(&fixture.state_root)
        );
    }
    std::fs::rename(&content.replacement_path, &content.audio_path).unwrap();
    // Serve the original verified content until the user actually replaces it.
    assert!(
        saved_content
            .read(&offline.api, &offline.session)
            .waveform
            .is_some()
    );
    saved::remove(&offline, &cold_page.rows[0]).await.unwrap();
    assert!(
        saved_content
            .read(&offline.api, &offline.session)
            .artwork
            .is_none()
    );

    access.session.set_offline(false);
    let replacement_lyrics = crate::media::lyrics(&access.api, &access.session, &content.track_id)
        .await
        .expect("Go lyrics GET for the replacement recording");
    assert_eq!(replacement_lyrics.state, LyricsState::NotFound);
    saved::save(&access, &cold_page.rows[0]).await.unwrap();
    let store = OfflineStore::open_default().unwrap();
    assert_eq!(store.list(&access.api, &access.session).unwrap().len(), 2);
    let new = store
        .read(&access.api, &access.session, &content.track_id)
        .unwrap();
    assert_ne!(new.recording, old_recording);
    assert_eq!(
        rodio::Decoder::builder()
            .with_data(new.source.reader())
            .with_byte_len(new.source.len())
            .build()
            .unwrap()
            .total_duration(),
        Some(old_duration)
    );
    let replacement = new
        .source
        .saved_content()
        .unwrap()
        .read(&access.api, &access.session);
    assert!(
        replacement.waveform.is_none()
            && replacement.lyrics.is_none()
            && replacement.artwork.is_none()
    );
    assert!(
        saved::play(&access, &route, &cold_page, Some(0), false)
            .await
            .is_err(),
        "old same-track selection played the new recording"
    );
    controller.set(&access, target, false).await.unwrap();
    assert_eq!(
        store.list(&access.api, &access.session).unwrap().len(),
        2,
        "unpin removed independently retained downloads"
    );
    saved::remove(&access, &cold_page.rows[2]).await.unwrap();
    assert_eq!(store.list(&access.api, &access.session).unwrap().len(), 1);
}

fn parity_fixture() -> Ready {
    let ready: Ready =
        serde_json::from_str(&std::env::var("SPOFIFY_PLAYLIST_PARITY_FIXTURE").unwrap()).unwrap();
    assert!(
        ready
            .origin
            .strip_prefix("http://127.0.0.1:")
            .and_then(|p| p.parse::<u16>().ok())
            .is_some_and(|p| p != 0)
    );
    let private = std::env::current_dir().unwrap();
    assert_eq!(
        std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()),
        private.join("data")
    );
    ready
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires scripts/acceptance/playlist_parity.py and a real Go --parity fixture"]
async fn real_go_playlist_parity() {
    let ready = parity_fixture();
    let hub = PersonalHub::default();
    let access = login(&ready.origin, &ready.account, &hub).await;
    let epoch = Arc::new(access.epoch.into());
    hub.bind_cache(Some(&access), &epoch);
    let other = login(&ready.origin, &ready.other_account, &PersonalHub::default()).await;
    let pid = &ready.parity.complete_playlist_id;
    let ids = &ready.parity.complete_track_ids;
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], ids[1]);
    assert_eq!(ids[2], ready.parity.display_only_track_id);
    assert_ne!(ids[0], ids[2]);
    let first = manifest_page(&access, pid, None).await;
    let artists = first["items"][2]["track"]["artists"].as_array().unwrap();
    assert!(
        artists
            .iter()
            .any(|a| a["id"] == "" && a["name"] == ready.parity.display_only_artist_name)
    );

    assert_eq!(
        manifest_status(&access, &ready.other_playlist_id).await,
        404
    );
    assert_eq!(manifest_status(&other, pid).await, 404);
    let mut expected = vec![ready.duplicate_track_id.clone(); 2];
    expected.extend(
        ready
            .track_ids
            .iter()
            .filter(|id| **id != ready.metadata_only_track_id)
            .cloned(),
    );
    let mut old_cursor = None;
    for seed in ready.targets.iter().filter(|t| t.playlist_kind.is_some()) {
        let (mut cursor, mut fence) = (None, None);
        let (mut track_ids, mut occurrences) = (Vec::new(), HashSet::new());
        loop {
            let page = manifest_page(&access, &seed.id, cursor.as_deref()).await;
            assert_eq!(page["total"], expected.len());
            assert_eq!(page["recordedAudioTotal"], expected.len());
            assert_eq!(
                page["fence"],
                *fence.get_or_insert_with(|| page["fence"].clone())
            );
            for row in page["items"].as_array().unwrap() {
                assert_eq!(row["position"], track_ids.len());
                assert!(occurrences.insert(row["occurrenceId"].as_str().unwrap().to_owned()));
                track_ids.push(row["track"]["id"].as_str().unwrap().to_owned());
            }
            cursor = page["nextCursor"].as_str().map(str::to_owned);
            if track_ids.len() == 20 && seed.playlist_kind.as_deref() == Some("manual") {
                old_cursor = Some((seed.id.clone(), cursor.clone().unwrap()));
            }
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(track_ids, expected);
        assert!(track_ids.contains(&ready.missing_file_track_id));
    }
    let missing = access
        .api
        .offline_manifest(&access.session, &ready.missing_file_track_id)
        .await
        .unwrap_err();
    assert_eq!(missing.status, 404);
    let media = &ready.media;
    let descriptor = access
        .api
        .offline_manifest(&access.session, &media.track_id)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&descriptor).unwrap()["mediaVersion"],
        media.media_version
    );
    let stale_version = format!("sha256:{}", "0".repeat(64));
    let err = access
        .api
        .offline_audio(
            &access.session,
            &media.track_id,
            &stale_version,
            &media.content_type,
            media.byte_length,
        )
        .await
        .err()
        .expect("Go accepted stale version");
    assert_eq!(err.status, 409);

    let (mut peer, generation, _) = connect(&access, &hub).await;
    let part = playlist_part(&mut peer, generation, pid).await;
    let online = pages::personal_playlist(&part.summary, part.definition.as_ref(), &part.rows);
    assert!(online.rows[2].music.credits.iter().any(|credit| {
        credit.name == ready.parity.display_only_artist_name && credit.target.is_none()
    }));
    let second_entry = part.rows[1].id.clone();
    assert_ne!(second_entry, part.rows[0].id);
    assert_eq!(
        &online
            .rows
            .iter()
            .map(|row| row.id.clone())
            .collect::<Vec<_>>(),
        ids
    );
    let (access_out, access_in) = watch::channel(Some(access.clone()));
    let (controller, mut view) = playlist_pins::start(access_in, epoch.clone());
    let key = collections::playlist_key(&access, pid).unwrap();
    controller
        .set(
            &access,
            Target {
                id: pid.clone(),
                title: online.title,
                kind: collections::Kind::Manual,
            },
            true,
        )
        .await
        .unwrap();
    timeout(
        Duration::from_secs(15),
        view.wait_for(|v| {
            v.records
                .get(&key)
                .is_some_and(|status| status.phase == Phase::Saved)
        }),
    )
    .await
    .expect("initial pin timed out")
    .unwrap();
    let original = record(&access, &key);
    let committed = original.committed.as_ref().unwrap();
    assert_eq!(&committed.tracks, ids);
    let source = committed.provenance.as_ref().unwrap();
    assert_eq!(source.revision, part.summary.revision);
    assert_eq!(source.occurrence_ids[1], second_entry);

    let (mut peer, generation) = Box::pin(async {
        // Losing the local file doesn't remove either live occurrence.
        let store = crate::offline::OfflineStore::open_default().unwrap();
        assert!(store.remove(&access.api, &access.session, &ids[0]).unwrap());
        let saved_detail = playlist_browser::detail(&access, &key).await.unwrap();
        assert_eq!(saved_detail.rows.len(), 1);
        assert_eq!(saved_detail.rows[0].id, ids[2]);
        let mut desk = DeskHarness::on_downloads(access.clone(), controller.clone()).await;
        desk.open(&key).await;
        assert_eq!(desk.route(), &Route::Playlist(pid.clone()));
        assert!(matches!(desk.command(), Some(Command::Personal { .. })));
        desk.check_pin_back_restore(Some(&online.rows[1])).await;
        desk.back().await;
        assert_eq!(desk.route(), &Route::Offline);
        desk.cache_saved_detail(Route::SavedCollection(key.clone()), saved_detail);
        desk.open(&key).await;
        assert_eq!(desk.route(), &Route::Playlist(pid.clone()));
        desk.check_pin_back_restore(None).await;
        while desk.command().is_some() {}

        // Keep the same destination through Work offline and reconnect. With A
        // missing, neither occurrence is locally admissible; B still plays.
        access.session.set_offline(true);
        let work_offline = Access {
            offline: true,
            ..access.clone()
        };
        hub.disconnect(access.epoch, generation);
        drop(peer);
        hub.bind_cache(Some(&work_offline), &epoch);
        desk.change_access(work_offline).await;
        assert_eq!(desk.route(), &Route::SavedCollection(key.clone()));
        assert_eq!(desk.page().rows.len(), 1);
        assert_eq!(desk.page().rows[0].position, Some(2));
        desk.act("play", Some(1)).await;
        assert!(desk.command().is_none());
        desk.act("play", Some(0)).await;
        assert!(matches!(desk.command(), Some(Command::Scoped(_, command))
        if matches!(*command, Command::PlaySaved { ref queue, ref input, .. }
            if queue.len() == 1 && input.item.id == ids[2])));

        access.session.set_offline(false);
        hub.bind_cache(Some(&access), &epoch);
        let (mut peer, generation, snapshot) = connect(&access, &hub).await;
        desk.change_access(access.clone()).await;
        assert_eq!(desk.route(), &Route::Playlist(pid.clone()));
        let Some(Command::Personal {
            epoch: requested,
            generation: wanted_generation,
            command,
        }) = desk.command()
        else {
            panic!("Desktop did not request the canonical playlist")
        };
        assert_eq!((requested, wanted_generation), (access.epoch, generation));
        peer.personal_playlist_sync(
            requested,
            wanted_generation,
            &command,
            access.personal.clone(),
            epoch.clone(),
        )
        .unwrap();
        let (observed, stamp, update) = personal_event(&mut peer).await;
        assert_eq!(observed, generation);
        assert!(matches!(&update, PersonalUpdate::Part(part) if part.summary.id == *pid));
        hub.receive_stamped(access.epoch, generation, update, stamp)
            .unwrap();
        peer.mark_personal_applied(stamp.unwrap());
        desk.personal_changed();
        assert_eq!(
            &desk
                .page()
                .rows
                .iter()
                .map(|r| r.id.clone())
                .collect::<Vec<_>>(),
            ids
        );

        for (op, index) in [("play", None), ("queue", None), ("queue", Some(1))] {
            desk.act(op, index).await;
            let Some(Command::Scoped(_, command)) = desk.command() else {
                panic!("missing {op}")
            };
            let selection = index
                .map_or_else(
                    || desk.page().playback.clone(),
                    |i| desk.page().rows[i].playback.clone(),
                )
                .unwrap()
                .into();
            let expected = if op == "play" {
                player::Action::Play {
                    selection,
                    shuffle: false,
                }
            } else {
                player::Action::Enqueue { selection }
            };
            let actual = match *command {
                Command::PlaylistPlay { action, .. } if op == "play" => action,
                Command::Playback(action) if op == "queue" => action,
                _ => panic!("expected online {op}"),
            };
            assert_eq!(
                serde_json::to_value(actual.wire().unwrap()).unwrap(),
                serde_json::to_value(expected.wire().unwrap()).unwrap(),
            );
        }
        desk.act("play", Some(1)).await;
        let Some(Command::Scoped(_, command)) = desk.command() else {
            panic!("missing occurrence Play")
        };
        let Command::Playback(action) = *command else {
            panic!("expected online playback")
        };
        peer.command(
            generation,
            socket::CommandBasis {
                session_id: snapshot.session_id,
                generation: snapshot.owner.generation,
                revision: snapshot.revision,
                occurrence: snapshot.player.cursor.occurrence,
                key: (snapshot.player.cursor.key != 0).then_some(snapshot.player.cursor.key),
                successor_key: None,
            },
            action.wire().unwrap(),
        )
        .unwrap();
        loop {
            match event(&mut peer).await.kind {
                EventKind::State(state)
                    if state.delta.queue.is_some() && state.delta.cursor.is_some() =>
                {
                    let selected = state.delta.cursor.unwrap().key;
                    let edit = state.delta.queue.unwrap();
                    let rows = &edit.rows;
                    assert!(rows.iter().map(|r| &r.id).eq(ids));
                    assert!(
                        rows.iter()
                            .map(|r| r.entry_id.as_ref())
                            .eq(part.rows.iter().map(|r| Some(&r.id)))
                    );
                    assert_eq!(edit.collection_first, rows[0].key);
                    assert_eq!(selected, rows[1].key);
                    break;
                }
                EventKind::Result(result)
                    if matches!(
                        result.status,
                        socket::ResultStatus::Stale
                            | socket::ResultStatus::Failed
                            | socket::ResultStatus::Unavailable
                    ) =>
                {
                    panic!("Go rejected the second occurrence: {:?}", result.status)
                }
                _ => (),
            }
        }
        crate::offline::online_media(
            &access.api,
            &access.session,
            Arc::new(tokio::sync::Semaphore::new(1)),
            &ids[0],
        )
        .await
        .expect("undownloaded selection should stream");
        saved::save(&access, &desk.page().rows[1]).await.unwrap();
        (peer, generation)
    })
    .await;

    peer.personal(
        generation,
        &PersonalCommand::AddEntry {
            playlist_id: pid.clone(),
            track_id: ready.missing_file_track_id.clone(),
        },
    )
    .unwrap();
    loop {
        let (_, _, update) = personal_event(&mut peer).await;
        if matches!(update, PersonalUpdate::Change(change) if change.entries.as_ref().and_then(|e| e.added.as_ref())
            .is_some_and(|added| added.track.id == ready.missing_file_track_id))
        {
            break;
        }
    }
    let (large, cursor) = old_cursor.unwrap();
    let stale = access
        .api
        .offline_collection_manifest(&access.session, "playlists", &large, Some(&cursor))
        .await
        .expect_err("account mutation did not fence the old continuation");
    assert_eq!(stale.status, 409);
    assert_eq!(manifest_page(&access, pid, None).await["total"], 4);
    hub.disconnect(access.epoch, generation);
    drop(peer);
    let (_peer, _, _) = connect(&access, &hub).await;
    timeout(
        Duration::from_secs(15),
        view.wait_for(|v| {
            v.records
                .get(&key)
                .is_some_and(|status| status.phase == Phase::Retry && status.has_committed)
        }),
    )
    .await
    .expect("missing-file refresh did not fail")
    .unwrap();
    assert_eq!(record(&access, &key).committed, original.committed);

    access.session.set_offline(true);
    let offline = Access {
        offline: true,
        ..access.clone()
    };
    hub.bind_cache(Some(&offline), &epoch);
    access_out.send_replace(Some(offline.clone()));
    assert_eq!(
        access
            .api
            .offline_collection_manifest(&access.session, "playlists", pid, None)
            .await
            .unwrap_err()
            .status,
        0
    );
    let route = Route::SavedCollection(key.clone());
    let page = playlist_browser::detail(&offline, &key).await.unwrap();
    assert!(
        page.rows[2]
            .subtitle
            .contains(&ready.parity.display_only_artist_name)
    );
    assert!(
        page.rows[2]
            .music
            .credits
            .iter()
            .all(|credit| credit.target.is_none())
    );
    let Command::PlaySaved {
        queue,
        index,
        input,
        ..
    } = saved::play(&offline, &route, &page, Some(1), false)
        .await
        .unwrap()
    else {
        panic!("expected locally verified playback admission")
    };
    assert_eq!(index, 1);
    assert_eq!(&queue.iter().map(|t| t.id.clone()).collect::<Vec<_>>(), ids);
    assert_eq!(input.item.id, ids[1]);
    assert_eq!(
        queue[index].source.as_ref().unwrap().entry_id.as_deref(),
        Some(second_entry.as_str())
    );
    let mut local = player::LocalQueue::default();
    assert_eq!(local.replace(queue, index, false), player::Change::Start);
    assert_eq!(local.position, Some(1));
    assert!(local.entries.iter().map(|e| &e.track.id).eq(ids));
    assert!(
        Store::open_default(&other)
            .unwrap()
            .get(&other, &key)
            .unwrap()
            .is_none()
    );
    let foreign_audio = crate::offline::OfflineStore::open_default()
        .unwrap()
        .list(&other.api, &other.session)
        .unwrap();
    assert!(foreign_audio.is_empty());
    // Manual offline prevents the HTTP logout but still revokes local authority.
    assert_eq!(
        access.api.logout(&access.session).await.unwrap_err().status,
        0
    );
    assert!(
        saved::play(&offline, &route, &page, Some(1), false)
            .await
            .is_err()
    );
}
