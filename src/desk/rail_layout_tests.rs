use super::*;
use tokio::sync::mpsc;

const A: &str = "f:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "f:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn library() -> Library {
    Library::new(
        [
            ("z", "Zulu", 200, false, false),
            ("b", "Bravo", 100, true, true),
            ("a", "Alpha", 100, false, false),
            ("c", "Alpha", 0, true, false),
            ("d", "Delta", 300, false, false),
        ]
        .into_iter()
        .map(|(id, name, played_at, saved, rules)| Item {
            id: id.into(),
            name: name.into(),
            played_at,
            saved,
            rules,
        }),
    )
}

fn row(key: &str, depth: usize) -> Row {
    let name = match key {
        A => Some("Road trips".into()),
        B => Some("Inner".into()),
        _ => None,
    };
    Row {
        key: key.into(),
        depth,
        name,
    }
}

fn online() -> Shared {
    Shared {
        layout: PlaylistLayout {
            revision: 8,
            rows: vec![
                row("p:z", 0),
                row(A, 0),
                row(B, 1),
                row("p:d", 2),
                row("p:b", 2),
            ],
        },
        witness: Some(Witness {
            epoch: 7,
            generation: 17,
            mode: 0,
            interruption: 0,
            refused: 0,
            snapshot: 1,
        }),
    }
}

fn keys(layout: &Layout, shared: &Shared) -> Vec<String> {
    layout
        .visible(shared, &library(), Some("b"))
        .into_iter()
        .map(|r| r.key)
        .collect()
}

fn command(rx: &mut mpsc::Receiver<Command>) -> PlaylistLayout {
    let Ok(Command::Personal {
        epoch: 7,
        generation: 17,
        command: PersonalCommand::SetPlaylistLayout { layout },
    }) = rx.try_recv()
    else {
        panic!("expected one scoped layout replacement");
    };
    assert!(layout.valid());
    layout
}

#[test]
fn offline_sort_filter_and_search_preserve_ancestors_custom_order_and_collapsed_counts() {
    let mut shared = online();
    shared.witness = None;
    shared.layout.rows.push(row("p:unavailable", 1));
    let original = shared.layout.clone();
    let mut layout = Layout::fixture();
    let (tx, mut rx) = mpsc::channel(8);
    let apply = |layout: &mut Layout, op: &str, key: &str, value: &str| {
        layout.edit(
            &shared,
            &library(),
            Edit::parse(op, key.into(), value.into()).unwrap(),
            &tx,
        )
    };
    assert_eq!(keys(&layout, &shared), ["p:z", A, "p:a", "p:c"]);
    let visible = layout.visible(&shared, &library(), Some("b"));
    assert!(visible[1].selected && !visible[1].open);
    assert_eq!(visible[1].count, 2);
    apply(&mut layout, "sort", "", "Recently played").unwrap();
    assert_eq!(keys(&layout, &shared), [A, "p:z", "p:a", "p:c"]);
    for key in [A, B] {
        apply(&mut layout, "toggle", key, "").unwrap();
    }
    assert_eq!(
        keys(&layout, &shared),
        [A, B, "p:d", "p:b", "p:z", "p:a", "p:c"]
    );
    apply(&mut layout, "sort", "", "Name").unwrap();
    assert_eq!(
        keys(&layout, &shared),
        ["p:a", "p:c", A, B, "p:b", "p:d", "p:z"]
    );
    apply(&mut layout, "filter", "Saved", "").unwrap();
    assert_eq!(keys(&layout, &shared), ["p:c", A, B, "p:b"]);
    apply(&mut layout, "filter", "Rules", " bRa ").unwrap();
    assert_eq!(keys(&layout, &shared), [A, B, "p:b"]);
    apply(&mut layout, "filter", "Rules", "Alpha").unwrap();
    assert!(keys(&layout, &shared).is_empty());
    apply(&mut layout, "filter", "", "").unwrap();
    apply(&mut layout, "sort", "", "Custom order").unwrap();
    assert_eq!(
        keys(&layout, &shared),
        ["p:z", A, B, "p:d", "p:b", "p:a", "p:c"]
    );
    assert!(apply(&mut layout, "inside", "p:z", A).is_err());
    assert!(apply(&mut layout, "new-folder", "", "New").is_err());
    assert_eq!(shared.layout, original);
    assert!(rx.try_recv().is_err());
}

#[test]
fn direct_moves_require_unfiltered_custom_and_confirmed_ack_before_undo() {
    let mut shared = online();
    let before = shared.layout.clone();
    let mut layout = Layout::fixture();
    let (tx, mut rx) = mpsc::channel(8);
    let change = |layout: &mut Layout, shared: &Shared, op: &str, key: &str, target: &str| {
        layout.edit(
            shared,
            &library(),
            Edit::parse(op, key.into(), target.into()).unwrap(),
            &tx,
        )
    };
    change(&mut layout, &shared, "sort", "", "Name").unwrap();
    assert!(change(&mut layout, &shared, "before", "p:a", A).is_err());
    change(&mut layout, &shared, "sort", "", "Custom order").unwrap();
    change(&mut layout, &shared, "filter", "Saved", "").unwrap();
    assert!(change(&mut layout, &shared, "before", "p:a", A).is_err());
    change(&mut layout, &shared, "filter", "", "").unwrap();
    assert!(change(&mut layout, &shared, "inside", A, B).is_err());
    assert!(change(&mut layout, &shared, "after", A, "p:d").is_err());
    change(&mut layout, &shared, "before", "p:z", A).unwrap(); // same gap
    assert!(rx.try_recv().is_err());
    change(&mut layout, &shared, "after", A, "p:a").unwrap();
    let mut sent = command(&mut rx);
    assert_eq!(sent.revision, 8);
    assert_eq!(
        sent.rows,
        [
            row("p:z", 0),
            row("p:a", 0),
            row(A, 0),
            row(B, 1),
            row("p:d", 2),
            row("p:b", 2),
            row("p:c", 0)
        ]
    );
    assert!(!layout.editable(&shared));
    assert_eq!(keys(&layout, &shared), ["p:z", A, "p:a", "p:c"]);
    assert!(change(&mut layout, &shared, "after", A, "p:c").is_err());
    sent.revision += 1;
    shared.layout = sent;
    layout.refresh(&shared, &library(), &tx).unwrap();
    assert!(layout.can_undo(&shared));
    change(&mut layout, &shared, "toggle", A, "").unwrap();
    change(&mut layout, &shared, "undo-layout", "", "").unwrap();
    let undo = command(&mut rx);
    assert_eq!(undo.revision, 9);
    assert_eq!(undo.rows, before.rows); // restore the partial preorder, not its sorted projection
    assert!(layout.store.prefs.open.contains(A));
    assert!(rx.try_recv().is_err());
}

#[test]
fn local_migration_requires_durable_retirement_and_one_current_uninitialized_snapshot() {
    let mut shared = online();
    let legacy = vec![row(A, 0), row("p:b", 1), row("p:removed", 1)];
    let prefs = preferences::Preferences {
        legacy: legacy.clone(),
        ..Default::default()
    };
    let (tx, mut rx) = mpsc::channel(8);
    let mut layout = Layout::fixture();
    layout.store = Store::fixture(prefs.clone());
    layout.refresh(&shared, &library(), &tx).unwrap(); // already initialized elsewhere
    assert!(layout.import.is_none());
    assert!(layout.store.prefs.legacy.is_empty());
    layout.store = Store::fixture(prefs.clone());
    let witness = shared.witness.take();
    shared.layout = PlaylistLayout::default();
    layout.refresh(&shared, &library(), &tx).unwrap();
    assert_eq!(layout.store.prefs.legacy, legacy);
    shared.witness = witness;
    layout.refresh(&shared, &library(), &tx).unwrap();
    assert!(layout.store.prefs.attempted && !layout.editable(&shared));
    assert!(rx.try_recv().is_err());
    layout.store = Store::fixture(layout.store.prefs.clone()); // marker fsynced
    layout.refresh(&shared, &library(), &tx).unwrap();
    let sent = command(&mut rx);
    assert_eq!(sent.revision, 0);
    assert_eq!(sent.rows, [row(A, 0), row("p:b", 1)]);
    shared.witness.as_mut().unwrap().snapshot += 1; // current snapshot, not an ACK
    assert_eq!(layout.refresh(&shared, &library(), &tx), Err(UNCONFIRMED));
    let mut restarted = Layout::fixture();
    restarted.store = Store::fixture(layout.store.prefs.clone());
    restarted.refresh(&shared, &library(), &tx).unwrap();
    // A reconnect in the middle of marking the migration cannot borrow the
    // original transport's authority either.
    let mut raced = Layout::fixture();
    raced.store = Store::fixture(prefs);
    raced.refresh(&shared, &library(), &tx).unwrap();
    shared.witness.as_mut().unwrap().generation += 1;
    raced.store = Store::fixture(raced.store.prefs.clone());
    raced.refresh(&shared, &library(), &tx).unwrap();
    assert!(rx.try_recv().is_err());
}

#[test]
fn dissolve_promotes_children_and_remote_conflicts_never_replay() {
    let mut shared = online();
    let mut layout = Layout::fixture();
    let (tx, mut rx) = mpsc::channel(8);
    layout
        .edit(&shared, &library(), Edit::Dissolve(A.into()), &tx)
        .unwrap();
    assert_eq!(
        command(&mut rx).rows,
        [row("p:z", 0), row(B, 0), row("p:d", 1), row("p:b", 1)]
    );
    shared.layout.revision += 1;
    shared.layout.rows[1].name = Some("Other device".into());
    assert_eq!(layout.refresh(&shared, &library(), &tx), Err(CONFLICT));
    assert!(!layout.can_undo(&shared));
    assert_eq!(
        layout.visible(&shared, &library(), None)[1].name,
        "Other device"
    );
    shared.witness = None;
    layout.refresh(&shared, &library(), &tx).unwrap();
    shared.witness = online().witness;
    layout.refresh(&shared, &library(), &tx).unwrap();
    assert!(rx.try_recv().is_err());
}
