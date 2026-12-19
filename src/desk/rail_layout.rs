//! Local playlist organization. The account list supplies identity and availability,
//! never evidence that a playlist missing from this projection has been deleted.
//! Keys distinguish opaque server IDs (p:) from device-only folders (f:).
//! Inside and Root append; before and after operate on whole subtrees.
use super::Access;
use crate::storage::{self, FILE_FLAGS, PRIVATE_FILE};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read, Write},
};
use tokio::task::{JoinHandle, spawn_blocking};

const ROOT: &str = "spofify-rail-v1";
const MAX_BYTES: u64 = 8 * 1024 * 1024;
// Bound the expansion of full ancestor paths in the destination menu.
const MAX_DEPTH: usize = 32;
const STALE: &str = "That playlist or folder is no longer available.";
const INVALID_MOVE: &str = "Choose a destination outside this folder.";
const READ_ERROR: &str = "Couldn’t load playlist folders on this device.";
const WRITE_ERROR: &str = "Couldn’t save the playlist layout on this device.";

type Result<T> = std::result::Result<T, &'static str>;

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
            _ => Self::Move {
                key,
                place: match op {
                    "before" => Place::Before,
                    "after" => Place::After,
                    "inside" => Place::Inside,
                    "root" => Place::Root,
                    "move-to" if value.is_empty() => Place::Root,
                    "move-to" => Place::Inside,
                    _ => return None,
                },
                target: value,
            },
        })
    }
}

#[derive(Default)]
pub(super) struct Entry {
    pub key: String,
    pub id: String, // Playlist ID, empty for folders.
    pub name: String,
    pub depth: usize,
    pub count: usize,
    pub open: bool,
    pub selected: bool,
}

pub(super) struct Folder {
    pub key: String,
    pub title: String,
    pub path: String, // Ancestor keys including this folder, each followed by '/'.
}

// Preorder makes each subtree a contiguous range, including collapsed and
// temporarily unavailable children. No parent pointers or recursive disk input.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    key: String,
    depth: usize,
    folder: Option<FolderData>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderData {
    name: String,
    open: bool,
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

fn playlist_id(key: &str) -> Option<&str> {
    key.strip_prefix("p:")
        .filter(|id| crate::personal::id_ok(id))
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

fn folder<'a>(rows: &'a mut [Row], key: &str) -> Result<&'a mut FolderData> {
    let i = index(rows, key)?;
    rows[i].folder.as_mut().ok_or(STALE)
}

// Freeze the current canonical order only when the user actually reorders
// items. Otherwise new playlists follow the server order after arranged rows.
fn move_item(
    rows: &mut Vec<Row>,
    ids: &[String],
    key: &str,
    target: &str,
    place: Place,
) -> Result<()> {
    let available = |key: &str| {
        key.starts_with("f:") || playlist_id(key).is_some_and(|id| ids.iter().any(|v| v == id))
    };
    if !available(key) || (place != Place::Root && !available(target)) {
        return Err(STALE);
    }
    let original_len = rows.len();
    let mut known: HashSet<_> = rows.iter().map(|r| r.key.clone()).collect();
    for id in ids {
        if !crate::personal::id_ok(id) {
            return Err(STALE);
        }
        let key = format!("p:{id}");
        if known.insert(key.clone()) {
            rows.push(Row {
                key,
                depth: 0,
                folder: None,
            });
        }
    }
    let start = index(rows, key)?;
    let stop = end(rows, start);
    let (mut at, depth) = if place == Place::Root {
        (rows.len(), 0)
    } else {
        let i = index(rows, target)?;
        if (start..stop).contains(&i) {
            return Err(INVALID_MOVE);
        }
        let row = &rows[i];
        match place {
            Place::Before => (i, row.depth),
            Place::After => (end(rows, i), row.depth),
            Place::Inside if row.folder.is_some() => (end(rows, i), row.depth + 1),
            _ => return Err(STALE),
        }
    };
    if at >= stop {
        at -= stop - start;
    }
    let old_depth = rows[start].depth;
    if at == start && old_depth == depth {
        rows.truncate(original_len);
        return Ok(());
    }
    let mut moving: Vec<_> = rows.drain(start..stop).collect();
    for row in &mut moving {
        row.depth = row.depth - old_depth + depth;
    }
    rows.splice(at..at, moving);
    Ok(())
}

#[derive(Default)]
pub(super) struct Layout {
    scope: Option<String>,
    rows: Vec<Row>,
    undo: Option<Vec<Row>>,
    loaded: bool,
    job: Option<JoinHandle<Result<Vec<Row>>>>,
    rebind: bool,
}

impl Layout {
    pub(super) fn bind(&mut self, access: Option<&Access>) {
        let next = access
            .and_then(|a| a.api.authenticated_account(&a.session).ok())
            .map(|(origin, account)| scope(origin, account));
        if self.scope == next {
            return;
        }
        self.scope = next;
        self.rows.clear();
        self.undo = None;
        self.loaded = false;
        // Finish an admitted write to its original account before reading again,
        // even on a rapid switch away and back. Never publish its old result.
        self.rebind = self.job.is_some();
        if !self.rebind {
            self.load();
        }
    }

    fn load(&mut self) {
        if let Some(scope) = self.scope.clone() {
            self.job = Some(spawn_blocking(
                move || match storage::open_default_existing(ROOT) {
                    Ok(root) => read(&root, &scope).map_err(|_| READ_ERROR),
                    Err(Errno::NOENT) => Ok(Vec::new()),
                    Err(_) => Err(READ_ERROR),
                },
            ));
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.loaded && self.job.is_none()
    }

    pub(super) fn can_undo(&self) -> bool {
        self.ready() && self.undo.is_some()
    }

    pub(super) async fn wait(&mut self) -> Result<()> {
        let Some(job) = &mut self.job else {
            return std::future::pending().await;
        };
        let result = job
            .await
            .unwrap_or(Err(if self.loaded { WRITE_ERROR } else { READ_ERROR }));
        self.job = None;
        if std::mem::take(&mut self.rebind) {
            self.load();
            return Ok(());
        }
        match result {
            Ok(rows) => {
                self.rows = rows;
                self.loaded = true;
                Ok(())
            }
            Err(message) => {
                // A failed directory sync can follow a successful rename. Read
                // back the actual state instead of assuming a rollback.
                if self.loaded {
                    self.loaded = false;
                    self.rows.clear();
                    self.undo = None;
                    self.load();
                }
                Err(message)
            }
        }
    }

    pub(super) fn edit(&mut self, ids: &[String], edit: Edit) -> Result<()> {
        let Some(scope) = self.scope.clone().filter(|_| self.ready()) else {
            return Err("Playlist folders aren’t ready.");
        };
        let before = self.rows.clone();
        self.apply(ids, edit)?;
        if before != self.rows {
            let rows = self.rows.clone();
            self.job = Some(spawn_blocking(move || {
                let root = storage::open_default(ROOT).map_err(|_| WRITE_ERROR)?;
                save(&root, &scope, &before, &rows)?;
                Ok(rows)
            }));
        }
        Ok(())
    }

    fn apply(&mut self, ids: &[String], edit: Edit) -> Result<()> {
        let mut rows = self.rows.clone();
        match edit {
            Edit::Create {
                parent,
                name: value,
            } => {
                let name = name(&value)?.to_owned();
                let (at, depth) = if parent.is_empty() {
                    (0, 0)
                } else {
                    let i = index(&rows, &parent)?;
                    rows[i].folder.as_mut().ok_or(STALE)?.open = true;
                    (i + 1, rows[i].depth + 1)
                };
                rows.insert(
                    at,
                    Row {
                        key: format!("f:{}", uuid::Uuid::new_v4().simple()),
                        depth,
                        folder: Some(FolderData { name, open: true }),
                    },
                );
            }
            Edit::Rename { key, name: value } => {
                folder(&mut rows, &key)?.name = name(&value)?.to_owned()
            }
            Edit::Dissolve(key) => {
                let i = index(&rows, &key)?;
                if rows[i].folder.is_none() {
                    return Err(STALE);
                }
                let stop = end(&rows, i);
                for row in &mut rows[i + 1..stop] {
                    row.depth -= 1;
                }
                rows.remove(i);
            }
            Edit::Move { key, target, place } => move_item(&mut rows, ids, &key, &target, place)?,
            Edit::Toggle(key) => {
                let item = folder(&mut self.rows, &key)?;
                item.open = !item.open;
                // Browsing folders shouldn't consume or revert the last edit.
                if let Some(undo) = &mut self.undo
                    && let Ok(old) = folder(undo, &key)
                {
                    old.open = item.open;
                }
                return Ok(());
            }
            Edit::Undo => {
                self.rows = self.undo.take().ok_or("There’s no change to undo.")?;
                return Ok(());
            }
        }
        if rows.iter().any(|row| row.depth > MAX_DEPTH) {
            return Err("Choose a folder closer to the top level.");
        }
        if rows != self.rows {
            self.undo = Some(std::mem::replace(&mut self.rows, rows));
        }
        Ok(())
    }

    pub(super) fn visible(&self, ids: &[String], active: Option<&str>) -> Vec<Entry> {
        let mut remaining: HashSet<_> = ids.iter().map(String::as_str).collect();
        let mut entries: Vec<Entry> = Vec::new();
        let mut ancestors: Vec<usize> = Vec::new();
        let playlist = |id: &str, depth| Entry {
            key: format!("p:{id}"),
            id: id.into(),
            depth,
            selected: Some(id) == active,
            ..Entry::default()
        };
        for row in &self.rows {
            ancestors.truncate(row.depth);
            let show = ancestors.last().is_none_or(|&i| entries[i].open);
            if let Some(folder) = &row.folder {
                if show {
                    ancestors.push(entries.len());
                    entries.push(Entry {
                        key: row.key.clone(),
                        name: folder.name.clone(),
                        depth: row.depth,
                        open: folder.open,
                        ..Entry::default()
                    });
                }
            } else if let Some(id) = playlist_id(&row.key)
                && remaining.remove(id)
            {
                for &i in &ancestors {
                    entries[i].count += 1;
                    entries[i].selected |= active == Some(id);
                }
                if show {
                    entries.push(playlist(id, row.depth));
                }
            }
        }
        for id in ids {
            if remaining.remove(id.as_str()) {
                entries.push(playlist(id, 0));
            }
        }
        entries
    }

    pub(super) fn folders(&self) -> Vec<Folder> {
        let mut choices = Vec::new();
        let mut names = Vec::new();
        let mut keys = Vec::new();
        for row in &self.rows {
            if let Some(folder) = &row.folder {
                names.truncate(row.depth);
                names.push(folder.name.as_str());
                keys.truncate(row.depth);
                keys.push(row.key.as_str());
                choices.push(Folder {
                    key: row.key.clone(),
                    title: names.join(" / "),
                    path: format!("{}/", keys.join("/")),
                });
            }
        }
        choices
    }
}

fn scope(origin: &str, account: &str) -> String {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(b"spofify-rail-v1\0");
    for field in [origin, account] {
        hash.update(&(field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    storage::hex(hash.finish().as_ref())
}

fn private_len(fd: &OwnedFd) -> io::Result<u64> {
    let s = fs::fstat(fd)?;
    if FileType::from_raw_mode(s.st_mode) != FileType::RegularFile
        || s.st_uid != geteuid().as_raw()
        || s.st_nlink > 1
        || s.st_mode & 0o7777 != 0o600
        || s.st_size as u64 > MAX_BYTES
    {
        return Err(Errno::PERM.into());
    }
    Ok(s.st_size as u64)
}

fn read(root: &OwnedFd, scope: &str) -> io::Result<Vec<Row>> {
    let fd = match fs::openat(root, scope, FILE_FLAGS | OFlags::RDONLY, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let len = private_len(&fd)?;
    let mut bytes = Vec::new();
    File::from(fd).take(len + 1).read_to_end(&mut bytes)?;
    let (owner, rows): (String, Vec<Row>) = serde_json::from_slice(&bytes)?;
    if bytes.len() as u64 != len || owner != scope {
        return Err(Errno::INVAL.into());
    }
    let mut seen = HashSet::new();
    let mut next_depth = 0;
    for row in &rows {
        let valid = match &row.folder {
            Some(f) => {
                row.key
                    .strip_prefix("f:")
                    .is_some_and(|id| storage::hex_id(id, 32))
                    && name(&f.name) == Ok(f.name.as_str())
            }
            None => playlist_id(&row.key).is_some(),
        };
        if !valid || row.depth > MAX_DEPTH || row.depth > next_depth || !seen.insert(&row.key) {
            return Err(Errno::INVAL.into());
        }
        next_depth = row.depth + usize::from(row.folder.is_some());
    }
    Ok(rows)
}

fn save(root: &OwnedFd, scope: &str, before: &[Row], rows: &[Row]) -> Result<()> {
    fs::flock(root, FlockOperation::NonBlockingLockExclusive).map_err(|_| WRITE_ERROR)?;
    if read(root, scope).map_err(|_| READ_ERROR)? != before {
        return Err("The playlist layout changed in another window.");
    }
    let bytes = serde_json::to_vec(&(scope, rows)).map_err(|_| WRITE_ERROR)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(WRITE_ERROR);
    }
    let stage = format!(".{}", uuid::Uuid::new_v4());
    let fd = fs::openat(
        root,
        stage.as_str(),
        FILE_FLAGS | OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
        PRIVATE_FILE,
    )
    .map_err(|_| WRITE_ERROR)?;
    let publish = || -> io::Result<()> {
        private_len(&fd)?;
        let mut file = File::from(fd);
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::renameat(root, stage.as_str(), root, scope)?;
        Ok(())
    };
    if publish().is_err() {
        let _ = fs::unlinkat(root, stage.as_str(), AtFlags::empty());
        return Err(WRITE_ERROR);
    }
    fs::fsync(root).map_err(|_| "Playlist changes may not survive a restart.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create(layout: &mut Layout, parent: &str, name: &str) -> String {
        layout
            .apply(
                &[],
                Edit::Create {
                    parent: parent.into(),
                    name: name.into(),
                },
            )
            .unwrap();
        layout
            .folders()
            .into_iter()
            .find(|f| f.title.ends_with(name))
            .unwrap()
            .key
    }

    fn place(key: &str, target: &str, place: Place) -> Edit {
        let local = |key: &str| {
            if key.is_empty() || key.starts_with("f:") {
                key.to_owned()
            } else {
                format!("p:{key}")
            }
        };
        Edit::Move {
            key: local(key),
            target: local(target),
            place,
        }
    }

    #[test]
    fn private_reopen_preserves_collapsed_descendants_across_partial_lists() {
        use std::os::unix::fs::DirBuilderExt;
        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let owner = scope("https://one.invalid", "a");
        let mut layout = Layout::default();
        let archive = create(&mut layout, "", "Archive");
        let year = create(&mut layout, &archive, "2025");
        let ids = ["a".into(), "b".into()];
        layout
            .apply(&ids, place("b", &year, Place::Inside))
            .unwrap();
        layout.apply(&[], Edit::Toggle(archive.clone())).unwrap();
        save(
            &storage::open_private(&path).unwrap(),
            &owner,
            &[],
            &layout.rows,
        )
        .unwrap();
        let dir = storage::open_private(&path).unwrap();
        assert!(
            read(&dir, &scope("https://two.invalid", "a"))
                .unwrap()
                .is_empty()
        );
        assert!(
            read(&dir, &scope("https://one.invalid", "b"))
                .unwrap()
                .is_empty()
        );
        // A second browser with an older snapshot cannot overwrite the edit.
        assert!(save(&dir, &owner, &[], &[]).is_err());
        let mut restored = Layout {
            rows: read(&dir, &owner).unwrap(),
            ..Layout::default()
        };
        std::fs::remove_dir_all(path).unwrap();
        let folders = restored.folders();
        assert_eq!(folders[1].title, "Archive / 2025");
        assert_eq!(folders[1].path, format!("{archive}/{year}/"));
        let entries = restored.visible(&[], None);
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].open);
        let entries = restored.visible(&ids, Some("b"));
        assert!(entries[0].selected);
        assert_eq!(entries[0].count, 1);
        assert_eq!(entries[1].id, "a");
        restored.apply(&[], Edit::Dissolve(archive)).unwrap();
        let entries = restored.visible(&["new".into(), "b".into(), "a".into()], None);
        assert_eq!(entries[0].key, year);
        assert_eq!(entries[1].depth, 1);
        assert_eq!(entries[1].id, "b");
        assert_eq!(entries[2].id, "a");
        assert_eq!(entries[3].id, "new");
    }

    #[test]
    fn moves_use_subtree_boundaries_and_reject_cycles_without_consuming_undo() {
        let mut layout = Layout::default();
        let parent = create(&mut layout, "", "Parent");
        let child = create(&mut layout, &parent, "Child");
        let ids = ["a".into(), "b".into()];
        layout
            .apply(&ids, place("a", &child, Place::Inside))
            .unwrap();
        layout.apply(&ids, place("b", "a", Place::Before)).unwrap();
        assert_eq!(layout.visible(&ids, None)[2].id, "b");
        assert!(
            layout
                .apply(&ids, place(&parent, &child, Place::Inside))
                .is_err()
        );
        assert!(
            layout
                .apply(&ids, place(&child, "b", Place::After))
                .is_err()
        );
        layout.apply(&ids, Edit::Undo).unwrap();
        assert_eq!(layout.visible(&ids, None)[2].id, "a");
        layout
            .apply(&ids, place(&child, "b", Place::After))
            .unwrap();
        let entries = layout.visible(&ids, None);
        assert_eq!(entries[1].id, "b");
        assert_eq!(entries[2].key, child);
        assert_eq!(entries[3].depth, 1);
        layout.apply(&ids, place("a", "", Place::Root)).unwrap();
        assert_eq!(layout.visible(&ids, None)[3].depth, 0);
    }
}
