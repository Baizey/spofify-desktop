use super::*;
use crate::{pages::Route, personal_bridge::PersonalHub};

fn folder(i: usize, depth: usize) -> LayoutRow {
    LayoutRow {
        key: format!("f:{i:032x}"),
        name: Some("夜 🎧".into()),
        depth,
    }
}

fn leaf(id: &str, depth: usize) -> LayoutRow {
    LayoutRow {
        key: format!("p:{id}"),
        depth,
        name: None,
    }
}

fn layout(revision: u64) -> PlaylistLayout {
    PlaylistLayout {
        revision,
        rows: vec![folder(1, 0), leaf("p", 1)],
    }
}

#[test]
fn layout_validates_keys_preorder_scalars_and_independent_limits() {
    let valid = |rows| PlaylistLayout { revision: 0, rows }.valid();
    assert!(valid(vec![
        folder(1, 0),
        folder(2, 1),
        leaf("p", 2),
        leaf("q", 0)
    ]));
    for rows in [
        vec![folder(1, 1)],
        vec![folder(1, 0), leaf("p", 2)],
        vec![leaf("p", 0), folder(1, 1)],
        vec![folder(1, 0), folder(1, 1)],
        vec![leaf("p", 0), leaf("p", 0)],
        vec![leaf("", 0)],
        vec![leaf("p\nq", 0)],
        vec![LayoutRow {
            name: Some("Copied label".into()),
            ..leaf("p", 0)
        }],
        vec![LayoutRow {
            name: None,
            ..folder(1, 0)
        }],
        vec![LayoutRow {
            key: format!("f:{}", "A".repeat(32)),
            ..folder(1, 0)
        }],
        vec![LayoutRow {
            key: "f:abc".into(),
            ..folder(1, 0)
        }],
    ] {
        assert!(!valid(rows));
    }
    let named = |name| {
        valid(vec![LayoutRow {
            name: Some(name),
            ..folder(1, 0)
        }])
    };
    assert!(named("🎧".repeat(60)));
    for name in [
        String::new(),
        " X".into(),
        "X\u{3000}".into(),
        "X\u{0085}Y".into(),
        "🎧".repeat(61),
    ] {
        assert!(!named(name));
    }
    let mut deep: Vec<_> = (0..=32).map(|i| folder(i, i)).collect();
    assert!(valid(deep.clone()));
    deep.push(leaf("p", 33));
    assert!(!valid(deep));
    let folders = (0..100).map(|i| folder(i, 0));
    let leaves = (0..100).map(|i| leaf(&i.to_string(), 0));
    assert!(valid(folders.clone().chain(leaves.clone()).collect()));
    assert!(!valid(folders.chain([folder(100, 0)]).collect()));
    assert!(!valid(leaves.chain([leaf("more", 0)]).collect()));
}

#[tokio::test]
async fn socket_wraps_layout_once_and_bounds_the_compact_utf8_envelope() {
    use crate::{
        api::{Api, Origin},
        socket::{Socket, SocketError},
    };
    let api = Api::new(Origin::parse("http://127.0.0.1:1").unwrap()).unwrap();
    let session = api.test_session();
    let (socket, mut peer) = Socket::test_peer(session.clone(), 5);
    let command = Command::SetPlaylistLayout { layout: layout(0) };
    socket.personal(5, &command).unwrap();
    assert_eq!(
        peer.read().unwrap(),
        json!({"type":"personal","command":{
            "type":"setPlaylistLayout","layout":{"revision":0,"rows":[
                {"key":"f:00000000000000000000000000000001","depth":0,"name":"夜 🎧"},
                {"key":"p:p","depth":1}
            ]}
        }})
    );
    assert!(peer.read().is_none());
    let mut large = PlaylistLayout::default();
    large.rows.extend((0..100).map(|i| LayoutRow {
        name: Some("🎧".repeat(60)),
        ..folder(i, 0)
    }));
    socket
        .personal(
            5,
            &Command::SetPlaylistLayout {
                layout: large.clone(),
            },
        )
        .unwrap();
    assert!(peer.read().is_some()); // escaped UTF-16 surrogate pairs would exceed the budget
    large
        .rows
        .extend((0..100).map(|i| leaf(&format!("{i:0512}"), 0)));
    assert_eq!(
        socket.personal(5, &Command::SetPlaylistLayout { layout: large }),
        Err(SocketError::Invalid)
    );
    session.set_offline(true);
    assert_eq!(socket.personal(5, &command), Err(SocketError::NotConnected));
    assert!(peer.read().is_none());
}

#[test]
fn layout_cas_is_live_scoped_and_never_optimistic_or_replayed() {
    let hub = PersonalHub::default();
    let access = hub.access();
    let view = || access.browse_view(1, &Route::Playlists, None);
    let apply = |value| {
        hub.receive(1, 2, serde_json::from_value(value).unwrap())
            .unwrap()
    };
    let attempt = Command::SetPlaylistLayout { layout: layout(0) };
    hub.begin(1, 2);
    assert!(!hub.authorizes(1, 2, &attempt));
    let mut p = raw_summary("p", 1, 7);
    p["durationMs"] = json!(123000); // aggregate not used by desktop
    p["artworkRevision"] = json!(9);
    let initial = json!({"snapshot":{"playlists":[p],"recent":[]}});
    assert_eq!(apply(initial), None);
    assert!(hub.authorizes(1, 2, &attempt));
    assert!(!hub.authorizes(1, 3, &attempt));
    assert!(!hub.authorizes(2, 2, &attempt));
    let mut foreign = layout(0);
    foreign.rows.push(leaf("foreign", 0));
    assert!(!hub.authorizes(1, 2, &Command::SetPlaylistLayout { layout: foreign }));
    let before = view();
    assert_eq!(before.snapshot_serial, 1);
    assert_eq!(before.layout, PlaylistLayout::default());
    let changed = access.changes();
    assert_eq!(apply(json!({"change":{"layout":layout(1)}})), None);
    assert!(changed.has_changed().unwrap());
    assert!(!hub.authorizes(1, 2, &attempt));
    assert_eq!(view().layout, layout(1));
    assert_eq!(view().snapshot_serial, 1);
    assert_eq!(view().status, before.status);
    let snapshot = json!({"snapshot":{"playlists":[p],"recent":[],"layout":layout(1)}});
    assert_eq!(apply(snapshot.clone()), None); // stale CAS: identical authoritative snapshot
    assert_eq!(view().snapshot_serial, 2);
    assert_eq!(view().layout, layout(1));
    assert_eq!(
        access.browse_view(2, &Route::Playlists, None).layout,
        PlaylistLayout::default()
    );
    let edit = Command::SetPlaylistLayout { layout: layout(1) };
    assert!(hub.authorizes(1, 2, &edit));
    hub.disconnect(1, 2);
    assert!(!hub.authorizes(1, 2, &edit));
    assert_eq!(view().layout, layout(1));
    hub.begin(1, 3);
    assert!(!hub.authorizes(1, 3, &edit));
    assert_eq!(
        hub.receive(1, 3, serde_json::from_value(snapshot).unwrap())
            .unwrap(),
        None
    );
    assert_eq!(view().snapshot_serial, 3);
    assert!(!hub.authorizes(1, 2, &edit));
    let empty = serde_json::from_value(json!({"snapshot":{"playlists":[],"recent":[]}})).unwrap();
    assert_eq!(hub.receive(1, 3, empty).unwrap(), None);
    assert_eq!(view().snapshot_serial, 4);
    assert_eq!(view().layout, PlaylistLayout::default());
    hub.reset(2);
    assert_eq!(view().layout, PlaylistLayout::default());
}

#[test]
fn organization_is_atomic_independent_and_intersects_current_summaries() {
    let mut r = Replica::default();
    let mut p = raw_summary("p", 1, 7);
    p["artworkRevision"] = json!(9);
    let mut with_missing = layout(1);
    with_missing.rows.push(leaf("foreign", 1));
    let initial = json!({"snapshot":{"playlists":[p,raw_summary("q", 0, 3)],"recent":[],
        "layout":with_missing,"playlistPlayedAt":{"p":123,"foreign":456}}});
    send(&mut r, initial);
    assert_eq!(r.snapshot().unwrap().layout, layout(1));
    assert_eq!(
        r.snapshot().unwrap().playlist_played_at,
        HashMap::from([("p".into(), 123)])
    );
    watch(&mut r, "p");
    part(
        &mut r,
        p.clone(),
        "token",
        0,
        vec![raw_entry("a", 0)],
        false,
    );
    let old = r.current_detail("p").unwrap().clone();
    assert_eq!(
        send(
            &mut r,
            json!({"change":{"playlistPlayedAt":{"q":1700000000000u64}}})
        ),
        None
    );
    assert_eq!(r.snapshot().unwrap().layout, layout(1));
    assert_eq!(send(&mut r, json!({"change":{"layout":layout(2)}})), None);
    assert_eq!(
        r.snapshot().unwrap().playlist_played_at,
        HashMap::from([("q".into(), 1700000000000)])
    );
    assert_eq!(r.current_detail("p"), Some(&old));
    assert!(Arc::ptr_eq(&r.current_detail("p").unwrap().rows, &old.rows));
    let before = r.snapshot().unwrap().clone();
    for invalid in [
        layout(1),
        PlaylistLayout {
            revision: 3,
            rows: vec![leaf("p", 1)],
        },
    ] {
        let invalid = json!({"change":{"deleted":"p","layout":invalid,"playlistPlayedAt":{}}});
        assert_eq!(
            r.receive(serde_json::from_value(invalid).unwrap()),
            Err(PersonalError)
        );
        assert_eq!(r.snapshot(), Some(&before));
    }
    for invalid in [
        json!({"playlistPlayedAt":{"p":-1}}),
        json!({"playlistPlayedAt":null}),
        json!({"layout":{"revision":3,"rows":null}}),
    ] {
        assert!(serde_json::from_value::<Update>(json!({"change":invalid})).is_err());
    }
    p["artworkRevision"] = json!(10);
    send(
        &mut r,
        json!({"change":{"playlist":p,"playlistPlayedAt":{}}}),
    );
    assert!(r.snapshot().unwrap().playlist_played_at.is_empty());
    assert_eq!(r.current_detail("p").unwrap().summary.artwork_revision, 10);
    send(&mut r, json!({"change":{"playlistPlayedAt":{"p":123}}}));
    send(&mut r, json!({"change":{"deleted":"p"}}));
    assert_eq!(r.snapshot().unwrap().layout.rows, [folder(1, 0)]);
    assert!(r.snapshot().unwrap().playlist_played_at.is_empty());
}
