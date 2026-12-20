//! Private offline pin intent and its last successfully published membership.
//! Neither a pin nor its tombstone owns audio.

use std::{
    collections::HashSet,
    fs::File,
    io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Write},
    mem::MaybeUninit,
    time::UNIX_EPOCH,
};

use ring::{
    digest::{Context, SHA256},
    rand::{SecureRandom, SystemRandom},
};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, RawDir, Stat},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Deserializer, Serialize};

use crate::{
    api::{ApiError, library::PlaylistKind},
    collections::{Kind, pin_key},
    desk::Access,
    storage::{self, DIR_FLAGS, FILE_FLAGS, PRIVATE_FILE, hex, hex_digest, hex_id},
};

/// Serializes the final publication check and rename with external epoch/network changes.
pub(crate) static PUBLICATION_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

const ROOT: &str = "spofify-playlist-pins-v2";
const STAGE: &str = ".partial";
const VERSION: u8 = 1;
const REMOVAL_GRACE_MS: u64 = 10 * 60 * 1_000;

const fn error(message: &'static str) -> ApiError {
    ApiError {
        message,
        expired: false,
        status: 0,
    }
}
const STORAGE: ApiError = error("Unable to access saved collections on this device.");
const DAMAGED: ApiError = error("The saved collection data is invalid.");
const INVALID: ApiError = error("The collection contains invalid information.");
const NO_SPACE: ApiError = error("Not enough space on this device to update saved collections.");
const WRONG_SCOPE: ApiError =
    error("These saved collections belong to a different account or server.");
const NOT_DURABLE: ApiError = error("The change was applied, but could not be confirmed on disk.");
const NOT_DURABLE_NO_SPACE: ApiError =
    error("The change was applied, but there was not enough space to confirm it on disk.");
pub(crate) const CHANGED: ApiError = error("The saved collection changed.");
const UNDO_UNAVAILABLE: ApiError = error("This removal can no longer be undone.");

fn unix_ms() -> Result<u64, ApiError> {
    let elapsed = UNIX_EPOCH.elapsed().map_err(|_| STORAGE)?;
    u64::try_from(elapsed.as_millis()).map_err(|_| STORAGE)
}

/// Absolute Unix milliseconds, shared by pins and standalone saved collections.
pub(crate) fn undo_deadline() -> Result<u64, ApiError> {
    unix_ms()?.checked_add(REMOVAL_GRACE_MS).ok_or(STORAGE)
}

pub(crate) fn before_deadline(deadline: u64) -> bool {
    unix_ms().is_ok_and(|now| now < deadline)
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Membership {
    pub(crate) title: String,
    pub(crate) tracks: Vec<String>,
    /// Required for playlists and absent for albums and artists. Never infer
    /// playlist occurrence identities from track IDs or positions.
    #[serde(
        default,
        deserialize_with = "deserialize_provenance",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) provenance: Option<Provenance>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Provenance {
    pub(crate) revision: u64,
    /// Exact manifest identity in the same order as `Membership::tracks`.
    pub(crate) occurrence_ids: Vec<String>,
}

fn deserialize_provenance<'de, D: Deserializer<'de>>(
    value: D,
) -> Result<Option<Provenance>, D::Error> {
    Provenance::deserialize(value).map(Some)
}

pub(crate) fn fingerprint(membership: &Membership) -> [u8; 32] {
    let mut digest = Context::new(&SHA256);
    if let Some(provenance) = &membership.provenance {
        digest.update(b"spofify-pin-provenance\0");
        digest.update(&provenance.revision.to_be_bytes());
        digest.update(&(provenance.occurrence_ids.len() as u64).to_be_bytes());
        for id in &provenance.occurrence_ids {
            digest.update(&(id.len() as u64).to_be_bytes());
            digest.update(id.as_bytes());
        }
    }
    for field in std::iter::once(&membership.title).chain(&membership.tracks) {
        digest.update(&(field.len() as u64).to_be_bytes());
        digest.update(field.as_bytes());
    }
    digest.finish().as_ref().try_into().expect("SHA-256 length")
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) target: Target,
    pub(crate) key: String,
    pub(crate) token: String,
    pub(crate) wanted: bool,
    /// A removed intent retains its exact membership (or lack of one) until this instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) undo_until: Option<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(crate) committed: Option<Membership>,
}

impl Record {
    pub(crate) fn undoable(&self) -> bool {
        !self.wanted && self.undo_until.is_some_and(before_deadline)
    }

    // Readers need not wait for the worker to compact an expired record on disk.
    // Keep the deadline so the scheduler still sees that cleanup is due.
    fn visible(mut self) -> Self {
        if !self.wanted && !self.undoable() {
            self.committed = None;
        }
        self
    }

    fn rotate_token(&mut self) -> Result<(), ApiError> {
        loop {
            let token = new_token()?;
            if token != self.token {
                self.token = token;
                return Ok(());
            }
        }
    }
}

pub(crate) enum Change {
    Save,
    Remove(Option<String>),
    Undo(String),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DiskRecord {
    version: u8,
    scope: String,
    record: Record,
}

#[derive(Clone)]
pub(crate) struct Store {
    scope: String,
    #[cfg(test)]
    fixture: Option<std::sync::Arc<OwnedFd>>,
}

impl Store {
    /// Bind to an authenticated account without creating or reading a data directory.
    pub(crate) fn open_default(access: &Access) -> Result<Self, ApiError> {
        Ok(Self {
            scope: scope(access)?,
            #[cfg(test)]
            fixture: None,
        })
    }

    /// Use only the explicit fixture path; never resolve XDG or HOME in a fixture.
    #[cfg(test)]
    pub(crate) fn open(path: &std::path::Path, access: &Access) -> Result<Self, ApiError> {
        let mut store = Self::open_default(access)?;
        store.fixture = Some(std::sync::Arc::new(storage_result(storage::open_private(
            path,
        ))?));
        store.check_scope(access)?;
        Ok(store)
    }

    #[cfg(test)]
    fn list(&self, access: &Access) -> Result<Vec<Record>, ApiError> {
        let (records, unreadable) = self.scan(access)?;
        if !unreadable.is_empty() {
            return Err(DAMAGED);
        }
        Ok(records)
    }

    /// Return valid records and the exact keys of unreadable records.
    /// Each record is independently atomic, without taking the mutation lock.
    pub(crate) fn scan(&self, access: &Access) -> Result<(Vec<Record>, Vec<String>), ApiError> {
        self.check_scope(access)?;
        let mut records = Vec::new();
        let mut unreadable = Vec::new();
        if let Some(dir) = self.scope_dir(false)? {
            let mut buffer = [MaybeUninit::uninit(); 4096];
            let mut entries = RawDir::new(&dir, &mut buffer);
            while let Some(entry) = entries.next() {
                let entry = storage_result(entry)?;
                let name = entry.file_name().to_str().map_err(|_| DAMAGED)?;
                if matches!(name, "." | ".." | STAGE) {
                    continue;
                }
                let key = name
                    .strip_suffix(".json")
                    .filter(|key| hex_digest(key))
                    .ok_or(DAMAGED)?;
                match self.read(&dir, access, name, key) {
                    Ok(Some(record)) => records.push(record.visible()),
                    _ => {
                        // Do not turn a revoked session into per-record corruption.
                        self.check_scope(access)?;
                        unreadable.push(key.to_owned());
                    }
                }
            }
        }
        unreadable.sort_unstable();
        unreadable.dedup();
        records.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        // Some filesystems can revisit a name replaced during a directory scan.
        records.dedup_by(|a, b| a.key == b.key);
        records.retain(|record| unreadable.binary_search(&record.key).is_err());
        self.check_scope(access)?;
        Ok((records, unreadable))
    }

    /// Look up one exact pin key without scanning other memberships.
    pub(crate) fn get(&self, access: &Access, key: &str) -> Result<Option<Record>, ApiError> {
        self.check_scope(access)?;
        // A malformed Saved route key cannot name a local record.
        if !hex_digest(key) {
            return Ok(None);
        }
        let name = record_name(key)?;
        let record = match self.scope_dir(false)? {
            Some(dir) => self.read(&dir, access, &name, key)?,
            None => None,
        };
        self.check_scope(access)?;
        Ok(record.map(Record::visible))
    }

    #[cfg(test)]
    pub(crate) fn set(
        &self,
        access: &Access,
        target: Target,
        wanted: bool,
        live: impl Fn() -> Result<(), ApiError>,
    ) -> Result<Record, ApiError> {
        let change = if wanted {
            Change::Save
        } else {
            let key = pin_key(access, target.kind, &target.id)?;
            Change::Remove(self.get(access, &key)?.map(|record| record.token))
        };
        self.change(access, &target, change, live)
    }

    pub(crate) fn change(
        &self,
        access: &Access,
        target: &Target,
        change: Change,
        live: impl Fn() -> Result<(), ApiError>,
    ) -> Result<Record, ApiError> {
        self.check_scope(access)?;
        live()?;
        if !valid_target(target) {
            return Err(INVALID);
        }
        let key = pin_key(access, target.kind, &target.id)?;
        let name = record_name(&key)?;
        let dir = self
            .scope_dir(!matches!(change, Change::Undo(_)))?
            .ok_or(UNDO_UNAVAILABLE)?;
        lock(&dir)?;
        self.check_scope(access)?;
        live()?;
        let current = self.read(&dir, access, &name, &key)?;
        // Check the identity as well as its hash. Both playlist kinds share a domain.
        if current.as_ref().is_some_and(|r| {
            r.target.id != target.id || r.target.kind.domain() != target.kind.domain()
        }) {
            return Err(DAMAGED);
        }
        let wanted = matches!(change, Change::Save);
        // A Save queued before the initial scan or before removal is not an
        // Undo. Check the live record under flock, including the other playlist
        // kind sharing this key. Recheck at rename in case the clock moved back.
        let prior_deadline = current.as_ref().and_then(|record| record.undo_until);
        let check_admission = || {
            if wanted
                && let Some(deadline) = prior_deadline
                && unix_ms()? < deadline
            {
                return Err(CHANGED);
            }
            Ok(())
        };
        check_admission()?;
        let record = match (change, current) {
            (Change::Undo(token), current) => {
                let mut record = current
                    .filter(|r| r.token == token && r.target.kind == target.kind && r.undoable())
                    .ok_or(UNDO_UNAVAILABLE)?;
                let deadline = record.undo_until.take().ok_or(UNDO_UNAVAILABLE)?;
                record.wanted = true;
                record.rotate_token()?;
                return self.commit(&dir, access, &name, record, || {
                    live()?;
                    // Serializing the retained membership can outlast the undo window.
                    before_deadline(deadline)
                        .then_some(())
                        .ok_or(UNDO_UNAVAILABLE)
                });
            }
            (Change::Remove(expected), Some(mut record)) => {
                if expected.as_ref() != Some(&record.token) || record.target.kind != target.kind {
                    return Err(CHANGED);
                }
                if !record.wanted {
                    // Repeated removal never extends the original grace period.
                    live()?;
                    self.check_scope(access)?;
                    return Ok(record.visible());
                }
                record.wanted = false;
                record.undo_until = Some(undo_deadline()?);
                record.rotate_token()?;
                record
            }
            (Change::Remove(Some(_)), None) => return Err(CHANGED),
            (Change::Save, Some(record)) if record.wanted && record.target.kind == target.kind => {
                live()?;
                self.check_scope(access)?;
                return Ok(record);
            }
            // A new admission is not an undo. Removing a missing pin produces only
            // a non-reversible tombstone, never a new pending intent.
            _ => Record {
                target: target.clone(),
                key,
                token: new_token()?,
                wanted,
                undo_until: None,
                committed: None,
            },
        };
        self.commit(&dir, access, &name, record, || {
            live()?;
            check_admission()
        })
    }

    /// Compact only the observed removal. A different writer may already have
    /// restored or replaced it; return the live record to reconcile the worker.
    pub(crate) fn expire(
        &self,
        access: &Access,
        key: &str,
        token: &str,
        live: impl Fn() -> Result<(), ApiError>,
    ) -> Result<Option<Record>, ApiError> {
        self.check_scope(access)?;
        live()?;
        let name = record_name(key)?;
        let Some(dir) = self.scope_dir(false)? else {
            return Ok(None);
        };
        lock(&dir)?;
        self.check_scope(access)?;
        live()?;
        let current = self.read(&dir, access, &name, key)?;
        self.check_scope(access)?;
        live()?;
        let Some(mut current) = current else {
            return Ok(None);
        };
        let Some(deadline) = current.undo_until.filter(|_| current.token == token) else {
            return Ok(Some(current.visible()));
        };
        if unix_ms()? < deadline {
            return Ok(Some(current));
        }
        current.undo_until = None;
        current.committed = None;
        current.rotate_token()?;
        self.commit(&dir, access, &name, current, || {
            live()?;
            (unix_ms()? >= deadline).then_some(()).ok_or(CHANGED)
        })
        .map(Some)
    }

    pub(crate) fn publish(
        &self,
        access: &Access,
        record: &Record,
        expected_committed: Option<[u8; 32]>,
        membership: Membership,
        live: impl Fn() -> Result<(), ApiError>,
    ) -> Result<Option<String>, ApiError> {
        self.check_scope(access)?;
        if !record.wanted {
            return Ok(None);
        }
        if !valid_target(&record.target)
            || !hex_id(&record.token, 32)
            || pin_key(access, record.target.kind, &record.target.id)? != record.key
        {
            return Err(INVALID);
        }
        let name = record_name(&record.key)?;
        let Some(dir) = self.scope_dir(false)? else {
            self.check_scope(access)?;
            return Ok(None);
        };
        lock(&dir)?;
        self.check_scope(access)?;
        let current = self.read(&dir, access, &name, &record.key)?;
        self.check_scope(access)?;
        let Some(mut current) = current.filter(|current| {
            current.wanted
                && current.token == record.token
                && current.target.id == record.target.id
                && current.target.kind == record.target.kind
                // Workers for the same intent must also share the captured basis.
                && current.committed.as_ref().map(fingerprint) == expected_committed
        }) else {
            return Ok(None);
        };
        if !valid_membership(&membership, current.target.kind) {
            return Err(INVALID);
        }
        // Advance the CAS even if the refreshed membership has identical content.
        current.rotate_token()?;
        current.committed = Some(membership);
        let published = self.commit(&dir, access, &name, current, live)?;
        Ok(Some(published.token))
    }

    fn check_scope(&self, access: &Access) -> Result<(), ApiError> {
        if scope(access)? != self.scope {
            return Err(WRONG_SCOPE);
        }
        Ok(())
    }

    fn scope_dir(&self, create: bool) -> Result<Option<OwnedFd>, ApiError> {
        #[cfg(test)]
        if let Some(root) = &self.fixture {
            storage_result(storage::private_dir(root))?;
            return open_scope(root, &self.scope, create);
        }
        let root = match if create {
            storage::open_default(ROOT)
        } else {
            storage::open_default_existing(ROOT)
        } {
            Ok(root) => root,
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(err) => return Err(storage_error(err)),
        };
        if create {
            // The root may also have been created by this operation. Persist
            // that directory entry in the data base before publishing records.
            let base = storage_result(fs::openat(&root, "..", DIR_FLAGS, Mode::empty()))?;
            storage_result(fs::fsync(&base))?;
        }
        open_scope(&root, &self.scope, create)
    }

    fn read(
        &self,
        dir: &OwnedFd,
        access: &Access,
        name: &str,
        key: &str,
    ) -> Result<Option<Record>, ApiError> {
        let fd = match fs::openat(dir, name, FILE_FLAGS | OFlags::RDONLY, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => return Err(DAMAGED),
            Err(err) => return Err(storage_error(err)),
        };
        let len = private_len(&storage_result(fs::fstat(&fd))?)?;
        // Bound parsing by the opened inode's measured length, not a product
        // quota. Avoid reading an entire encoded membership into a second buffer.
        let mut file = BufReader::new(File::from(fd));
        let mut bounded = (&mut file).take(len);
        let disk: DiskRecord = serde_json::from_reader(&mut bounded)
            .map_err(|err| err.io_error_kind().map_or(DAMAGED, io_error))?;
        if bounded.limit() != 0
            || !file
                .fill_buf()
                .map_err(|err| io_error(err.kind()))?
                .is_empty()
        {
            return Err(DAMAGED);
        }
        let record = disk.record;
        if disk.version != VERSION
            || disk.scope != self.scope
            || record.key != key
            || !hex_id(&record.token, 32)
            || !valid_target(&record.target)
            || (record.wanted && record.undo_until.is_some())
            || (!record.wanted && record.undo_until.is_none() && record.committed.is_some())
            || record
                .committed
                .as_ref()
                .is_some_and(|m| !valid_membership(m, record.target.kind))
            || pin_key(access, record.target.kind, &record.target.id)? != key
        {
            return Err(DAMAGED);
        }
        Ok(Some(record))
    }

    /// Called under this account directory's exclusive flock, only for local I/O.
    fn commit(
        &self,
        dir: &OwnedFd,
        access: &Access,
        name: &str,
        record: Record,
        live: impl Fn() -> Result<(), ApiError>,
    ) -> Result<Record, ApiError> {
        self.check_scope(access)?;
        match fs::statat(dir, STAGE, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                // An interrupted writer may leave its private stage behind.
                private_len(&stat)?;
                storage_result(fs::unlinkat(dir, STAGE, AtFlags::empty()))?;
            }
            Err(Errno::NOENT) => (),
            Err(err) => return Err(storage_error(err)),
        }
        let fd = storage_result(fs::openat(
            dir,
            STAGE,
            FILE_FLAGS | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            PRIVATE_FILE,
        ))?;
        let mut stage = Stage {
            dir,
            published: false,
        };
        if private_len(&storage_result(fs::fstat(&fd))?)? != 0 {
            return Err(DAMAGED);
        }
        let disk = DiskRecord {
            version: VERSION,
            scope: self.scope.clone(),
            record,
        };
        let file = File::from(fd);
        {
            let mut writer = BufWriter::new(&file);
            serde_json::to_writer(&mut writer, &disk)
                .map_err(|err| err.io_error_kind().map_or(STORAGE, io_error))?;
            writer.flush().map_err(|err| io_error(err.kind()))?;
        }
        file.sync_all().map_err(|err| io_error(err.kind()))?;
        {
            let _publication = PUBLICATION_GATE.lock().map_err(|_| STORAGE)?;
            live()?;
            self.check_scope(access)?;
            storage_result(fs::renameat(dir, STAGE, dir, name))?;
        }
        stage.published = true;
        // Rename is already visible. Don't imply a sync error rolled it back.
        fs::fsync(dir).map_err(|err| match err {
            Errno::NOSPC | Errno::DQUOT => NOT_DURABLE_NO_SPACE,
            _ => NOT_DURABLE,
        })?;
        Ok(disk.record)
    }
}

fn open_scope(root: &OwnedFd, scope: &str, create: bool) -> Result<Option<OwnedFd>, ApiError> {
    let dir = match fs::openat(root, scope, DIR_FLAGS, Mode::empty()) {
        Ok(dir) => dir,
        Err(Errno::NOENT) if create => {
            match fs::mkdirat(root, scope, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => (),
                Err(err) => return Err(storage_error(err)),
            }
            storage_result(fs::openat(root, scope, DIR_FLAGS, Mode::empty()))?
        }
        Err(Errno::NOENT) => return Ok(None),
        Err(err) => return Err(storage_error(err)),
    };
    storage_result(storage::private_dir(&dir))?;
    // Persist the scope entry even if another process just created it.
    if create {
        storage_result(fs::fsync(root))?;
    }
    Ok(Some(dir))
}

struct Stage<'a> {
    dir: &'a OwnedFd,
    published: bool,
}
impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::unlinkat(self.dir, STAGE, AtFlags::empty());
        }
    }
}

fn lock(dir: &OwnedFd) -> Result<(), ApiError> {
    // Each operation opens its own directory file description. Dropping it
    // releases the flock; no persistent lock file is needed.
    loop {
        match fs::flock(dir, FlockOperation::LockExclusive) {
            Ok(()) => return storage_result(storage::private_dir(dir)),
            Err(Errno::INTR) => (),
            Err(err) => return Err(storage_error(err)),
        }
    }
}

fn private_len(stat: &Stat) -> Result<u64, ApiError> {
    // A reader of the old inode after atomic rename can legitimately see nlink=0.
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != geteuid().as_raw()
        || stat.st_mode & 0o7777 != 0o600
        || stat.st_nlink > 1
    {
        return Err(DAMAGED);
    }
    u64::try_from(stat.st_size).map_err(|_| DAMAGED)
}

fn storage_result<T>(result: rustix::io::Result<T>) -> Result<T, ApiError> {
    result.map_err(storage_error)
}

fn storage_error(err: Errno) -> ApiError {
    match err {
        Errno::NOSPC | Errno::DQUOT => NO_SPACE,
        _ => STORAGE,
    }
}

fn io_error(kind: ErrorKind) -> ApiError {
    match kind {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => NO_SPACE,
        _ => STORAGE,
    }
}

fn scope(access: &Access) -> Result<String, ApiError> {
    let (origin, account) = access.api.authenticated_account(&access.session)?;
    Ok(scope_hash(origin, account))
}

fn scope_hash(origin: &str, account: &str) -> String {
    let mut hash = Context::new(&SHA256);
    hash.update(b"spofify-playlist-pin-scope-v1\0");
    for field in [origin, account] {
        hash.update(&(field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    hex(hash.finish().as_ref())
}

fn new_token() -> Result<String, ApiError> {
    let mut random = [0; 16];
    SystemRandom::new().fill(&mut random).map_err(|_| STORAGE)?;
    Ok(hex(&random))
}

fn record_name(key: &str) -> Result<String, ApiError> {
    if !hex_digest(key) {
        return Err(INVALID);
    }
    Ok(format!("{key}.json"))
}

fn valid_target(target: &Target) -> bool {
    if target.kind.playlist().is_none() {
        return valid_opaque_id(&target.id) && valid_title(&target.title);
    }
    // Match the playlist manifest route's catalog::derived_id rule for both kinds.
    !target.id.is_empty()
        && target.id.len() <= 128
        && target
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && valid_title(&target.title)
}

// Album and artist manifests use the same opaque ID rule as offline tracks.
fn valid_opaque_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && id.trim() == id
        && !matches!(id, "." | "..")
        && !id.chars().any(char::is_control)
}

fn valid_membership(membership: &Membership, kind: Kind) -> bool {
    if !valid_title(&membership.title) || !membership.tracks.iter().all(|id| valid_opaque_id(id)) {
        return false;
    }
    let Some(playlist) = kind.playlist() else {
        return membership.provenance.is_none();
    };
    let Some(provenance) = &membership.provenance else {
        return false;
    };
    let max_id_bytes = match playlist {
        PlaylistKind::Manual => 512,
        PlaylistKind::Derived => 4096,
    };
    let mut seen = HashSet::new();
    (1..=9_007_199_254_740_991).contains(&provenance.revision)
        && provenance.occurrence_ids.len() == membership.tracks.len()
        && provenance.occurrence_ids.iter().all(|id| {
            !id.is_empty()
                && id.len() <= max_id_bytes
                && id.bytes().all(|byte| byte.is_ascii_graphic())
                && seen.insert(id.as_str())
        })
}

fn valid_title(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Api, Origin};
    use std::{
        fs as stdfs,
        os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
        path::PathBuf,
        sync::Arc,
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = stdfs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!(
                    "spofify-playlist-pin-test-{}",
                    uuid::Uuid::new_v4()
                ));
            stdfs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }

        fn open(&self, access: &Access) -> Store {
            Store::open(&self.0, access).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            stdfs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn account(origin: &str) -> Access {
        let api = Arc::new(Api::new(Origin::parse(origin).unwrap()).unwrap());
        let session = api.test_session();
        session.set_offline(true);
        Access {
            epoch: 0,
            api,
            session,
            offline: true,
            personal: crate::personal_bridge::PersonalAccess::default(),
        }
    }

    fn target() -> Target {
        Target {
            id: "fixture-List_1".into(),
            title: "Fixture playlist".into(),
            kind: Kind::Manual,
        }
    }

    fn membership(tracks: &[&str]) -> Membership {
        Membership {
            title: "Published title".into(),
            tracks: tracks.iter().map(|id| (*id).into()).collect(),
            provenance: Some(Provenance {
                revision: 7,
                occurrence_ids: (0..tracks.len()).map(|i| format!("entry_{i}")).collect(),
            }),
        }
    }

    #[test]
    fn catalog_ids_follow_the_offline_manifest_rule_not_the_playlist_rule() {
        for kind in [Kind::Album, Kind::Artist] {
            let valid = |id: &str| {
                valid_target(&Target {
                    id: id.into(),
                    kind,
                    ..target()
                })
            };
            assert!(valid("A & B:é%?#"));
            assert!(valid(&"é".repeat(256)));
            assert!(!valid(&"x".repeat(513)));
            for id in ["", ".", "..", " leading", "trailing ", "a\nb"] {
                assert!(!valid(id));
            }
        }
    }

    #[test]
    fn typed_pins_share_an_id_but_not_keys_or_playlist_provenance() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let store = fixture.open(&access);
        let playlist = membership(&["one", "two", "one"]);
        let catalog = Membership {
            provenance: None,
            ..playlist.clone()
        };
        let mut keys = HashSet::new();
        for (kind, name, saved, invalid) in [
            (Kind::Manual, "manual", &playlist, &catalog),
            (Kind::Album, "album", &catalog, &playlist),
            (Kind::Artist, "artist", &catalog, &playlist),
        ] {
            let pin = store
                .set(&access, Target { kind, ..target() }, true, || Ok(()))
                .unwrap();
            assert!(keys.insert(pin.key.clone()));
            assert_eq!(
                store.publish(&access, &pin, None, invalid.clone(), || Ok(())),
                Err(INVALID)
            );
            store
                .publish(&access, &pin, None, saved.clone(), || Ok(()))
                .unwrap()
                .unwrap();
            let stored = store.get(&access, &pin.key).unwrap().unwrap();
            assert_eq!(stored.target, pin.target);
            assert_eq!(stored.committed.as_ref(), Some(saved));
            let json = serde_json::to_value(&stored).unwrap();
            assert_eq!(json["target"]["kind"], name);
            assert_eq!(
                json["committed"].get("provenance").is_some(),
                kind == Kind::Manual
            );
        }
        assert_eq!(fixture.open(&access).list(&access).unwrap().len(), 3);

        let key = pin_key(&access, Kind::Album, &target().id).unwrap();
        let path = fixture
            .0
            .join(&store.scope)
            .join(record_name(&key).unwrap());
        let mut disk: DiskRecord = serde_json::from_slice(&stdfs::read(&path).unwrap()).unwrap();
        disk.record.target.kind = Kind::Artist;
        stdfs::write(&path, serde_json::to_vec(&disk).unwrap()).unwrap();
        assert_eq!(store.get(&access, &key), Err(DAMAGED));
        disk.record.target.kind = Kind::Album;
        disk.record.committed = Some(playlist);
        stdfs::write(&path, serde_json::to_vec(&disk).unwrap()).unwrap();
        assert_eq!(store.get(&access, &key), Err(DAMAGED));
    }

    #[test]
    fn missing_provenance_is_damaged_and_refresh_retains_exact_duplicate_rows() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let store = fixture.open(&access);
        let pin = store
            .set(
                &access,
                Target {
                    kind: Kind::Derived,
                    ..target()
                },
                true,
                || Ok(()),
            )
            .unwrap();
        let path = fixture
            .0
            .join(&store.scope)
            .join(record_name(&pin.key).unwrap());
        let mut old: serde_json::Value =
            serde_json::from_slice(&stdfs::read(&path).unwrap()).unwrap();
        old["record"]["committed"] = serde_json::json!({
            "title": "Published title",
            "tracks": ["same", "same"],
        });
        let bytes = serde_json::to_vec(&old).unwrap();
        stdfs::write(&path, &bytes).unwrap();
        let store = fixture.open(&access);
        assert_eq!(store.get(&access, &pin.key), Err(DAMAGED));
        assert_eq!(stdfs::read(&path).unwrap(), bytes);
        stdfs::remove_file(&path).unwrap();
        let record = store.set(&access, pin.target, true, || Ok(())).unwrap();
        let first = membership(&["same", "same"]);
        store
            .publish(&access, &record, None, first.clone(), || Ok(()))
            .unwrap()
            .unwrap();
        let record = store.get(&access, &pin.key).unwrap().unwrap();
        let basis = Some(fingerprint(&first));
        let refreshed = Membership {
            provenance: Some(Provenance {
                revision: 12,
                occurrence_ids: vec!["o1_first".into(), "o1_second".into()],
            }),
            ..first
        };
        assert_ne!(Some(fingerprint(&refreshed)), basis);
        let token = store
            .publish(&access, &record, basis, refreshed.clone(), || Ok(()))
            .unwrap()
            .unwrap();
        let reloaded = fixture
            .open(&access)
            .get(&access, &pin.key)
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.token, token);
        assert_eq!(reloaded.committed, Some(refreshed));
    }

    #[test]
    fn malformed_provenance_cannot_publish_or_read() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let store = fixture.open(&access);
        let pin = store.set(&access, target(), true, || Ok(())).unwrap();
        let path = fixture
            .0
            .join(&store.scope)
            .join(record_name(&pin.key).unwrap());
        let original = stdfs::read(&path).unwrap();
        for (revision, ids) in [
            (0, vec!["first", "second"]),
            (7, vec!["first"]),
            (7, vec!["first", "first"]),
            (7, vec!["", "second"]),
        ] {
            let damaged = Membership {
                provenance: Some(Provenance {
                    revision,
                    occurrence_ids: ids.into_iter().map(str::to_owned).collect(),
                }),
                ..membership(&["same", "same"])
            };
            assert_eq!(
                store.publish(&access, &pin, None, damaged.clone(), || Ok(())),
                Err(INVALID)
            );
            let mut disk: DiskRecord = serde_json::from_slice(&original).unwrap();
            disk.record.committed = Some(damaged);
            stdfs::write(&path, serde_json::to_vec(&disk).unwrap()).unwrap();
            assert_eq!(store.get(&access, &pin.key), Err(DAMAGED));
            stdfs::write(&path, &original).unwrap();
        }
        let mut disk: serde_json::Value = serde_json::from_slice(&original).unwrap();
        disk["record"]["committed"] = serde_json::json!({
            "title": "Published title",
            "tracks": ["same"],
            "provenance": null,
        });
        stdfs::write(&path, serde_json::to_vec(&disk).unwrap()).unwrap();
        assert_eq!(store.get(&access, &pin.key), Err(DAMAGED));
    }

    #[tokio::test]
    async fn persistence_is_scoped_and_ignores_display_identity() {
        let fixture = Fixture::new();
        let first = account("https://fixture.invalid");
        let other = account("https://other.invalid");
        let store = fixture.open(&first);
        assert!(store.list(&first).unwrap().is_empty());
        assert_eq!(stdfs::read_dir(&fixture.0).unwrap().count(), 0);
        let pin = store.set(&first, target(), true, || Ok(())).unwrap();
        assert_eq!(
            pin.key,
            pin_key(&first, Kind::Manual, &pin.target.id).unwrap()
        );
        let saved = membership(&["two", "one", "two"]);
        let token = store
            .publish(&first, &pin, None, saved.clone(), || Ok(()))
            .unwrap()
            .unwrap();
        assert_ne!(token, pin.token);
        assert_eq!(store.list(&other), Err(WRONG_SCOPE));
        assert_eq!(
            store.set(&other, target(), false, || Ok(())),
            Err(WRONG_SCOPE)
        );
        assert_eq!(
            store.publish(&other, &pin, None, saved.clone(), || Ok(())),
            Err(WRONG_SCOPE)
        );
        assert!(fixture.open(&other).list(&other).unwrap().is_empty());
        let other_pin = fixture
            .open(&other)
            .set(&other, target(), true, || Ok(()))
            .unwrap();
        assert_ne!(pin.key, other_pin.key);
        assert_ne!(
            scope_hash("https://fixture.invalid", "synthetic"),
            scope_hash("https://fixture.invalid", "other-account")
        );

        // Offline logout revokes locally without any HTTP; a new session for
        // the same account can still open exactly the committed record.
        assert!(first.api.logout(&first.session).await.is_err());
        assert!(store.list(&first).unwrap_err().expired);
        drop(store);
        let mut same = account("https://FIXTURE.invalid:443");
        same.session.account_id = "untrusted display field".into();
        let store = fixture.open(&same);
        let expected = Record {
            token,
            committed: Some(saved),
            ..pin
        };
        assert_eq!(store.list(&same).unwrap(), [expected.clone()]);
        assert_eq!(store.get(&same, &expected.key), Ok(Some(expected.clone())));
        assert_eq!(store.get(&same, &other_pin.key), Ok(None));
        assert_eq!(store.get(&same, "../index.json"), Ok(None));
        assert_eq!(store.get(&other, &expected.key), Err(WRONG_SCOPE));
        assert_eq!(
            store.set(&same, target(), true, || Ok(())).unwrap(),
            expected
        );
        assert_eq!(fixture.open(&other).list(&other).unwrap(), [other_pin]);
        let dir = fixture.0.join(&store.scope);
        let path = dir.join(record_name(&expected.key).unwrap());
        assert_eq!(
            stdfs::metadata(dir).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            stdfs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        let json = stdfs::read_to_string(path).unwrap();
        assert!(!json.contains("synthetic") && !json.contains("fixture.invalid"));
    }

    #[test]
    fn removal_persists_exact_membership_and_undo_fences_every_older_writer() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let other = account("https://other.invalid");
        for kind in [Kind::Album, Kind::Artist, Kind::Manual, Kind::Derived] {
            let store = fixture.open(&access);
            let target = Target { kind, ..target() };
            let pin = store.set(&access, target.clone(), true, || Ok(())).unwrap();
            let mut saved = membership(&["two", "one", "two"]);
            if kind.playlist().is_none() {
                saved.provenance = None;
            }
            let published = store
                .publish(&access, &pin, None, saved.clone(), || Ok(()))
                .unwrap()
                .unwrap();
            // Even a same-source refresh invalidates a delayed removal.
            assert_eq!(
                store.change(&access, &target, Change::Remove(Some(pin.token)), || Ok(())),
                Err(CHANGED)
            );
            let renamed = Target {
                title: "Changed title".into(),
                ..target.clone()
            };
            let earliest = unix_ms().unwrap() + 600_000;
            let removed = store
                .set(&access, renamed.clone(), false, || Ok(()))
                .unwrap();
            assert!(
                (earliest..=unix_ms().unwrap() + 600_000).contains(&removed.undo_until.unwrap())
            );
            assert!(removed.undoable() && !removed.wanted);
            assert_eq!(removed.target, target);
            assert_eq!(removed.committed.as_ref(), Some(&saved));
            assert_ne!(removed.token, published);
            let store = fixture.open(&access);
            assert_eq!(
                store.set(&access, renamed.clone(), true, || Ok(())),
                Err(CHANGED)
            );
            assert_eq!(store.get(&access, &removed.key), Ok(Some(removed.clone())));
            assert_eq!(
                store.set(&access, renamed.clone(), false, || Ok(())),
                Ok(removed.clone())
            );
            let expire = || store.expire(&access, &removed.key, &removed.token, || Ok(()));
            assert_eq!(expire(), Ok(Some(removed.clone())));
            let undo = || Change::Undo(removed.token.clone());
            assert_eq!(
                store.change(&other, &target, undo(), || Ok(())),
                Err(WRONG_SCOPE)
            );
            let stage = fixture.0.join(&store.scope).join(STAGE);
            assert_eq!(
                store.change(&access, &renamed, undo(), || {
                    if stage.is_file() {
                        Err(CHANGED)
                    } else {
                        Ok(())
                    }
                }),
                Err(CHANGED)
            );
            assert_eq!(store.get(&access, &removed.key), Ok(Some(removed.clone())));
            let restored = store.change(&access, &renamed, undo(), || Ok(())).unwrap();
            assert!(restored.wanted && !restored.undoable() && restored.undo_until.is_none());
            assert_eq!(restored.target, target);
            assert_eq!(restored.committed, Some(saved));
            assert_ne!(restored.token, removed.token);
            assert_ne!(restored.token, published);
            assert_eq!(expire(), Ok(Some(restored.clone())));
            assert_eq!(
                store.change(&access, &target, undo(), || Ok(())),
                Err(UNDO_UNAVAILABLE)
            );
            assert_eq!(store.get(&access, &pin.key), Ok(Some(restored)));
        }
    }

    #[test]
    fn expired_snapshot_is_hidden_then_compacted_by_token_and_never_resurrected() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let store = fixture.open(&access);
        let pin = store.set(&access, target(), true, || Ok(())).unwrap();
        store
            .publish(
                &access,
                &pin,
                None,
                membership(&["same", "same"]),
                || Ok(()),
            )
            .unwrap()
            .unwrap();
        let removed = store.set(&access, target(), false, || Ok(())).unwrap();
        let dir = fixture.0.join(&store.scope);
        let path = dir.join(record_name(&pin.key).unwrap());
        let mut disk: DiskRecord = serde_json::from_slice(&stdfs::read(&path).unwrap()).unwrap();
        disk.record.undo_until = Some(unix_ms().unwrap());
        let expired = serde_json::to_vec(&disk).unwrap();
        stdfs::write(&path, &expired).unwrap();
        let store = fixture.open(&access);
        let visible = store.get(&access, &pin.key).unwrap().unwrap();
        assert!(!visible.undoable() && !visible.wanted && visible.committed.is_none());
        assert_eq!(store.list(&access).unwrap(), [visible.clone()]);
        let undo = || {
            store.change(
                &access,
                &target(),
                Change::Undo(removed.token.clone()),
                || Ok(()),
            )
        };
        assert_eq!(undo(), Err(UNDO_UNAVAILABLE));
        assert_eq!(
            store.expire(&access, &pin.key, &pin.token, || Ok(())),
            Ok(Some(visible))
        );
        assert_eq!(
            store.expire(&access, &pin.key, &removed.token, || {
                if dir.join(STAGE).is_file() {
                    Err(CHANGED)
                } else {
                    Ok(())
                }
            }),
            Err(CHANGED)
        );
        assert_eq!(stdfs::read(&path).unwrap(), expired);
        let expired = store
            .expire(&access, &pin.key, &removed.token, || Ok(()))
            .unwrap()
            .unwrap();
        assert_ne!(expired.token, removed.token);
        assert!(!expired.wanted && expired.undo_until.is_none() && expired.committed.is_none());
        let raw: serde_json::Value = serde_json::from_slice(&stdfs::read(&path).unwrap()).unwrap();
        assert!(raw["record"].get("undo_until").is_none());
        assert!(raw["record"]["committed"].is_null());
        // Pre-grace records have no deadline field. A tombstone is not a pending intent.
        assert_eq!(
            fixture.open(&access).get(&access, &pin.key),
            Ok(Some(expired))
        );
        assert_eq!(undo(), Err(UNDO_UNAVAILABLE));
        let new = store.set(&access, target(), true, || Ok(())).unwrap();
        assert!(new.wanted && new.committed.is_none());
        assert_eq!(undo(), Err(UNDO_UNAVAILABLE));
        assert_eq!(store.get(&access, &pin.key), Ok(Some(new)));
    }

    #[test]
    fn only_explicit_undo_can_restore_a_removal_and_it_supersedes_old_publishers() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let store = fixture.open(&access);
        let old = store.set(&access, target(), true, || Ok(())).unwrap();
        assert!(
            store
                .publish(&access, &old, None, membership(&["old"]), || Ok(()))
                .unwrap()
                .is_some()
        );
        let old = store.get(&access, &old.key).unwrap().unwrap();
        let old_basis = old.committed.as_ref().map(fingerprint);
        let tombstone = store.set(&access, target(), false, || Ok(())).unwrap();
        assert!(!tombstone.wanted && tombstone.undoable());
        assert_eq!(tombstone.committed, old.committed);
        assert_eq!(tombstone.key, old.key);
        assert_ne!(tombstone.token, old.token);
        let store = fixture.open(&access);
        let unexpected_live = || panic!("a superseded publish must not try to commit");
        assert_eq!(store.list(&access).unwrap(), [tombstone.clone()]);
        assert_eq!(
            store.publish(&access, &old, old_basis, membership(&[]), unexpected_live),
            Ok(None)
        );
        assert_eq!(
            store.publish(&access, &tombstone, None, membership(&[]), unexpected_live),
            Ok(None)
        );
        for kind in [Kind::Manual, Kind::Derived] {
            let attempted = Target { kind, ..target() };
            assert_eq!(store.set(&access, attempted, true, || Ok(())), Err(CHANGED));
        }
        assert_eq!(store.list(&access).unwrap(), [tombstone.clone()]);
        let new = store
            .change(
                &access,
                &target(),
                Change::Undo(tombstone.token.clone()),
                || Ok(()),
            )
            .unwrap();
        assert!(new.wanted);
        assert_eq!(new.committed, old.committed);
        assert_eq!(new.key, old.key);
        assert_ne!(new.token, old.token);
        assert_ne!(new.token, tombstone.token);
        assert_eq!(
            store.publish(
                &access,
                &old,
                old_basis,
                membership(&["late"]),
                unexpected_live
            ),
            Ok(None)
        );
        assert_eq!(store.list(&access).unwrap(), [new.clone()]);
        assert!(
            store
                .publish(&access, &new, old_basis, membership(&[]), || Ok(()))
                .unwrap()
                .is_some()
        );
        let new = store.get(&access, &new.key).unwrap().unwrap();

        let changed = store
            .set(
                &access,
                Target {
                    kind: Kind::Derived,
                    ..target()
                },
                true,
                || Ok(()),
            )
            .unwrap();
        assert_eq!(changed.key, new.key);
        assert_ne!(changed.token, new.token);
        assert!(changed.committed.is_none());
        assert_eq!(
            store.publish(
                &access,
                &new,
                Some(fingerprint(&membership(&[]))),
                membership(&["old kind"]),
                unexpected_live
            ),
            Ok(None)
        );
    }

    #[test]
    fn prepublication_failure_preserves_previous_membership() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let store = fixture.open(&access);
        let pin = store.set(&access, target(), true, || Ok(())).unwrap();
        let saved = Membership {
            title: "Large membership".into(),
            provenance: Some(Provenance {
                revision: 7,
                occurrence_ids: (0..9_000).map(|i| format!("entry_{i}")).collect(),
            }),
            tracks: ["a".repeat(512), "b".repeat(512), "a".repeat(512)]
                .into_iter()
                .cycle()
                .take(9_000)
                .collect(),
        };
        let token = store
            .publish(&access, &pin, None, saved.clone(), || Ok(()))
            .unwrap()
            .unwrap();
        let stage = fixture.0.join(&store.scope).join(STAGE);
        let mut captured = store.get(&access, &pin.key).unwrap().unwrap();
        assert_eq!(captured.token, token);
        let basis = captured.committed.take().as_ref().map(fingerprint);
        assert_eq!(basis, Some(fingerprint(&saved)));
        assert_eq!(
            store.publish(&access, &captured, None, membership(&["stale"]), || panic!(
                "same token but outdated membership basis"
            )),
            Ok(None)
        );
        const CANCELLED: ApiError = error("Fixture publication cancelled.");
        assert_eq!(
            store.publish(&access, &captured, basis, membership(&["new"]), || {
                assert!(stage.is_file());
                Err(CANCELLED)
            }),
            Err(CANCELLED)
        );
        assert!(!stage.exists());
        let store = fixture.open(&access);
        assert_eq!(
            store.list(&access).unwrap(),
            [Record {
                token,
                committed: Some(saved),
                ..pin
            }]
        );
        let refreshed = membership(&["new"]);
        assert!(
            store
                .publish(&access, &captured, basis, refreshed.clone(), || Ok(()))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store
                .get(&access, &captured.key)
                .unwrap()
                .unwrap()
                .committed,
            Some(refreshed)
        );
        assert_eq!(
            store.publish(&access, &captured, basis, membership(&["late"]), || panic!(
                "outdated captured fingerprint"
            )),
            Ok(None)
        );
    }

    #[test]
    fn identical_publication_advances_cas_and_rejects_older_worker() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let store = fixture.open(&access);
        let pin = store.set(&access, target(), true, || Ok(())).unwrap();
        let saved = membership(&["same", "same"]);
        let first_token = store
            .publish(&access, &pin, None, saved.clone(), || Ok(()))
            .unwrap()
            .unwrap();
        let mut captured = store.get(&access, &pin.key).unwrap().unwrap();
        let basis = captured.committed.take().as_ref().map(fingerprint);
        assert_eq!(captured.token, first_token);
        let next_token = store
            .publish(&access, &captured, basis, saved.clone(), || Ok(()))
            .unwrap()
            .unwrap();
        assert_ne!(next_token, first_token);
        let committed = store.get(&access, &pin.key).unwrap().unwrap();
        assert_eq!(committed.token, next_token);
        assert_eq!(committed.committed, Some(saved));
        assert_eq!(
            store.publish(
                &access,
                &captured,
                basis,
                membership(&["stale"]),
                || panic!("same fingerprint but stale token")
            ),
            Ok(None)
        );
    }

    #[test]
    fn stale_set_cannot_rename_a_staged_tombstone() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let store = fixture.open(&access);
        let pin = store.set(&access, target(), true, || Ok(())).unwrap();
        let stage = fixture.0.join(&store.scope).join(STAGE);
        const STALE: ApiError = error("Fixture operation superseded.");
        let checks = std::cell::Cell::new(0);
        assert_eq!(
            store.set(&access, target(), false, || {
                checks.set(checks.get() + 1);
                if stage.is_file() { Err(STALE) } else { Ok(()) }
            }),
            Err(STALE)
        );
        assert!(checks.get() >= 3);
        assert!(!stage.exists());
        assert_eq!(store.get(&access, &pin.key), Ok(Some(pin.clone())));
        checks.set(0);
        assert_eq!(
            store.set(&access, target(), true, || {
                checks.set(checks.get() + 1);
                if checks.get() == 3 {
                    Err(STALE)
                } else {
                    Ok(())
                }
            }),
            Err(STALE)
        );
        assert_eq!(store.get(&access, &pin.key), Ok(Some(pin)));
    }

    #[test]
    fn scan_reports_the_key_of_a_corrupt_tombstone_and_retains_healthy_records() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let store = fixture.open(&access);
        let healthy = store.set(&access, target(), true, || Ok(())).unwrap();
        let corrupt = store
            .set(
                &access,
                Target {
                    id: "to-hide".into(),
                    ..target()
                },
                false,
                || Ok(()),
            )
            .unwrap();
        let dir = fixture.0.join(&store.scope);
        stdfs::write(dir.join(record_name(&corrupt.key).unwrap()), b"broken JSON").unwrap();
        assert_eq!(
            store.scan(&access),
            Ok((vec![healthy.clone()], vec![corrupt.key.clone()]))
        );
        assert_eq!(store.get(&access, &healthy.key), Ok(Some(healthy)));
        assert_eq!(store.get(&access, &corrupt.key), Err(DAMAGED));
        assert_eq!(store.list(&access), Err(DAMAGED));
        stdfs::write(dir.join("not-a-key.json"), b"broken JSON").unwrap();
        assert_eq!(store.scan(&access), Err(DAMAGED));
    }

    #[test]
    fn rejects_unsafe_layout_and_inconsistent_disk_records() {
        let fixture = Fixture::new();
        let access = account("https://fixture.invalid");
        let store = fixture.open(&access);
        for id in [
            "",
            ".",
            "..",
            "dir/list",
            "a\\b",
            "p%2f",
            "white space",
            "é",
        ] {
            assert_eq!(
                store.set(
                    &access,
                    Target {
                        id: id.into(),
                        ..target()
                    },
                    true,
                    || Ok(()),
                ),
                Err(INVALID)
            );
        }
        assert_eq!(
            store.set(
                &access,
                Target {
                    title: "bad\nname".into(),
                    ..target()
                },
                true,
                || Ok(()),
            ),
            Err(INVALID)
        );
        let pin = store.set(&access, target(), true, || Ok(())).unwrap();
        let dir = fixture.0.join(&store.scope);
        let path = dir.join(record_name(&pin.key).unwrap());
        let original = stdfs::read(&path).unwrap();
        let mut wrong: DiskRecord = serde_json::from_slice(&original).unwrap();
        wrong.scope = scope_hash("https://fixture.invalid", "another-account");
        stdfs::write(&path, serde_json::to_vec(&wrong).unwrap()).unwrap();
        assert_eq!(store.list(&access), Err(DAMAGED));
        wrong.scope = store.scope.clone();
        wrong.record.undo_until = Some(undo_deadline().unwrap());
        stdfs::write(&path, serde_json::to_vec(&wrong).unwrap()).unwrap();
        assert_eq!(store.list(&access), Err(DAMAGED));
        wrong.record.undo_until = None;
        wrong.record.wanted = false;
        wrong.record.committed = Some(membership(&["unexpected"]));
        stdfs::write(&path, serde_json::to_vec(&wrong).unwrap()).unwrap();
        assert_eq!(store.list(&access), Err(DAMAGED));
        wrong.record = pin;
        wrong.record.target.id = "unrelated".into();
        stdfs::write(&path, serde_json::to_vec(&wrong).unwrap()).unwrap();
        assert_eq!(store.list(&access), Err(DAMAGED));
        stdfs::write(&path, &original).unwrap();
        stdfs::set_permissions(&path, stdfs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(store.list(&access), Err(DAMAGED));
        stdfs::set_permissions(&path, stdfs::Permissions::from_mode(0o600)).unwrap();
        let outside = fixture.0.join("record");
        stdfs::hard_link(&path, &outside).unwrap();
        assert_eq!(store.list(&access), Err(DAMAGED));
        stdfs::remove_file(&path).unwrap();
        symlink(&outside, &path).unwrap();
        assert_eq!(store.list(&access), Err(DAMAGED));
        assert_eq!(store.set(&access, target(), false, || Ok(())), Err(DAMAGED));
        assert_eq!(stdfs::read(&outside).unwrap(), original);
        stdfs::remove_file(&path).unwrap();
        stdfs::remove_dir(&dir).unwrap();
        symlink(&fixture.0, &dir).unwrap();
        assert!(store.list(&access).is_err());
        assert!(store.set(&access, target(), true, || Ok(())).is_err());
    }
}
