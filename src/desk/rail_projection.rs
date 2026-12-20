//! A projection only: neither sorting, filtering nor collapsing edits the preorder.
use super::{Order, Row, end};
use std::collections::{HashMap, HashSet};

pub(crate) struct Item {
    pub id: String,
    pub name: String,
    pub played_at: u64,
    pub saved: bool,
    pub rules: bool,
}

pub(crate) struct Library {
    by_id: HashMap<String, Item>,
    ordered: Vec<String>,
}

impl Library {
    pub(crate) fn new(items: impl Iterator<Item = Item>) -> Self {
        let by_id: HashMap<_, _> = items.map(|p| (p.id.clone(), p)).collect();
        let mut ordered: Vec<_> = by_id.keys().cloned().collect();
        // Match Android's locale-independent UTF-16 comparison for the unarranged
        // Custom tail, including supplementary characters and tied names.
        ordered.sort_by_cached_key(|id| {
            (
                by_id[id]
                    .name
                    .to_lowercase()
                    .encode_utf16()
                    .collect::<Vec<_>>(),
                id.encode_utf16().collect::<Vec<_>>(),
            )
        });
        Self { by_id, ordered }
    }

    // Missing IDs are leaves. Undo and migration preserve partial layouts.
    pub(super) fn existing(&self, rows: &[Row]) -> Vec<Row> {
        rows.iter()
            .filter(|row| {
                row.name.is_some()
                    || row
                        .key
                        .strip_prefix("p:")
                        .is_some_and(|id| self.by_id.contains_key(id))
            })
            .cloned()
            .collect()
    }

    // Append any new summaries at root, never guessing a position from a
    // filtered view. Preorder validation has already guaranteed unique keys.
    pub(super) fn arrange(&self, rows: &[Row]) -> Vec<Row> {
        let mut result = self.existing(rows);
        let known: HashSet<_> = rows
            .iter()
            .filter_map(|row| row.key.strip_prefix("p:"))
            .collect();
        result.extend(
            self.ordered
                .iter()
                .filter(|id| !known.contains(id.as_str()))
                .map(|id| Row {
                    key: format!("p:{id}"),
                    depth: 0,
                    name: None,
                }),
        );
        result
    }
}

#[derive(Default)]
pub(super) struct Filter {
    pub kind: String,
    pub query: String,
}

#[derive(Default)]
pub(crate) struct Entry {
    pub key: String,
    pub id: String,
    pub name: String,
    pub depth: usize,
    pub count: usize,
    pub open: bool,
    pub selected: bool,
}

struct Branch {
    entry: Entry,
    played_at: u64,
    matches: bool,
    visible: Vec<Entry>,
}

pub(super) struct Projection<'a> {
    pub library: &'a Library,
    pub order: Order,
    pub open: &'a HashSet<String>,
    pub filter: &'a Filter,
    pub active: Option<&'a str>,
}

impl Projection<'_> {
    pub fn visible(&self, rows: &[Row]) -> Vec<Entry> {
        self.branch(&self.library.arrange(rows)).visible
    }

    // Input is a validated preorder with at most 32 ancestor levels. Always
    // aggregate the full subtree, even when its visible descendants are empty.
    fn branch(&self, mut rows: &[Row]) -> Branch {
        let mut parent = Branch {
            entry: Entry::default(),
            played_at: 0,
            matches: false,
            visible: vec![],
        };
        let mut children = vec![];
        while let Some(row) = rows.first() {
            let stop = end(rows, 0);
            let mut child = if let Some(name) = &row.name {
                let mut folder = self.branch(&rows[1..stop]);
                folder.entry.name = name.clone();
                folder.entry.open = self.open.contains(&row.key);
                folder.matches |=
                    self.filter.kind.is_empty() && name.to_lowercase().contains(&self.filter.query);
                folder
            } else {
                let item = &self.library.by_id[&row.key[2..]];
                let eligible = match self.filter.kind.as_str() {
                    "Saved" => item.saved,
                    "Rules" => item.rules,
                    _ => true,
                };
                Branch {
                    entry: Entry {
                        id: item.id.clone(),
                        name: item.name.clone(),
                        count: 1,
                        selected: self.active == Some(item.id.as_str()),
                        ..Default::default()
                    },
                    played_at: item.played_at,
                    matches: eligible && item.name.to_lowercase().contains(&self.filter.query),
                    visible: vec![],
                }
            };
            rows = &rows[stop..];
            child.entry.key = row.key.clone();
            child.entry.depth = row.depth;
            parent.entry.count += child.entry.count;
            parent.entry.selected |= child.entry.selected;
            parent.played_at = parent.played_at.max(child.played_at);
            if child.matches {
                parent.matches = true;
                children.push(child);
            }
        }
        if self.order != Order::Custom {
            children.sort_by_cached_key(|c| {
                (
                    std::cmp::Reverse(if self.order == Order::Recent {
                        c.played_at
                    } else {
                        0
                    }),
                    c.entry.name.to_lowercase(),
                    c.entry.key.clone(),
                )
            });
        }
        for child in children {
            let open = child.entry.open;
            parent.visible.push(child.entry);
            if open {
                parent.visible.extend(child.visible);
            }
        }
        parent
    }
}

#[test]
fn unarranged_custom_tail_matches_android() {
    let source = [
        ("z", "Zulu"),
        ("a", "alpha"),
        ("b", "Alpha"),
        ("music", "🎵"),
        ("other", "\u{e000}"),
    ];
    let library = Library::new(source.into_iter().map(|(id, name)| Item {
        id: id.into(),
        name: name.into(),
        played_at: 0,
        saved: false,
        rules: false,
    }));
    assert_eq!(library.ordered, ["a", "b", "z", "music", "other"]);
}
