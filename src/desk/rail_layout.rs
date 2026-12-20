//! Account layout writes are whole-preorder CAS commands. Keep the confirmed
//! projection visible while a command is in flight; never replay a command.
//! At revision zero the device preorder remains the browse and edit base.
//! A durable attempt marker fences only automatic import, not recovery.
#[path = "rail_preferences.rs"]
mod preferences;
#[path = "rail_projection.rs"]
mod projection;
#[cfg(test)]
#[path = "rail_layout_tests.rs"]
mod tests;

use super::{Access, Command, PERSONAL_WRITE_TIMEOUT, PersonalCommand, Status};
use crate::personal::{LayoutRow as Row, PlaylistLayout};
use preferences::Store;
pub(super) use projection::{Entry, Item, Library};
use projection::{Filter, Projection};
use serde::{Deserialize, Serialize};
use tokio::{sync::mpsc::Sender, time::Instant};

const STALE: &str = "That playlist or folder is no longer available.";
const CONFLICT: &str = "The playlist layout changed. Your change wasn’t applied.";
const UNCONFIRMED: &str = "Couldn’t confirm the playlist layout change.";
const LIMITS: &str = "A layout can have up to 100 folders and 32 nested levels.";
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Order {
    Name,
    Recent,
    #[default]
    Custom,
}

impl Order {
    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Recent => "Recently played",
            Self::Custom => "Custom order",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    Before,
    After,
    Inside,
    Root,
}

pub(super) enum Edit {
    Create {
        parent: String,
        name: String,
    },
    Rename {
        key: String,
        name: String,
    },
    Dissolve(String),
    Toggle(String),
    Sort(Order),
    Filter {
        kind: String,
        query: String,
    },
    Move {
        key: String,
        target: String,
        place: Place,
    },
    Undo,
}

impl Edit {
    pub(super) fn parse(op: &str, key: String, value: String) -> Option<Self> {
        Some(match op {
            "new-folder" => Self::Create {
                parent: key,
                name: value,
            },
            "rename-folder" => Self::Rename { key, name: value },
            "toggle" => Self::Toggle(key),
            "dissolve" => Self::Dissolve(key),
            "undo-layout" => Self::Undo,
            "sort" => Self::Sort(
                [Order::Name, Order::Recent, Order::Custom]
                    .into_iter()
                    .find(|o| o.label() == value)?,
            ),
            "filter" if matches!(key.as_str(), "" | "Saved" | "Rules") => Self::Filter {
                kind: key,
                query: value,
            },
            _ => Self::Move {
                key,
                place: match op {
                    "before" => Place::Before,
                    "after" => Place::After,
                    "inside" => Place::Inside,
                    "root" => Place::Root,
                    _ => return None,
                },
                target: value,
            },
        })
    }
}

fn name(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err("Enter a folder name.");
    }
    if value.chars().count() > 60 {
        return Err("Folder names can have up to 60 characters.");
    }
    Ok(value)
}

fn index(rows: &[Row], key: &str) -> Result<usize> {
    rows.iter().position(|row| row.key == key).ok_or(STALE)
}

fn end(rows: &[Row], start: usize) -> usize {
    let depth = rows[start].depth;
    start
        + 1
        + rows[start + 1..]
            .iter()
            .take_while(|r| r.depth > depth)
            .count()
}

fn folder(rows: &[Row], key: &str) -> Result<usize> {
    let i = index(rows, key)?;
    rows[i].name.is_some().then_some(i).ok_or(STALE)
}

// Inside and Root append; before and after operate on whole subtrees,
// including collapsed descendants. Only a move freezes the unarranged tail.
fn move_item(rows: &mut Vec<Row>, key: &str, target: &str, place: Place) -> Result<()> {
    let start = index(rows, key)?;
    let stop = end(rows, start);
    let (mut at, depth) = if place == Place::Root {
        (rows.len(), 0)
    } else {
        let i = index(rows, target)?;
        if (start..stop).contains(&i) {
            return Err("Choose a destination outside this folder.");
        }
        let row = &rows[i];
        match place {
            Place::Before => (i, row.depth),
            Place::After => (end(rows, i), row.depth),
            Place::Inside if row.name.is_some() => (end(rows, i), row.depth + 1),
            _ => return Err(STALE),
        }
    };
    if at >= stop {
        at -= stop - start;
    }
    let old_depth = rows[start].depth;
    let mut moving: Vec<_> = rows.drain(start..stop).collect();
    for row in &mut moving {
        row.depth = row.depth - old_depth + depth;
    }
    rows.splice(at..at, moving);
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Witness {
    epoch: u64,
    generation: u64,
    mode: u64,
    interruption: u64,
    refused: u64,
}

#[derive(Default)]
pub(super) struct Shared {
    pub layout: PlaylistLayout,
    witness: Option<Witness>,
    // Fence a not-yet-admitted import, not a pending write. Periodic account
    // snapshots carry no command identity and cannot prove a rejection.
    snapshot: u64,
}

impl Shared {
    pub fn new(
        layout: PlaylistLayout,
        status: Status,
        mode: u64,
        snapshot: u64,
        online: bool,
    ) -> Self {
        let witness = (online && snapshot != 0).then_some(Witness {
            epoch: status.epoch,
            generation: status.generation,
            mode,
            interruption: status.interruption,
            refused: status.refused,
        });
        Self {
            layout,
            witness,
            snapshot,
        }
    }
}

struct Pending {
    source: Witness,
    sent: PlaylistLayout,
    undo: Option<Vec<Row>>,
    expand: Vec<String>,
    deadline: Instant,
}

#[derive(Default)]
pub(super) struct Layout {
    store: Store,
    epoch: Option<u64>,
    filter: Filter,
    pending: Option<Pending>,
    undo: Option<PlaylistLayout>,
    // Only the original connection and snapshot may use the saved marker.
    import: Option<(Witness, u64)>,
    import_blocked: bool,
}

impl Layout {
    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        Self {
            store: Store::fixture(Default::default()),
            ..Self::default()
        }
    }

    pub(super) fn bind(&mut self, access: Option<&Access>) {
        let next = access
            .and_then(|a| a.api.authenticated_account(&a.session).ok())
            .map(|(origin, account)| preferences::scope(origin, account));
        let epoch = access.map(|a| a.epoch);
        if self.store.bind(next) || self.epoch != epoch {
            self.epoch = epoch;
            self.filter = Filter::default();
            self.pending = None;
            self.undo = None;
            self.import = None;
            self.import_blocked = false;
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.store.ready()
    }
    pub(super) fn editable(&self, shared: &Shared) -> bool {
        let settled = self
            .store
            .saved()
            .is_some_and(|p| self.import_blocked || p.legacy.is_empty() || p.attempted);
        self.ready()
            && (shared.layout.revision != 0 || settled)
            && self.pending.is_none()
            && self.import.is_none()
            && shared.witness.is_some()
    }
    pub(super) fn order(&self) -> Order {
        self.store.prefs.order
    }
    pub(super) fn custom(&self) -> bool {
        self.order() == Order::Custom && self.filter.kind.is_empty() && self.filter.query.is_empty()
    }
    pub(super) fn can_undo(&self, shared: &Shared) -> bool {
        self.editable(shared)
            && self
                .undo
                .as_ref()
                .is_some_and(|u| u.revision == shared.layout.revision)
    }

    fn rows<'a>(&'a self, shared: &'a Shared) -> &'a [Row] {
        if shared.layout.revision == 0 && !self.store.prefs.legacy.is_empty() {
            &self.store.prefs.legacy
        } else {
            &shared.layout.rows
        }
    }

    pub(super) fn visible(
        &self,
        shared: &Shared,
        library: &Library,
        active: Option<&str>,
    ) -> Vec<Entry> {
        Projection {
            library,
            order: self.order(),
            open: &self.store.prefs.open,
            filter: &self.filter,
            active,
        }
        .visible(self.rows(shared))
    }

    pub(super) async fn wait(&mut self) -> Result<()> {
        let timeout = self.pending.as_ref().map(|p| p.deadline);
        tokio::select! {
            saved = self.store.wait() => {
                if saved.is_err() { self.import = None; self.import_blocked = true; }
                saved
            },
            _ = async { match timeout { Some(t) => tokio::time::sleep_until(t).await, None => std::future::pending().await } } => {
                self.pending = None;
                Err(UNCONFIRMED)
            },
        }
    }

    fn send(
        &mut self,
        source: Witness,
        sent: PlaylistLayout,
        undo: Option<Vec<Row>>,
        expand: Vec<String>,
        engine: &Sender<Command>,
    ) -> Result<()> {
        if !sent.valid() {
            return Err(LIMITS);
        }
        engine
            .try_send(Command::Personal {
                epoch: source.epoch,
                generation: source.generation,
                command: PersonalCommand::SetPlaylistLayout {
                    layout: sent.clone(),
                },
            })
            .map_err(|_| "The playlist layout change was not sent.")?;
        self.pending = Some(Pending {
            source,
            sent,
            undo,
            expand,
            deadline: Instant::now() + PERSONAL_WRITE_TIMEOUT,
        });
        Ok(())
    }

    fn confirm(&mut self, shared: &Shared) -> Result<()> {
        let current = &shared.layout;
        if self
            .undo
            .as_ref()
            .is_some_and(|u| u.revision != current.revision)
        {
            self.undo = None;
        }
        let Some(p) = &self.pending else {
            return Ok(());
        };
        if shared.witness == Some(p.source)
            && current.revision == p.sent.revision
            && Instant::now() < p.deadline
        {
            return Ok(());
        }
        let p = self.pending.take().unwrap();
        if current.revision == p.sent.revision + 1 && current.rows == p.sent.rows {
            if p.sent.revision == 0 {
                self.import_blocked = false;
                self.store.prefs.legacy.clear();
            }
            self.undo = p.undo.map(|rows| PlaylistLayout {
                revision: current.revision,
                rows,
            });
            self.store.prefs.open.extend(p.expand);
            self.store.flush();
            Ok(())
        } else if shared.witness.is_some() && current.revision != p.sent.revision {
            Err(CONFLICT)
        } else {
            Err(UNCONFIRMED)
        }
    }

    pub(super) fn refresh(
        &mut self,
        shared: &Shared,
        library: &Library,
        engine: &Sender<Command>,
    ) -> Result<()> {
        self.confirm(shared)?;
        if !self.ready() || self.import_blocked {
            return Ok(());
        }
        let Some(source) = shared.witness else {
            self.import = None;
            return Ok(());
        };
        let candidate = |rows: &[Row]| PlaylistLayout {
            revision: 0,
            rows: library.existing(rows),
        };
        let prefs = &mut self.store.prefs;
        if shared.layout.revision != 0 {
            self.import = None;
            // An initialized account wins, but a competing layout is not
            // confirmation of a fenced import or an oversized local repair.
            if !prefs.legacy.is_empty() {
                let local = candidate(&prefs.legacy);
                if shared.layout.rows == local.rows || !prefs.attempted && local.valid() {
                    prefs.legacy.clear();
                }
            }
            prefs
                .open
                .retain(|key| folder(&shared.layout.rows, key).is_ok());
            self.store.flush();
            return Ok(());
        }
        if !prefs.legacy.is_empty() && !prefs.attempted {
            let local = candidate(&prefs.legacy);
            if !local.valid() {
                self.import_blocked = true;
                return Err(LIMITS);
            }
            if local.rows.is_empty() {
                self.import_blocked = true;
                return Ok(());
            }
            prefs.attempted = true;
            self.import = Some((source, shared.snapshot));
            self.store.flush();
        }
        if self.store.saved().is_some_and(|p| p.attempted)
            && self.import.take() == Some((source, shared.snapshot))
        {
            let local = candidate(&self.store.prefs.legacy);
            if !local.rows.is_empty() {
                self.send(source, local, None, vec![], engine)?;
            }
        }
        Ok(())
    }

    pub(super) fn edit(
        &mut self,
        shared: &Shared,
        library: &Library,
        edit: Edit,
        engine: &Sender<Command>,
    ) -> Result<()> {
        match edit {
            Edit::Filter { kind, query } => {
                self.filter = Filter {
                    kind,
                    query: query.trim().to_lowercase(),
                };
                return Ok(());
            }
            Edit::Toggle(key) => {
                folder(self.rows(shared), &key)?;
                if !self.store.prefs.open.remove(&key) {
                    self.store.prefs.open.insert(key);
                }
                self.store.flush();
                return Ok(());
            }
            Edit::Sort(order) => {
                self.store.prefs.order = order;
                self.store.flush();
                return Ok(());
            }
            _ => {}
        }
        let Some(source) = shared.witness.filter(|_| self.editable(shared)) else {
            return Err("The account library is offline.");
        };
        let mut next = PlaylistLayout {
            revision: shared.layout.revision,
            rows: library.existing(self.rows(shared)),
        };
        let base = next.rows.clone();
        let valid_base = next.valid();
        let undo = valid_base && !matches!(edit, Edit::Undo);
        let mut expand = vec![];
        let rows = &mut next.rows;
        match edit {
            Edit::Create {
                parent,
                name: value,
            } => {
                let name = name(&value)?.to_owned();
                let (at, depth) = if parent.is_empty() {
                    (0, 0)
                } else {
                    let i = folder(rows, &parent)?;
                    expand.push(parent);
                    (i + 1, rows[i].depth + 1)
                };
                let key = format!("f:{}", uuid::Uuid::new_v4().simple());
                expand.push(key.clone());
                rows.insert(
                    at,
                    Row {
                        key,
                        depth,
                        name: Some(name),
                    },
                );
            }
            Edit::Rename { key, name: value } => {
                let i = folder(rows, &key)?;
                rows[i].name = Some(name(&value)?.to_owned());
            }
            Edit::Dissolve(key) => {
                let i = folder(rows, &key)?;
                let stop = end(rows, i);
                for row in &mut rows[i + 1..stop] {
                    row.depth -= 1;
                }
                rows.remove(i);
                // V1 allowed more than 100 folders. Explicit dissolves may
                // need several local steps before any CAS can be admitted.
                if !valid_base && !next.valid() {
                    self.store.prefs.legacy = next.rows;
                    self.store.prefs.open.remove(&key);
                    self.store.flush();
                    return Ok(());
                }
            }
            Edit::Move { key, target, place } if self.custom() => {
                let original = library.arrange(rows);
                *rows = original.clone();
                move_item(rows, &key, &target, place)?;
                if *rows == original {
                    return Ok(());
                }
                if place == Place::Inside {
                    expand.push(target);
                }
            }
            Edit::Undo if self.can_undo(shared) => {
                *rows = library.existing(&self.undo.as_ref().unwrap().rows);
            }
            _ => return Err(STALE),
        }
        if next.rows != base {
            self.send(source, next, undo.then_some(base), expand, engine)?;
        }
        Ok(())
    }
}
