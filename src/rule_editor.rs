//! The editor owns an isolated draft. Keep the typed tree and occurrence keys
//! intact, including groups we didn't create. Only Save enters the desk's
//! normal account, revision and playlist capability checks.

use std::{cell::RefCell, collections::BTreeSet, rc::Rc};

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{
    AppWindow, Filters, ReorderRow, RuleChip, RuleLine, RuleOption, RuleSourceRow, RuleTrack,
    actions::new_slot,
    api::library::{
        RuleAvailability, RuleDefinition, RuleDuplicates, RuleMembership, RulePredicate as Node,
        RuleSide, RuleSort, RuleSource as Source, RuleTake,
    },
    credits::{catalog_credits, credit_model},
    pages::{MusicMetadata, count_label, duration_label, ui_text},
    rule_requests::{Choice, Requests, Update},
};

fn source_parts(source: &Source) -> (&str, &'static str, &str, Option<RuleTake>) {
    match source {
        Source::AllSaved { slot_id, take } => (slot_id, "saved", "", *take),
        Source::Playlist {
            slot_id,
            playlist_id,
            take,
        } => (slot_id, "playlist", playlist_id, *take),
        Source::TrackedPlaylist {
            slot_id,
            playlist_id,
            take,
        } => (slot_id, "trackedPlaylist", playlist_id, *take),
    }
}

fn source(kind: &str, id: String, take: Option<RuleTake>) -> Source {
    let slot_id = new_slot();
    match kind {
        "playlist" => Source::Playlist {
            slot_id,
            playlist_id: id,
            take,
        },
        "trackedPlaylist" => Source::TrackedPlaylist {
            slot_id,
            playlist_id: id,
            take,
        },
        _ => Source::AllSaved { slot_id, take },
    }
}

fn take_label(take: Option<RuleTake>, fallback: &str) -> String {
    match take {
        None => fallback.into(),
        Some(t) => format!(
            "{} {}",
            if t.side == RuleSide::First {
                "First"
            } else {
                "Last"
            },
            t.count
        ),
    }
}

fn reorder(sources: &mut Vec<Source>, key: &str, predecessor: &str) {
    let find = |k| sources.iter().position(|s| source_parts(s).0 == k);
    let Some(from) = find(key) else { return };
    let to = if predecessor.is_empty() {
        0
    } else if let Some(after) = find(predecessor) {
        after + usize::from(from > after)
    } else {
        return;
    };
    let source = sources.remove(from);
    sources.insert(to, source);
}

// A path indexes All/Any children in the original definition. Not is a
// modifier, never a sibling. Removing the last child prunes its empty parent.
fn split_path(path: &str) -> (&str, &str) {
    path.split_once('.').unwrap_or((path, ""))
}
fn bare(mut node: &Node) -> (&Node, bool) {
    let mut inverted = false;
    while let Node::Not { arg } = node {
        inverted = !inverted;
        node = arg;
    }
    (node, inverted)
}
fn bare_mut(mut node: &mut Node) -> &mut Node {
    while let Node::Not { arg } = node {
        node = arg;
    }
    node
}
fn children(node: &Node) -> &[Node] {
    match bare(node).0 {
        Node::All { args } | Node::Any { args } => args,
        _ => &[],
    }
}
fn node_at<'a>(draft: &'a RuleDefinition, path: &str) -> Option<&'a Node> {
    let mut parts = path.split('.');
    let mut item = match parts.next()? {
        "include" => draft.include.as_ref()?,
        "exclude" => draft.exclude.as_ref()?,
        _ => return None,
    };
    for part in parts {
        item = children(item).get(part.parse::<usize>().ok()?)?;
    }
    Some(item)
}

fn edit_node(
    draft: &mut RuleDefinition,
    path: &str,
    edit: impl FnOnce(Option<Node>) -> Option<Node>,
) {
    fn descend(
        node: Node,
        path: &str,
        edit: impl FnOnce(Option<Node>) -> Option<Node>,
    ) -> Option<Node> {
        let mut node = node;
        let (part, tail) = split_path(path);
        let (Node::All { args } | Node::Any { args }) = bare_mut(&mut node) else {
            return Some(node);
        };
        let Some(index) = part.parse::<usize>().ok().filter(|i| *i < args.len()) else {
            return Some(node);
        };
        let child = args.remove(index);
        let updated = if tail.is_empty() {
            edit(Some(child))
        } else {
            descend(child, tail, edit)
        };
        if let Some(child) = updated {
            args.insert(index, child);
        }
        (!args.is_empty()).then_some(node)
    }
    let (root, path) = split_path(path);
    let tree = match root {
        "include" => &mut draft.include,
        "exclude" => &mut draft.exclude,
        _ => return,
    };
    *tree = if path.is_empty() {
        edit(tree.take())
    } else {
        tree.take().and_then(|n| descend(n, path, edit))
    };
}

fn invert(node: Node) -> Node {
    match node {
        Node::Not { arg } => *arg,
        node => Node::Not {
            arg: Box::new(node),
        },
    }
}

fn append(old: Option<Node>, next: Node) -> Node {
    let Some(mut old) = old else { return next };
    if let Node::All { args } | Node::Any { args } = bare_mut(&mut old) {
        args.push(next);
        old
    } else {
        Node::Any {
            args: vec![old, next],
        }
    }
}

fn condition(draft: &mut RuleDefinition, op: &str, path: &str, mut next: Node, negative: bool) {
    if negative {
        next = invert(next);
    }
    edit_node(draft, path, |old| {
        Some(match op {
            "edit" => next,
            "group" => append(old, Node::All { args: vec![next] }),
            _ => append(old, next),
        })
    });
}

fn leaf(node: &Node) -> (&'static str, &'static str, &str) {
    match bare(node).0 {
        Node::Genre { value } => ("genre", "Genre", value),
        Node::GenreKnown { value } => ("known", "Genre", if *value { "Known" } else { "Unknown" }),
        Node::Artist { artist_id } => ("artist", "Artist", artist_id),
        Node::Album { album_id } => ("album", "Album", album_id),
        Node::Availability { value } => (
            "availability",
            "Audio",
            if *value == RuleAvailability::Available {
                "Available"
            } else {
                "Unavailable"
            },
        ),
        Node::Membership {
            source: RuleMembership::Playlist { playlist_id },
        } => ("playlist", "In playlist", playlist_id),
        Node::Membership {
            source: RuleMembership::TrackedPlaylist { playlist_id },
        } => ("trackedPlaylist", "In tracked playlist", playlist_id),
        _ => unreachable!("Only leaves get chips"),
    }
}

fn genre(value: &str) -> Result<Node, &'static str> {
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if value.is_empty()
        || value.contains(',')
        || value.len() > 200
        || value.chars().count() > 100
        || value.chars().any(char::is_control)
        || matches!(
            value.to_lowercase().as_str(),
            "undefined" | "unknown" | "n/a"
        )
    {
        return Err("Enter one genre of up to 100 characters.");
    }
    Ok(Node::Genre { value })
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

#[derive(Default)]
struct Picker {
    op: String,
    path: String,
    choices: Vec<Choice>,
    kind: String,
    query: String,
    revision: i32,
}

struct Session {
    draft: RuleDefinition,
    target: Option<(String, u64)>,
    undo: Vec<RuleDefinition>,
    names: Vec<Choice>,
    names_error: &'static str,
    genres: BTreeSet<String>,
    picker: Picker,
    preview: i32,
    duration: u64,
    tracks: Rc<VecModel<RuleTrack>>,
}

impl Session {
    fn new(draft: RuleDefinition, target: Option<(String, u64)>) -> Self {
        Self {
            draft,
            target,
            undo: vec![],
            names: vec![],
            names_error: "",
            genres: BTreeSet::new(),
            picker: Picker::default(),
            preview: 0,
            duration: 0,
            tracks: Rc::new(VecModel::default()),
        }
    }

    fn name(&self, kind: &str, id: &str) -> String {
        if let Some(item) = self.names.iter().find(|c| c.kind == kind && c.id == id) {
            return item.name.clone();
        }
        match kind {
            "saved" => "Saved library",
            "playlist" => "Playlist unavailable",
            "trackedPlaylist" => "Tracked playlist",
            "artist" => "Artist unavailable",
            "album" => "Album unavailable",
            _ => id,
        }
        .into()
    }

    fn remember(&mut self, choice: Choice) {
        if let Some(existing) = self
            .names
            .iter_mut()
            .find(|item| item.kind == choice.kind && item.id == choice.id)
        {
            *existing = choice;
        } else {
            self.names.push(choice);
        }
    }

    fn chip(&self, item: &Node, path: &str) -> RuleChip {
        let (kind, label, value) = leaf(item);
        let label = if bare(item).1 {
            format!("Not {label}")
        } else {
            label.into()
        };
        RuleChip {
            path: path.into(),
            label: label.into(),
            value: self.name(kind, value).into(),
        }
    }

    fn lines(&self, path: &str, item: Option<&Node>, join: &str, lines: &mut Vec<RuleLine>) {
        let depth = path.matches('.').count() as i32;
        let args = item.map(children).unwrap_or_default();
        let all = item.is_some_and(|n| matches!(bare(n).0, Node::All { .. }));
        let mut chips = vec![];
        if let Some(node) = item
            && args.is_empty()
        {
            chips.push(self.chip(node, path));
        }
        let mut groups = vec![];
        for (i, node) in args.iter().enumerate() {
            let child = format!("{path}.{i}");
            if children(node).is_empty() {
                chips.push(self.chip(node, &child));
            } else {
                groups.push((child, node));
            }
        }
        let mut connected = !chips.is_empty();
        lines.push(RuleLine {
            path: path.into(),
            depth,
            join: join.into(),
            title: match path {
                "include" => "Include",
                "exclude" => "Exclude",
                _ => "Group",
            }
            .into(),
            all,
            count: args.len() as i32,
            negative: !args.is_empty() && item.is_some_and(|n| bare(n).1),
            chips: model(chips),
        });
        // All and Any are commutative. Group the direct chips together for
        // wrapping, retaining their original paths and order on the wire.
        for (path, node) in groups {
            self.lines(
                &path,
                Some(node),
                if !connected {
                    ""
                } else if all {
                    "and"
                } else {
                    "or"
                },
                lines,
            );
            connected = true;
        }
    }

    fn refresh(&self, f: &Filters) {
        let mut sources = vec![];
        let mut order = vec![];
        for s in &self.draft.sources {
            let (key, kind, id, take) = source_parts(s);
            let name = self.name(kind, id);
            sources.push(RuleSourceRow {
                name: name.clone().into(),
                limit: take_label(take, "All tracks").into(),
                tracked: kind == "trackedPlaylist",
            });
            order.push(ReorderRow {
                key: key.into(),
                title: name.into(),
                subtitle: take_label(take, "All tracks").into(),
                reorderable: true,
                ..Default::default()
            });
        }
        f.set_sources(model(sources));
        f.set_order(model(order));
        let mut include = vec![];
        self.lines("include", self.draft.include.as_ref(), "", &mut include);
        let mut exclude = vec![];
        self.lines("exclude", self.draft.exclude.as_ref(), "", &mut exclude);
        f.set_include(model(include));
        f.set_exclude(model(exclude));
        f.set_sort_title(self.draft.sort == RuleSort::Title);
        f.set_unique(self.draft.duplicates == RuleDuplicates::Unique);
        f.set_limit(take_label(self.draft.take, "No limit").into());
        f.set_can_undo(!self.undo.is_empty());
    }

    fn preview(&mut self, ui: &AppWindow, requests: &Requests) {
        let f = ui.global::<Filters>();
        self.refresh(&f);
        self.preview += 1;
        ui.set_form_value(serde_json::to_string(&self.draft).unwrap().into());
        f.set_updating(true);
        f.set_summary("Updating…".into());
        f.set_preview_message("".into());
        f.set_more_tracks(false);
        self.duration = 0;
        if self.preview == 1 {
            f.set_tracks(self.tracks.clone().into());
        }
        requests.preview(self.preview, self.target.clone(), self.draft.clone());
    }

    fn options(&self, f: &Filters) {
        f.set_choices(model(
            self.picker
                .choices
                .iter()
                .map(|c| RuleOption {
                    key: format!("{}/{}", c.kind, c.id).into(),
                    title: c.name.clone().into(),
                    detail: c.detail.clone().into(),
                })
                .collect(),
        ));
    }

    fn local_choices(&mut self, f: &Filters) {
        let q = self.picker.query.trim().to_lowercase();
        let kind = self.picker.kind.as_str();
        let simple = |name: &str| Choice {
            kind: "value",
            id: name.into(),
            name: name.into(),
            detail: String::new(),
        };
        let mut choices = vec![];
        let mut message = "";
        match kind {
            "source" | "playlist" => {
                if kind == "source" && "saved library".contains(&q) {
                    choices.push(Choice {
                        kind: "saved",
                        id: String::new(),
                        name: "Saved library".into(),
                        detail: String::new(),
                    });
                }
                choices.extend(
                    self.names
                        .iter()
                        .filter(|c| {
                            matches!(c.kind, "playlist" | "trackedPlaylist")
                                && !(c.kind == "playlist"
                                    && self.target.as_ref().is_some_and(|(id, _)| id == &c.id))
                                && c.name.to_lowercase().contains(&q)
                        })
                        .cloned(),
                );
                message = if !self.names_error.is_empty() {
                    self.names_error
                } else if choices.is_empty() {
                    "No matching playlists"
                } else {
                    ""
                };
            }
            "genre" => choices.extend(
                self.genres
                    .iter()
                    .filter(|v| v.to_lowercase().contains(&q))
                    .map(|v| simple(v)),
            ),
            "known" => choices.extend([simple("Known"), simple("Unknown")]),
            "availability" => choices.extend([simple("Available"), simple("Unavailable")]),
            _ => return,
        }
        f.set_picker_message(message.into());
        self.picker.choices = choices;
        self.options(f);
    }

    fn query(&mut self, f: &Filters, requests: &Requests, kind: &str, text: &str) {
        self.picker.revision += 1;
        self.picker.kind = kind.into();
        self.picker.query = text.into();
        f.set_kind(kind.into());
        f.set_query(text.into());
        f.set_picker_error("".into());
        f.set_more_options(false);
        f.set_search_serial(self.picker.revision);
        if matches!(kind, "artist" | "album") {
            self.picker.choices.clear();
            self.options(f);
            let empty = text.trim().is_empty();
            f.set_picker_message(if empty { "" } else { "Searching…" }.into());
            requests.search(self.picker.revision, if empty { "" } else { kind }, text);
        } else {
            requests.search(self.picker.revision, "", "");
            self.local_choices(f);
        }
    }

    fn open_picker(&mut self, f: &Filters, requests: &Requests, op: &str, path: &str) {
        self.picker.op = op.into();
        self.picker.path = path.into();
        f.set_negative(false);
        f.set_picker_error("".into());
        f.set_picker_message("".into());
        f.set_editing(op == "edit");
        let (panel, title) = match op {
            "limit" => {
                let take = if path == "result" {
                    self.draft.take
                } else {
                    path.parse::<usize>()
                        .ok()
                        .and_then(|i| self.draft.sources.get(i))
                        .and_then(|s| source_parts(s).3)
                };
                f.set_side(
                    match take.map(|t| t.side) {
                        None => "all",
                        Some(RuleSide::First) => "first",
                        _ => "last",
                    }
                    .into(),
                );
                f.set_amount(take.map_or(50, |t| t.count).to_string().into());
                (
                    "limit",
                    if path == "result" {
                        "Result limit"
                    } else {
                        "Source limit"
                    },
                )
            }
            "order" => ("order", "Reorder sources"),
            "source" => {
                self.query(f, requests, "source", "");
                (
                    "source",
                    if path == "new" {
                        "Add source"
                    } else {
                        "Change source"
                    },
                )
            }
            _ => {
                let mut kind = "genre";
                let mut text = String::new();
                if op == "edit"
                    && let Some(n) = node_at(&self.draft, path)
                {
                    let (key, _, value) = leaf(n);
                    kind = if key == "trackedPlaylist" {
                        "playlist"
                    } else {
                        key
                    };
                    if !matches!(key, "known" | "availability") {
                        text = self.name(key, value);
                        if !matches!(key, "genre")
                            && !self.names.iter().any(|c| c.kind == key && c.id == value)
                        {
                            text.clear();
                        }
                    }
                    f.set_negative(bare(n).1);
                }
                self.query(f, requests, kind, &text);
                (
                    "filter",
                    match op {
                        "group" => "New group",
                        "edit" => "Edit filter",
                        _ => {
                            if path.starts_with("include") {
                                "Include"
                            } else {
                                "Exclude"
                            }
                        }
                    },
                )
            }
        };
        f.set_heading(title.into());
        f.set_panel(panel.into());
    }

    fn dismiss(&mut self, f: &Filters, requests: &Requests) {
        requests.search(self.picker.revision, "", "");
        self.picker.revision += 1;
        self.picker.kind.clear();
        f.set_panel("".into());
        f.set_more_options(false);
    }

    fn apply_choice(
        &mut self,
        draft: &mut RuleDefinition,
        c: Choice,
        negative: bool,
    ) -> Result<(), &'static str> {
        let path = &self.picker.path;
        if self.picker.op == "source" {
            if path == "new" {
                draft.sources.push(source(c.kind, c.id, None));
            } else if let Ok(index) = path.parse::<usize>()
                && let Some(old) = draft.sources.get_mut(index)
            {
                let (_, kind, id, take) = source_parts(old);
                if (kind, id) != (c.kind, c.id.as_str()) {
                    *old = source(c.kind, c.id, take);
                }
            }
            return Ok(());
        }
        let node = match self.picker.kind.as_str() {
            "artist" => Node::Artist {
                artist_id: c.id.clone(),
            },
            "album" => Node::Album {
                album_id: c.id.clone(),
            },
            "known" => Node::GenreKnown {
                value: c.id == "Known",
            },
            "availability" => Node::Availability {
                value: if c.id == "Available" {
                    RuleAvailability::Available
                } else {
                    RuleAvailability::Unavailable
                },
            },
            "playlist" => Node::Membership {
                source: if c.kind == "trackedPlaylist" {
                    RuleMembership::TrackedPlaylist {
                        playlist_id: c.id.clone(),
                    }
                } else {
                    RuleMembership::Playlist {
                        playlist_id: c.id.clone(),
                    }
                },
            },
            _ => genre(&c.name)?,
        };
        condition(draft, &self.picker.op, path, node, negative);
        if matches!(c.kind, "artist" | "album") {
            self.remember(c);
        }
        Ok(())
    }

    fn change(
        &mut self,
        f: &Filters,
        draft: &mut RuleDefinition,
        op: &str,
        path: &str,
        value: &str,
    ) -> Result<(), &'static str> {
        match op {
            "move" => reorder(&mut draft.sources, path, value),
            "sort" => {
                draft.sort = if draft.sort == RuleSort::Title {
                    RuleSort::SourceOrder
                } else {
                    RuleSort::Title
                }
            }
            "duplicates" => {
                draft.duplicates = if draft.duplicates == RuleDuplicates::Keep {
                    RuleDuplicates::Unique
                } else {
                    RuleDuplicates::Keep
                }
            }
            "remove-source" => {
                if let Ok(i) = path.parse::<usize>()
                    && i < draft.sources.len()
                    && draft.sources.len() > 1
                {
                    draft.sources.remove(i);
                }
            }
            "apply-limit" => {
                let take = match f.get_side().as_str() {
                    "all" => None,
                    side => Some(RuleTake {
                        side: if side == "first" {
                            RuleSide::First
                        } else {
                            RuleSide::Last
                        },
                        count: f
                            .get_amount()
                            .trim()
                            .parse::<u32>()
                            .ok()
                            .filter(|n| (1..=i32::MAX as u32).contains(n))
                            .ok_or("Enter a whole number from 1 to 2,147,483,647.")?,
                    }),
                };
                if self.picker.path == "result" {
                    draft.take = take;
                } else if let Ok(i) = self.picker.path.parse::<usize>()
                    && let Some(s) = draft.sources.get_mut(i)
                {
                    match s {
                        Source::AllSaved { take: t, .. }
                        | Source::Playlist { take: t, .. }
                        | Source::TrackedPlaylist { take: t, .. } => *t = take,
                    }
                }
            }
            "remove" => edit_node(
                draft,
                if path.is_empty() {
                    &self.picker.path
                } else {
                    path
                },
                |_| None,
            ),
            "invert" => edit_node(draft, path, |n| n.map(invert)),
            "mode" => edit_node(draft, path, |n| {
                n.map(|mut n| {
                    let node = bare_mut(&mut n);
                    if let Node::All { args } | Node::Any { args } = node {
                        let args = std::mem::take(args);
                        *node = if value == "all" {
                            Node::All { args }
                        } else {
                            Node::Any { args }
                        };
                    }
                    n
                })
            }),
            "pick" | "genre" => {
                let c = if op == "genre" {
                    Choice {
                        kind: "value",
                        id: String::new(),
                        name: f.get_query().to_string(),
                        detail: String::new(),
                    }
                } else {
                    path.parse::<usize>()
                        .ok()
                        .and_then(|i| self.picker.choices.get(i))
                        .cloned()
                        .ok_or("Choose a match.")?
                };
                self.apply_choice(draft, c, f.get_negative())?;
            }
            _ => return Ok(()),
        }
        if !draft.is_valid() {
            return Err("Use up to four levels and 32 filters.");
        }
        Ok(())
    }

    fn command(&mut self, ui: &AppWindow, requests: &Requests, op: &str, path: &str, value: &str) {
        let f = ui.global::<Filters>();
        f.set_warning("".into());
        match op {
            "order" | "source" | "add" | "edit" | "group" | "limit" => {
                self.open_picker(&f, requests, op, path)
            }
            "dismiss" => self.dismiss(&f, requests),
            "kind" => self.query(&f, requests, path, ""),
            "search" => self.query(&f, requests, path, value),
            "more-tracks" => {
                f.set_more_tracks(false);
                requests.more(self.preview, "preview");
            }
            "more-options" => {
                f.set_more_options(false);
                requests.more(self.picker.revision, &self.picker.kind);
            }
            "undo" => {
                if let Some(previous) = self.undo.pop() {
                    self.draft = previous;
                    self.preview(ui, requests);
                }
            }
            _ => {
                let mut next = self.draft.clone();
                if let Err(message) = self.change(&f, &mut next, op, path, value) {
                    if f.get_panel().is_empty() {
                        f.set_warning(message.into())
                    } else {
                        f.set_picker_error(message.into())
                    }
                    return;
                }
                if op != "move" {
                    self.dismiss(&f, requests);
                }
                if next != self.draft {
                    if self.undo.len() == 80 {
                        self.undo.remove(0);
                    }
                    self.undo.push(std::mem::replace(&mut self.draft, next));
                    self.preview(ui, requests);
                }
            }
        }
    }

    fn receive(&mut self, f: &Filters, revision: i32, update: Update) {
        match update {
            Update::Names(items) => {
                for item in items {
                    self.remember(item);
                }
                self.refresh(f);
                if matches!(self.picker.kind.as_str(), "source" | "playlist") {
                    self.local_choices(f);
                }
            }
            Update::Search {
                choices,
                append,
                more,
            } if revision == self.picker.revision => {
                if !append {
                    self.picker.choices.clear();
                }
                self.picker.choices.extend(choices);
                self.options(f);
                f.set_picker_message(
                    if self.picker.choices.is_empty() {
                        "No matches"
                    } else {
                        ""
                    }
                    .into(),
                );
                f.set_more_options(more);
            }
            Update::Preview {
                tracks,
                total,
                append,
                more,
            } if revision == self.preview => {
                if !append {
                    self.duration = 0;
                }
                let mut rows = Vec::with_capacity(tracks.len());
                for track in tracks {
                    self.genres.extend(track.genres);
                    self.duration = self.duration.saturating_add(track.duration_ms);
                    let music =
                        MusicMetadata::track_credits(&track.artists, track.album_artist.as_ref());
                    rows.push(RuleTrack {
                        title: if track.name.trim().is_empty() {
                            "Untitled track".into()
                        } else {
                            ui_text(&track.name).into()
                        },
                        track_id: track.id.into(),
                        credits: credit_model(catalog_credits(&music, "")),
                        duration: duration_label(track.duration_ms).into(),
                        available: track.has_audio,
                    });
                }
                if append {
                    self.tracks.extend(rows);
                } else {
                    self.tracks.set_vec(rows);
                    f.set_preview_serial(self.preview);
                }
                f.set_updating(false);
                let mut summary = count_label(total, "track", "tracks");
                if !more && self.duration > 0 {
                    summary.push_str(&format!("  ·  {}", duration_label(self.duration)));
                }
                f.set_summary(summary.into());
                f.set_preview_message(
                    if total == 0 {
                        "No tracks match these filters."
                    } else {
                        ""
                    }
                    .into(),
                );
                f.set_more_tracks(more);
                if self.picker.kind == "genre" {
                    self.local_choices(f);
                }
            }
            Update::Error {
                kind: "preview",
                message,
            } if revision == self.preview => {
                if f.get_updating() {
                    self.tracks.set_vec(vec![]);
                }
                f.set_updating(false);
                if self.tracks.row_count() == 0 {
                    f.set_summary("".into());
                }
                f.set_preview_message(message.into());
                f.set_more_tracks(false);
            }
            Update::Error {
                kind: "names",
                message,
            } => {
                self.names_error = message;
                if matches!(self.picker.kind.as_str(), "source" | "playlist") {
                    self.local_choices(f);
                }
            }
            Update::Error { kind, message }
                if revision == self.picker.revision && kind == self.picker.kind =>
            {
                f.set_picker_message(message.into());
                f.set_more_options(false);
            }
            _ => (),
        }
    }
}

// One editor per AppWindow. The worker posts owned batches to this UI thread.
// Pass them directly through the window's callback without JSON or row copies.
thread_local! {
    static DELIVERY:RefCell<Option<Update>>=const{RefCell::new(None)};
}

pub(crate) fn receive(ui: &AppWindow, revision: i32, result: Update) {
    DELIVERY.set(Some(result));
    ui.global::<Filters>().invoke_deliver(revision);
    DELIVERY.take();
}

pub(crate) fn install(ui: &AppWindow, requests: Requests) {
    let state = Rc::new(RefCell::new(None::<Session>));
    let f = ui.global::<Filters>();
    let (active, weak, api) = (state.clone(), ui.as_weak(), requests.clone());
    f.on_begin(move |target, revision| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(draft) = serde_json::from_str::<RuleDefinition>(&ui.get_form_value()) else {
            ui.set_form_error("The playlist rules are unavailable.".into());
            return;
        };
        let target = if target.is_empty() {
            None
        } else {
            Some((target.to_string(), revision.parse().unwrap_or_default()))
        };
        let mut s = Session::new(draft, target);
        api.open(0, &s.draft);
        let f = ui.global::<Filters>();
        f.set_warning("".into());
        f.set_panel("".into());
        s.preview(&ui, &api);
        active.replace(Some(s));
    });
    let (active, weak, api) = (state.clone(), ui.as_weak(), requests.clone());
    f.on_command(move |op, path, value| {
        if let Some(ui) = weak.upgrade()
            && let Some(s) = active.borrow_mut().as_mut()
        {
            s.command(&ui, &api, &op, &path, &value);
        }
    });
    let (active, weak) = (state.clone(), ui.as_weak());
    f.on_deliver(move |revision| {
        if let Some(ui) = weak.upgrade()
            && let Some(s) = active.borrow_mut().as_mut()
            && let Some(update) = DELIVERY.take()
        {
            s.receive(&ui.global::<Filters>(), revision, update);
        }
    });
    let weak = ui.as_weak();
    f.on_close(move || {
        requests.clear();
        state.take();
        if let Some(ui) = weak.upgrade() {
            let f = ui.global::<Filters>();
            f.set_panel("".into());
            f.set_sources(Default::default());
            f.set_order(Default::default());
            f.set_include(Default::default());
            f.set_exclude(Default::default());
            f.set_choices(Default::default());
            f.set_tracks(Default::default());
            f.set_query("".into());
            f.set_summary("".into());
            f.set_preview_message("".into());
            f.set_warning("".into());
            f.set_more_tracks(false);
            f.set_more_options(false);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn recipe() -> RuleDefinition {
        serde_json::from_value(json!({
            "version":1,"sort":"sourceOrder","duplicates":"unique","take":{"side":"last","count":20},
            "sources":[
                {"kind":"playlist","playlistId":"p","slotId":new_slot(),"take":{"side":"first","count":3}},
                {"kind":"playlist","playlistId":"p","slotId":new_slot()},
                {"kind":"trackedPlaylist","playlistId":"remote","slotId":new_slot()},
            ],
            "include":{"op":"all","args":[
                {"op":"genre","value":"soul"},
                {"op":"not","arg":{"op":"any","args":[
                    {"op":"album","albumId":"album:id"},
                    {"op":"artist","artistId":"artist:id"}
                ]}},
                {"op":"genreKnown","value":true}
            ]},
            "exclude":{"op":"membership","source":{"kind":"trackedPlaylist","playlistId":"other"}}
        })).unwrap()
    }

    #[test]
    fn nested_expressions_retain_paths_and_only_the_chosen_value_changes() {
        let mut d = recipe();
        assert!(d.is_valid());
        let before = d.clone();
        let s = Session::new(d.clone(), None);
        let mut lines = vec![];
        s.lines("include", d.include.as_ref(), "", &mut lines);
        assert!(lines[0].all && !lines[0].negative);
        assert!(!lines[1].all && lines[1].negative);
        assert_eq!(lines[0].chips.row_data(1).unwrap().path, "include.2");
        assert_eq!(lines[1].chips.row_data(0).unwrap().path, "include.1.0");
        assert!(
            !lines[1]
                .chips
                .row_data(0)
                .unwrap()
                .value
                .contains("album:id")
        );
        condition(
            &mut d,
            "edit",
            "include.1.1",
            genre("Deep house").unwrap(),
            false,
        );
        assert!(d.is_valid());
        assert_eq!(
            node_at(&d, "include.1.1"),
            Some(&genre("Deep house").unwrap())
        );
        assert!(bare(node_at(&d, "include.1").unwrap()).1);
        assert_eq!(d.sources, before.sources);
        assert_eq!(d.exclude, before.exclude);
        assert_eq!(d.take, before.take);
        edit_node(&mut d, "include.1.0", |_| None);
        edit_node(&mut d, "include.1.0", |_| None);
        assert!(d.is_valid());
        assert_eq!(node_at(&d, "include.1"), node_at(&before, "include.2"));
    }

    #[test]
    fn direct_leaf_addition_preserves_the_original_and_empty_groups_disappear() {
        let mut d = recipe();
        let first = d.exclude.clone();
        condition(
            &mut d,
            "group",
            "exclude",
            genre(" Alt   pop ").unwrap(),
            true,
        );
        assert_eq!(node_at(&d, "exclude.0"), first.as_ref());
        assert!(matches!(node_at(&d, "exclude.1"), Some(Node::All { .. })));
        let item = node_at(&d, "exclude.1.0").unwrap();
        assert!(bare(item).1);
        assert_eq!(leaf(item).2, "Alt pop");
        edit_node(&mut d, "exclude.0", |_| None);
        edit_node(&mut d, "exclude.0.0", |_| None);
        assert!(d.exclude.is_none());
        assert!(d.is_valid());
        condition(
            &mut d,
            "add",
            "exclude",
            Node::GenreKnown { value: false },
            false,
        );
        assert_eq!(d.exclude, Some(Node::GenreKnown { value: false }));
    }

    #[test]
    fn drag_preserves_distinct_slots_of_repeated_sources_and_their_limits() {
        let mut d = recipe();
        let before = d.sources.clone();
        let key = |i: usize| source_parts(&before[i]).0;
        reorder(&mut d.sources, key(0), key(2));
        assert_eq!(
            d.sources,
            [before[1].clone(), before[2].clone(), before[0].clone()]
        );
        reorder(&mut d.sources, key(2), key(1));
        reorder(&mut d.sources, key(0), "");
        assert_eq!(d.sources, before);
        reorder(&mut d.sources, "stale", key(2));
        assert_eq!(d.sources, before);
    }

    #[test]
    fn rejected_conditions_do_not_broaden_the_definition() {
        let mut d = recipe();
        condition(&mut d, "group", "include.1", genre("pop").unwrap(), false);
        assert!(!d.is_valid());
        for v in [
            "",
            "   ",
            "rock,pop",
            "N/A",
            "unknown",
            "undefined",
            &"a".repeat(101),
        ] {
            assert!(genre(v).is_err());
        }
    }
}
