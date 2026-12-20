//! Best-effort encoded HTTP covers. Reads never create storage or take a writer lock.
use std::{
    fs::File,
    io::{self, Read, Write},
    mem::MaybeUninit,
    sync::Mutex,
    time::UNIX_EPOCH,
};

use ring::digest::{Context, Digest, SHA256};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, RawDir, Stat},
    io::Errno,
    process::geteuid,
};

use super::{Key, MAX_BODY};
use crate::{
    api::library::{ArtworkKind, MAX_PLAYLIST_ARTWORK},
    storage::{self, FILE_FLAGS, PRIVATE_FILE},
};

const ROOT: &str = "spofify-artwork-v1";
const PLAYLIST_ROOT: &str = "spofify-playlist-artwork-v1";
const STAGE: &str = ".stage";
const HEADER: usize = 1 + 32; // MIME tag, SHA-256 of the filename, tag and encoded body
const DAY: i64 = 86_400;
const CAPACITY: u64 = 128 * 1024 * 1024;
// Separate budgets: catalog churn cannot evict pinned artwork, and old
// playlists (including deleted ones) cannot grow the disk cache indefinitely.
struct Store {
    capacity: u64,
    min_charge: u64, // Also bounds file count and sweep memory.
    usable: fn(&Stat, i64) -> bool,
    durable: bool,
    budget: Mutex<Option<Budget>>,
}

static CATALOG: Store = Store {
    capacity: CAPACITY,
    min_charge: 16 * 1024,
    usable,
    durable: false,
    budget: Mutex::new(None),
};

static PLAYLISTS: Store = Store {
    capacity: 1024 * 1024 * 1024,
    min_charge: 512 * 1024,
    durable: true,
    usable: |s, _| (32..=32 + MAX_PLAYLIST_ARTWORK as u64).contains(&(s.st_size as u64)),
    budget: Mutex::new(None),
};

fn name(scope: &str, key: &Key) -> Option<String> {
    if !storage::hex_digest(scope) || key.1.is_empty() {
        return None;
    }
    let mut hash = Context::new(&SHA256);
    hash.update(scope.as_bytes()); // Fixed width.
    hash.update(key.0.singular().as_bytes());
    hash.update(&[0]);
    hash.update(key.1.as_bytes());
    Some(storage::hex(hash.finish().as_ref()))
}

// Unlike catalog covers, playlist images and explicit absences have no TTL.
// Keep one file per account/playlist/variant, binding its contents to the
// requested revision so an old file cannot satisfy a new summary offline.
#[derive(Clone)]
pub(super) struct PlaylistFile {
    name: String,
    revision: u64,
}

impl PlaylistFile {
    pub(super) fn new(scope: &str, id: &str, revision: u64, kind: ArtworkKind) -> Self {
        let mut hash = Context::new(&SHA256);
        hash.update(scope.as_bytes());
        hash.update(kind.path().as_bytes());
        hash.update(&[0]);
        hash.update(id.as_bytes());
        Self {
            name: storage::hex(hash.finish().as_ref()),
            revision,
        }
    }

    fn checksum(&self, body: &[u8]) -> Digest {
        let mut hash = Context::new(&SHA256);
        hash.update(self.name.as_bytes());
        hash.update(&self.revision.to_be_bytes());
        hash.update(body);
        hash.finish()
    }

    pub(super) fn read(&self) -> Option<Vec<u8>> {
        self.read_at(&storage::open_default_existing(PLAYLIST_ROOT).ok()?)
    }

    // A checksum with no encoded bytes is a cached 204, not a local miss.
    fn read_at(&self, root: &OwnedFd) -> Option<Vec<u8>> {
        let fd = fs::openat(root, &self.name, FILE_FLAGS | OFlags::RDONLY, Mode::empty()).ok()?;
        let stat = fs::fstat(&fd).ok()?;
        let len = usize::try_from(stat.st_size).ok()?.checked_sub(32)?;
        if !private(&stat) || len > MAX_PLAYLIST_ARTWORK {
            return None;
        }
        let mut file = File::from(fd);
        let mut digest = [0; 32];
        file.read_exact(&mut digest).ok()?;
        let mut body = vec![0; len];
        file.read_exact(&mut body).ok()?;
        (file.read(&mut [0]).ok()? == 0 && self.checksum(&body).as_ref() == digest).then_some(body)
    }

    pub(super) fn write(&self, body: &[u8], live: impl Fn() -> bool) {
        if live()
            && let Ok(root) = storage::open_default(PLAYLIST_ROOT)
        {
            let _ = self.write_at(root, body, live);
        }
    }

    fn write_at(&self, root: OwnedFd, body: &[u8], live: impl Fn() -> bool) -> io::Result<()> {
        if body.len() > MAX_PLAYLIST_ARTWORK || self.revision == 0 {
            return Err(Errno::INVAL.into());
        }
        let digest = self.checksum(body);
        PLAYLISTS.write(root, &self.name, 32 + body.len(), live, |mut file| {
            file.write_all(digest.as_ref())?;
            file.write_all(body)?;
            file.sync_all()
        })
    }
}

fn checksum(name: &str, tag: u8, body: &[u8]) -> Digest {
    let mut hash = Context::new(&SHA256);
    hash.update(name.as_bytes());
    hash.update(&[tag]);
    hash.update(body);
    hash.finish()
}

fn private(s: &Stat) -> bool {
    FileType::from_raw_mode(s.st_mode) == FileType::RegularFile
        && s.st_uid == geteuid().as_raw()
        && s.st_mode & 0o7777 == 0o600
        && s.st_nlink == 1
}

fn now() -> i64 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_secs() as i64
}

fn usable(s: &Stat, at: i64) -> bool {
    (0..30 * DAY).contains(&at.saturating_sub(s.st_mtime))
        && (HEADER as u64 + 1..=(HEADER + MAX_BODY) as u64).contains(&(s.st_size as u64))
}

pub(super) fn read(scope: &str, key: &Key) -> Option<(String, Vec<u8>)> {
    let name = name(scope, key)?;
    read_at(&storage::open_default_existing(ROOT).ok()?, &name)
}

fn read_at(root: &OwnedFd, name: &str) -> Option<(String, Vec<u8>)> {
    let fd = fs::openat(root, name, FILE_FLAGS | OFlags::RDONLY, Mode::empty()).ok()?;
    let s = fs::fstat(&fd).ok()?;
    if !private(&s) || !usable(&s, now()) {
        return None;
    }
    let mut file = File::from(fd);
    let mut header = [0; HEADER];
    file.read_exact(&mut header).ok()?;
    let mime = match header[0] {
        b'p' => "image/png",
        b'j' => "image/jpeg",
        _ => return None,
    };
    let mut body = vec![0; s.st_size as usize - HEADER];
    file.read_exact(&mut body).ok()?;
    if file.read(&mut [0]).ok()? != 0 || checksum(name, header[0], &body).as_ref() != &header[1..] {
        return None;
    }
    Some((mime.into(), body))
}

pub(super) fn write(scope: &str, key: &Key, mime: &str, body: &[u8], live: impl Fn() -> bool) {
    if !live() {
        return;
    }
    let Some(name) = name(scope, key) else { return };
    let root = match storage::open_default_existing(ROOT) {
        Err(Errno::NOENT) => storage::open_default(ROOT),
        result => result,
    };
    if let Ok(root) = root {
        let _ = write_at(root, &name, mime, body, live);
    }
}

// Charge replacements in full. Recount only when this conservative allowance
// runs out, once a day, or when another writer changed the directory.
struct Budget {
    dir: Stat,
    checked: i64,
    free: u64,
}

impl Budget {
    fn current(&self, dir: &Stat, at: i64) -> bool {
        (0..DAY).contains(&at.saturating_sub(self.checked))
            && self.dir.st_dev == dir.st_dev
            && self.dir.st_ino == dir.st_ino
            && self.dir.st_ctime == dir.st_ctime
            && self.dir.st_ctime_nsec == dir.st_ctime_nsec
    }
}

fn write_at(
    root: OwnedFd,
    name: &str,
    mime: &str,
    body: &[u8],
    live: impl Fn() -> bool,
) -> io::Result<()> {
    let tag = match mime {
        "image/png" => b'p',
        "image/jpeg" => b'j',
        _ => return Err(Errno::INVAL.into()),
    };
    if body.is_empty() || body.len() > MAX_BODY {
        return Err(Errno::INVAL.into());
    }
    let digest = checksum(name, tag, body);
    CATALOG.write(root, name, HEADER + body.len(), live, |mut file| {
        file.write_all(&[tag])?;
        file.write_all(digest.as_ref())?;
        file.write_all(body)
    })
}

impl Store {
    fn write(
        &self,
        directory: OwnedFd,
        name: &str,
        size: usize,
        live: impl Fn() -> bool,
        write: impl FnOnce(File) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut budget = self.budget.lock().map_err(|_| Errno::IO)?;
        // Drop the flock descriptor before unlocking the in-process writer,
        // including on failure. Cover and banner may finish together.
        let root = directory;
        lock(&root, name)?;
        let dir = fs::fstat(&root)?;
        let at = now();
        let cost = (size as u64).max(self.min_charge);
        let (checked, free) = match budget.take() {
            Some(b) if b.current(&dir, at) && b.free >= cost => (b.checked, b.free),
            _ => (at, sweep(&root, at, self)?),
        };
        replace(&root, name, live, write)?;
        if self.durable {
            fs::fsync(&root)?;
        }
        *budget = Some(Budget {
            dir: fs::fstat(&root)?,
            checked,
            free: free - cost,
        });
        Ok(())
    }
}

fn lock(root: &OwnedFd, name: &str) -> io::Result<()> {
    fs::flock(root, FlockOperation::NonBlockingLockExclusive)?;
    for path in [name, STAGE] {
        match fs::statat(root, path, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) if !private(&s) => return Err(Errno::PERM.into()),
            Ok(_) if path == STAGE => fs::unlinkat(root, STAGE, AtFlags::empty())?,
            Ok(_) | Err(Errno::NOENT) => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn replace(
    root: &OwnedFd,
    name: &str,
    live: impl Fn() -> bool,
    write: impl FnOnce(File) -> io::Result<()>,
) -> io::Result<()> {
    let fd = fs::openat(
        root,
        STAGE,
        FILE_FLAGS | OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
        PRIVATE_FILE,
    )?;
    let publish = || -> io::Result<()> {
        if !private(&fs::fstat(&fd)?) {
            return Err(Errno::PERM.into());
        }
        write(File::from(fd))?;
        // Serialize only the publication point with mode changes and logout.
        let _publication = crate::playlist_pin_store::PUBLICATION_GATE.lock().unwrap();
        if !live() {
            return Err(Errno::CANCELED.into());
        }
        fs::renameat(root, STAGE, root, name)?;
        Ok(())
    };
    if let Err(e) = publish() {
        let _ = fs::unlinkat(root, STAGE, AtFlags::empty());
        return Err(e);
    }
    Ok(())
}

// One flat directory across scopes. Leave headroom for a batch of writes
// rather than walking every file for each new cover in a full cache.
fn sweep(root: &OwnedFd, at: i64, store: &Store) -> io::Result<u64> {
    let mut used = 0;
    let mut files = Vec::new();
    let mut buffer = [MaybeUninit::uninit(); 8192];
    let mut entries = RawDir::new(root, &mut buffer);
    while let Some(entry) = entries.next() {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if !storage::hex_digest(name) {
            continue;
        }
        let s = fs::statat(root, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if !private(&s) {
            continue;
        }
        if !(store.usable)(&s, at) || files.len() >= (store.capacity / store.min_charge) as usize {
            fs::unlinkat(root, name, AtFlags::empty())?;
            continue;
        }
        let size = (s.st_size as u64).max(store.min_charge);
        used += size;
        files.push((s.st_mtime, s.st_mtime_nsec, name.to_owned(), size));
    }
    if used > store.capacity * 3 / 4 {
        files.sort_unstable();
        for (_, _, name, size) in files {
            fs::unlinkat(root, name.as_str(), AtFlags::empty())?;
            used -= size;
            if used <= store.capacity * 3 / 4 {
                break;
            }
        }
    }
    Ok(store.capacity - used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::catalog::CatalogKind::{Album, Track};
    use std::{
        fs as stdfs,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink},
        path::PathBuf,
        time::{Duration, SystemTime},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = stdfs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("spofify-artwork-{}", uuid::Uuid::new_v4()));
            stdfs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }

        fn root(&self) -> OwnedFd {
            storage::open_private(&self.0).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            stdfs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn playlist_files_bind_account_revision_and_kind_without_expiring_absence() {
        use ArtworkKind::*;
        let f = Fixture::new();
        let key = |scope, revision, kind| PlaylistFile::new(scope, "list", revision, kind);
        let cover = key("alice", 1, Cover);
        let banner = key("alice", 1, Banner);
        cover.write_at(f.root(), b"image", || true).unwrap();
        banner.write_at(f.root(), b"", || true).unwrap();
        for file in [&cover, &banner] {
            File::open(f.0.join(&file.name))
                .unwrap()
                .set_modified(UNIX_EPOCH)
                .unwrap();
        }
        assert_eq!(
            sweep(&f.root(), now(), &PLAYLISTS).unwrap(),
            PLAYLISTS.capacity - 2 * PLAYLISTS.min_charge
        );
        assert_eq!(cover.read_at(&f.root()).unwrap(), b"image");
        assert_eq!(banner.read_at(&f.root()).unwrap(), b"");
        for kind in [Cover, Banner] {
            assert!(key("alice", 2, kind).read_at(&f.root()).is_none());
            assert!(key("bob", 1, kind).read_at(&f.root()).is_none());
        }
        let fresh = key("alice", 2, Cover);
        fresh.write_at(f.root(), b"new", || true).unwrap();
        assert!(cover.write_at(f.root(), b"late", || false).is_err());
        assert!(cover.read_at(&f.root()).is_none());
        assert_eq!(fresh.read_at(&f.root()).unwrap(), b"new");
        stdfs::write(f.0.join(&fresh.name), [0; 32]).unwrap();
        assert!(fresh.read_at(&f.root()).is_none());
        assert_eq!(stdfs::read_dir(&f.0).unwrap().count(), 2);
    }

    #[test]
    fn files_bind_scope_kind_exact_id_and_contents() {
        let f = Fixture::new();
        let scope = "a".repeat(64);
        let key = Key(Track, " A%2f ".into());
        let file = name(&scope, &key).unwrap();
        let other = name(&"b".repeat(64), &key).unwrap();
        assert!(storage::hex_digest(&file));
        assert_ne!(file, other);
        assert_ne!(file, name(&scope, &Key(Album, key.1.clone())).unwrap());
        assert_ne!(file, name(&scope, &Key(Track, "A%2f".into())).unwrap());
        assert!(name("../", &key).is_none());

        write_at(f.root(), &file, "image/jpeg", b"old", || true).unwrap();
        assert!(write_at(f.root(), &file, "image/png", b"retired", || false).is_err());
        assert!(!f.0.join(STAGE).exists());
        let path = f.0.join(&file);
        let mut old = File::open(&path).unwrap();
        write_at(f.root(), &file, "image/png", b"new", || true).unwrap();
        let mut bytes = Vec::new();
        old.read_to_end(&mut bytes).unwrap();
        assert_eq!(&bytes[HEADER..], b"old");
        assert_eq!(
            read_at(&f.root(), &file).unwrap(),
            ("image/png".into(), b"new".to_vec())
        );
        stdfs::copy(&path, f.0.join(&other)).unwrap();
        assert!(read_at(&f.root(), &other).is_none());
        bytes[HEADER] ^= 1;
        stdfs::write(&path, bytes).unwrap();
        assert!(read_at(&f.root(), &file).is_none());
    }

    #[test]
    fn rejects_unsafe_entries_and_limits_encoded_bytes() {
        let f = Fixture::new();
        let file = "a".repeat(64);
        let path = f.0.join(&file);
        let save = |bytes: &[u8]| write_at(f.root(), &file, "image/png", bytes, || true);
        assert!(save(&[]).is_err());
        assert!(save(&vec![0; MAX_BODY + 1]).is_err());
        save(b"safe").unwrap();
        let target = f.0.join("target");
        stdfs::rename(&path, &target).unwrap();
        symlink(&target, &path).unwrap();
        assert!(read_at(&f.root(), &file).is_none());
        assert!(save(b"bad").is_err());
        stdfs::remove_file(&path).unwrap();
        stdfs::hard_link(&target, &path).unwrap();
        assert!(read_at(&f.root(), &file).is_none());
        stdfs::remove_file(&target).unwrap();
        symlink(&path, f.0.join(STAGE)).unwrap();
        assert!(save(b"bad").is_err());
        assert_eq!(read_at(&f.root(), &file).unwrap().1, b"safe");
        stdfs::set_permissions(&path, stdfs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_at(&f.root(), &file).is_none());
    }

    #[test]
    fn expired_entries_miss_and_a_full_cache_evicts_oldest_in_batches() {
        let f = Fixture::new();
        let expired = "a".repeat(64);
        write_at(f.root(), &expired, "image/png", b"stale", || true).unwrap();
        let path = f.0.join(&expired);
        File::open(&path).unwrap().set_modified(UNIX_EPOCH).unwrap();
        assert!(read_at(&f.root(), &expired).is_none());

        // Sparse files exercise the real global budget without writing 128 MiB.
        let count = CAPACITY / MAX_BODY as u64;
        let base = SystemTime::now() - Duration::from_secs(count);
        for i in 0..count {
            let file = File::options()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(f.0.join(format!("{i:064x}")))
                .unwrap();
            file.set_len(MAX_BODY as u64).unwrap();
            file.set_modified(base + Duration::from_secs(i)).unwrap();
        }
        assert_eq!(sweep(&f.root(), now(), &CATALOG).unwrap(), CAPACITY / 4);
        assert!(!path.exists());
        for i in 0..count {
            assert_eq!(f.0.join(format!("{i:064x}")).exists(), i >= count / 4);
        }
    }
}
