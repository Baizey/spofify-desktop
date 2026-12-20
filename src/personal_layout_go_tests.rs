//! Opt in with scripts/acceptance/playlist_parity.py --playlist-mix-revision <Go SHA>.
use super::*;
use crate::{
    personal::{LayoutRow, PlaylistLayout},
    personal_bridge::BrowseView,
};

fn view(hub: &PersonalHub) -> BrowseView {
    hub.access().browse_view(1, &Route::Playlists, None)
}

async fn apply_next(peer: &mut Socket, generation: u64, hub: &PersonalHub) -> BrowseView {
    let (observed, stamp, update) = personal_event(peer).await;
    assert_eq!(
        observed, generation,
        "personal edit disconnected the socket"
    );
    assert_eq!(
        hub.receive_stamped(1, generation, update, stamp).unwrap(),
        None
    );
    peer.mark_personal_applied(stamp.unwrap());
    view(hub)
}

// The native socket reports synthetic output against Go's resolved queue row.
// This is an ownership/observation test, not a decoder or audio-device test.
async fn report_play(
    peer: &mut Socket,
    generation: u64,
    basis: &mut socket::CommandBasis,
    kind: socket::ContextKind,
    id: &str,
) {
    let action = socket::Action::Play {
        selection: socket::Selection::Collection {
            context: socket::Context {
                kind,
                id: id.into(),
                name: String::new(),
            },
        },
        shuffle: None,
        seed: None,
    };
    let issued = peer.command(generation, basis.clone(), action).unwrap();
    loop {
        match event(peer).await.kind {
            EventKind::State(state) if state.delta.cursor.is_some() => {
                let cursor = state.delta.cursor.unwrap();
                basis.generation = state.generation;
                basis.revision = state.revision;
                basis.occurrence = cursor.occurrence;
                basis.key = Some(cursor.key);
                peer.report(
                    generation,
                    socket::Report {
                        generation: state.generation,
                        revision: state.revision,
                        observation: socket::Observation {
                            key: cursor.key,
                            occurrence: basis.occurrence.clone(),
                            position_ms: 0,
                            sampled_at_ms: socket::unix_time_ms(),
                            status: socket::ObservationStatus::Playing,
                        },
                        advance: None,
                        settlements: Vec::new(),
                        clock_offset_ms: None,
                    },
                )
                .unwrap();
                return;
            }
            EventKind::Personal(_) => panic!("recency changed before any output"),
            EventKind::Result(result)
                if result.id == issued
                    && matches!(
                        result.status,
                        socket::ResultStatus::Stale
                            | socket::ResultStatus::Failed
                            | socket::ResultStatus::Unavailable
                    ) =>
            {
                panic!("Go rejected playlist Play: {:?}", result.status);
            }
            _ => (),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires scripts/acceptance/playlist_parity.py --playlist-mix-revision and Go --parity"]
async fn real_go_playlist_mix() {
    let ready = parity_fixture();
    let hub = PersonalHub::default();
    let access = login(&ready.origin, &ready.account, &hub).await;
    let epoch = Arc::new(access.epoch.into());
    hub.bind_cache(Some(&access), &epoch);
    let (mut owner, generation, opening) = connect(&access, &hub).await;
    let other = PersonalHub::default();
    let (mut peer, second, _) = connect_device(&access, &other, "desktop-layout-peer", false).await;
    let manual = &ready.parity.complete_playlist_id;
    let derived = &ready
        .targets
        .iter()
        .find(|t| t.playlist_kind.as_deref() == Some("derived"))
        .unwrap()
        .id;
    let mut layout = PlaylistLayout {
        revision: 0,
        rows: vec![
            LayoutRow {
                key: "f:0123456789abcdef0123456789abcdef".into(),
                depth: 0,
                name: Some("夜 🎧".into()),
            },
            LayoutRow {
                key: format!("p:{derived}"),
                depth: 1,
                name: None,
            },
            LayoutRow {
                key: format!("p:{manual}"),
                depth: 1,
                name: None,
            },
        ],
    };
    let edit = PersonalCommand::SetPlaylistLayout {
        layout: layout.clone(),
    };
    assert_eq!(view(&hub).layout, PlaylistLayout::default());
    assert!(hub.authorizes(1, generation, &edit));
    owner.personal(generation, &edit).unwrap();
    layout.revision = 1;
    assert_eq!(
        apply_next(&mut owner, generation, &hub).await.layout,
        layout
    );

    // The second desktop has not drained the winning change yet. Its independently
    // valid create-only edit must get the current snapshot, not an ACK or a retry.
    let stale = PersonalCommand::SetPlaylistLayout {
        layout: PlaylistLayout::default(),
    };
    assert!(other.authorizes(1, second, &stale));
    peer.personal(second, &stale).unwrap();
    let winning = apply_next(&mut peer, second, &other).await;
    assert_eq!(winning.layout, layout);
    assert_eq!(winning.snapshot_serial, 1);
    let repaired = apply_next(&mut peer, second, &other).await;
    assert_eq!(repaired.layout, layout);
    assert_eq!(repaired.snapshot_serial, 2);
    assert!(!other.authorizes(1, second, &stale));

    let mut basis = socket::CommandBasis {
        session_id: opening.session_id,
        generation: opening.owner.generation,
        revision: opening.revision,
        occurrence: opening.player.cursor.occurrence,
        key: None,
        successor_key: None,
    };
    for (kind, id) in [
        (socket::ContextKind::Playlist, manual),
        (socket::ContextKind::Derived, derived),
    ] {
        report_play(&mut owner, generation, &mut basis, kind, id).await;
        let local = apply_next(&mut owner, generation, &hub).await;
        let remote = apply_next(&mut peer, second, &other).await;
        assert_eq!(local.snapshot_serial, 1);
        assert_eq!(local.layout, layout);
        assert!(local.playlist_played_at[id] > 0);
        assert_eq!(local.playlist_played_at, remote.playlist_played_at);
    }
    let played = view(&hub).playlist_played_at;
    assert_eq!(played.len(), 2);
    hub.flush_cache().await;
    hub.disconnect(1, generation);
    drop(owner);
    drop(peer);
    access.session.set_offline(true);
    let cold = PersonalHub::default();
    let offline = Access {
        offline: true,
        personal: cold.access(),
        ..access.clone()
    };
    cold.bind_cache(Some(&offline), &epoch);
    let cached = view(&cold);
    assert_eq!(cached.snapshot_serial, 0);
    assert_eq!(cached.layout, layout);
    assert_eq!(cached.playlist_played_at, played);
    assert!(
        cached
            .page
            .unwrap()
            .rows
            .iter()
            .any(|row| row.id == *manual)
    );
    assert!(!cold.authorizes(
        1,
        generation,
        &PersonalCommand::SetPlaylistLayout {
            layout: layout.clone()
        }
    ));
    access.session.set_offline(false);
    let (mut owner, generation, _) = connect(&access, &cold).await;
    assert_eq!(view(&cold).layout, layout);
    assert_eq!(view(&cold).playlist_played_at, played);
    owner
        .personal(
            generation,
            &PersonalCommand::DeletePlaylist {
                playlist_id: manual.clone(),
            },
        )
        .unwrap();
    let deleted = apply_next(&mut owner, generation, &cold).await;
    layout.revision += 1;
    layout.rows.pop();
    assert_eq!(deleted.layout, layout);
    assert_eq!(deleted.playlist_played_at.len(), 1);
    assert_eq!(deleted.playlist_played_at[derived], played[derived]);
    owner
        .personal(generation, &PersonalCommand::ClearHistory)
        .unwrap();
    let cleared = apply_next(&mut owner, generation, &cold).await;
    assert_eq!(cleared.layout, layout);
    assert!(cleared.playlist_played_at.is_empty());
    cold.flush_cache().await;
}
