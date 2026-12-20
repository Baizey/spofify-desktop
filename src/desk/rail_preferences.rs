//! Device-only preferences. Read v1's (account, preorder) until a confirmed
//! snapshot lets us retire it. The personal cache owns the shared rows.
use super::{Order, Result, Row, name};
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
const READ_ERROR: &str = "Couldn’t load playlist preferences on this device.";
const WRITE_ERROR: &str = "Couldn’t save playlist preferences on this device.";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Preferences {
    pub order: Order,
    pub open: HashSet<String>,
    pub legacy: Vec<Row>,
    pub attempted: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Legacy(Vec<LegacyRow>),
    Current(Preferences),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRow {
    key: String,
    depth: usize,
    folder: Option<Folder>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Folder {
    name: String,
    open: bool,
}

#[derive(Default)]
pub(super) struct Store {
    pub prefs: Preferences,
    scope: Option<String>,
    disk: Option<Preferences>,
    job: Option<JoinHandle<Result<Preferences>>>,
    rebind: bool,
}

impl Store {
    pub fn bind(&mut self, next: Option<String>) -> bool {
        if self.scope == next {
            return false;
        }
        self.scope = next;
        self.prefs = Preferences::default();
        self.disk = None;
        // Finish a write to its original account before reading again, even
        // on a rapid switch away and back. Never publish its old result.
        self.rebind = self.job.is_some();
        if !self.rebind {
            self.load();
        }
        true
    }

    fn load(&mut self) {
        if let Some(scope) = self.scope.clone() {
            self.job = Some(spawn_blocking(
                move || match storage::open_default_existing(ROOT) {
                    Ok(root) => read(&root, &scope).map_err(|_| READ_ERROR),
                    Err(Errno::NOENT) => Ok(Preferences::default()),
                    Err(_) => Err(READ_ERROR),
                },
            ));
        }
    }

    pub fn ready(&self) -> bool {
        // If preferences cannot be read, still allow browsing in memory.
        self.disk.is_some() || self.scope.is_some() && self.job.is_none()
    }

    pub fn retired(&self) -> bool {
        self.disk
            .as_ref()
            .is_some_and(|p| p.legacy.is_empty() || p.attempted)
    }

    #[cfg(test)]
    pub(super) fn fixture(prefs: Preferences) -> Self {
        Self {
            disk: Some(prefs.clone()),
            prefs,
            ..Self::default()
        }
    }

    // Coalesce rapid local actions. A server edit is never queued here.
    pub fn flush(&mut self) {
        if self.job.is_some() {
            return;
        }
        let Some(before) = self.disk.as_ref().filter(|p| **p != self.prefs) else {
            return;
        };
        let Some(scope) = self.scope.clone() else {
            return;
        };
        let before = before.clone();
        let prefs = self.prefs.clone();
        self.job = Some(spawn_blocking(move || {
            let root = storage::open_default(ROOT).map_err(|_| WRITE_ERROR)?;
            save(&root, &scope, &before, &prefs)?;
            Ok(prefs)
        }));
    }

    pub async fn wait(&mut self) -> Result<()> {
        let Some(job) = &mut self.job else {
            return std::future::pending().await;
        };
        let result = job.await.unwrap_or(Err(if self.disk.is_some() {
            WRITE_ERROR
        } else {
            READ_ERROR
        }));
        self.job = None;
        if std::mem::take(&mut self.rebind) {
            self.load();
            return Ok(());
        }
        match result {
            Ok(prefs) => {
                if self.disk.is_none() {
                    self.prefs = prefs.clone();
                }
                self.disk = Some(prefs);
                self.flush();
                Ok(())
            }
            Err(message) => {
                // A failed directory sync can follow a successful rename.
                // Re-read once, but never retry a failed write automatically.
                if self.disk.take().is_some() {
                    self.load();
                }
                Err(message)
            }
        }
    }
}

pub(super) fn scope(origin: &str, account: &str) -> String {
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

fn read(root: &OwnedFd, scope: &str) -> io::Result<Preferences> {
    let fd = match fs::openat(root, scope, FILE_FLAGS | OFlags::RDONLY, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(Preferences::default()),
        Err(e) => return Err(e.into()),
    };
    let len = private_len(&fd)?;
    let mut bytes = Vec::new();
    File::from(fd).take(len + 1).read_to_end(&mut bytes)?;
    let (owner, stored): (String, Stored) = serde_json::from_slice(&bytes)?;
    if bytes.len() as u64 != len || owner != scope {
        return Err(Errno::INVAL.into());
    }
    let prefs = match stored {
        Stored::Current(prefs) => prefs,
        Stored::Legacy(rows) => {
            let mut prefs = Preferences::default();
            for row in rows {
                if row.folder.as_ref().is_some_and(|f| f.open) {
                    prefs.open.insert(row.key.clone());
                }
                prefs.legacy.push(Row {
                    key: row.key,
                    depth: row.depth,
                    name: row.folder.map(|f| f.name),
                });
            }
            prefs
        }
    };
    let folder_key = |key: &str| {
        key.strip_prefix("f:")
            .is_some_and(|id| storage::hex_id(id, 32))
    };
    if prefs.open.iter().any(|k| !folder_key(k)) {
        return Err(Errno::INVAL.into());
    }
    // Legacy storage can include stale IDs and more than 100 folders. The
    // shared limits are checked after intersecting with the complete account.
    let mut seen = HashSet::new();
    let mut next_depth = 0;
    for row in &prefs.legacy {
        let valid = match &row.name {
            Some(n) => folder_key(&row.key) && name(n) == Ok(n.as_str()),
            None => row
                .key
                .strip_prefix("p:")
                .is_some_and(crate::personal::id_ok),
        };
        if !valid || row.depth > 32 || row.depth > next_depth || !seen.insert(&row.key) {
            return Err(Errno::INVAL.into());
        }
        next_depth = row.depth + usize::from(row.name.is_some());
    }
    Ok(prefs)
}

fn save(root: &OwnedFd, scope: &str, before: &Preferences, prefs: &Preferences) -> Result<()> {
    fs::flock(root, FlockOperation::NonBlockingLockExclusive).map_err(|_| WRITE_ERROR)?;
    if read(root, scope).map_err(|_| READ_ERROR)? != *before {
        return Err("The playlist preferences changed in another window.");
    }
    let bytes = serde_json::to_vec(&(scope, prefs)).map_err(|_| WRITE_ERROR)?;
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
    fs::fsync(root).map_err(|_| "Playlist preferences may not survive a restart.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_expansion_and_account_sort_survive_reopen_and_stale_windows_cannot_overwrite() {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let owner = scope("https://one.invalid", "a");
        let key = "f:0123456789abcdef0123456789abcdef";
        let legacy = serde_json::json!([owner,[{"key":key,"depth":0,"folder":{"name":"Mix","open":true}},
            {"key":"p:missing","depth":1,"folder":null}]]);
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path.join(&owner))
            .unwrap();
        serde_json::to_writer(file, &legacy).unwrap();
        let dir = storage::open_private(&path).unwrap();
        let before = read(&dir, &owner).unwrap();
        assert!(before.open.contains(key));
        assert_eq!(before.legacy.len(), 2);
        assert_eq!(before.order, Order::Custom);
        let mut prefs = before.clone();
        prefs.order = Order::Recent;
        prefs.legacy.clear();
        save(&dir, &owner, &before, &prefs).unwrap();
        drop(dir);
        let dir = storage::open_private(&path).unwrap();
        assert_eq!(read(&dir, &owner).unwrap(), prefs);
        assert_eq!(
            read(&dir, &scope("https://two.invalid", "a")).unwrap(),
            Preferences::default()
        );
        assert_eq!(
            read(&dir, &scope("https://one.invalid", "b")).unwrap(),
            Preferences::default()
        );
        assert!(save(&dir, &owner, &before, &before).is_err());
        std::fs::remove_dir_all(path).unwrap();
    }
}
