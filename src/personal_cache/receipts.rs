//! One immutable file per qualified play. No size/age limit and no coupling to
//! rolling display windows or the asynchronous, coalescing projection writer.
use std::{io, mem::MaybeUninit};

use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, RawDir},
};
use serde::{Deserialize, Serialize};

use super::{ROOT, Scope};
use crate::{
    api::{catalog::CatalogItem, library::HistoryEntry},
    storage,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Qualification {
    pub occurred_at_ms: u64,
    pub progressed_ms: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Origin {
    Offline,
    Online,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Receipt {
    pub event_id: String,
    track_id: String,
    origin: Origin,
    pub occurred_at_ms: u64,
    elapsed_ms: u64,
    progressed_ms: u64,
}

impl Receipt {
    pub fn key(&self) -> (&'static str, &str) {
        let origin = match self.origin {
            Origin::Offline => "offline",
            Origin::Online => "online",
        };
        (origin, &self.event_id)
    }

    fn valid(&self) -> bool {
        let valid_id = |id: &str, max| {
            !id.is_empty()
                && id.len() <= max
                && id.trim() == id
                && !id.chars().any(char::is_control)
        };
        valid_id(&self.event_id, 128)
            && valid_id(&self.track_id, 512)
            && (self.origin == Origin::Offline
                || self
                    .event_id
                    .strip_prefix("v3:")
                    .is_some_and(storage::hex_digest))
            && self.progressed_ms > 30_000
            && self.progressed_ms <= self.elapsed_ms
            && self.elapsed_ms <= self.occurred_at_ms
            && i64::try_from(self.occurred_at_ms)
                .ok()
                .and_then(chrono::DateTime::from_timestamp_millis)
                .is_some()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Pending {
    pub receipt: Receipt,
    pub track: CatalogItem,
    // The durable filename, not the immutable payload, tracks visibility.
    #[serde(skip)]
    pub confirmed: bool,
}

impl Pending {
    pub fn new(
        event_id: String,
        origin: Origin,
        evidence: Qualification,
        track: CatalogItem,
    ) -> Self {
        Self {
            receipt: Receipt {
                event_id,
                track_id: track.id.clone(),
                origin,
                occurred_at_ms: evidence.occurred_at_ms,
                elapsed_ms: evidence.progressed_ms,
                progressed_ms: evidence.progressed_ms,
            },
            track,
            confirmed: false,
        }
    }

    fn valid(&self) -> bool {
        self.receipt.valid() && self.receipt.track_id == self.track.id
    }

    pub fn split(self) -> (Receipt, HistoryEntry) {
        let entry = HistoryEntry {
            id: self.receipt.event_id.clone(),
            origin: Some(self.receipt.key().0.into()),
            played_at: chrono::DateTime::from_timestamp_millis(self.receipt.occurred_at_ms as i64)
                .expect("validated play timestamp")
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            received_at: None,
            metadata_missing: false,
            track: self.track,
        };
        (self.receipt, entry)
    }
}

impl Scope {
    fn play_name(&self, event: &str) -> String {
        let digest = ring::digest::digest(&ring::digest::SHA256, event.as_bytes());
        format!("{}.play.{}", self.0, storage::hex(digest.as_ref()))
    }

    pub fn pending(&self) -> Vec<Pending> {
        match storage::open_default_existing(ROOT)
            .map_err(io::Error::from)
            .and_then(|root| self.pending_at(&root))
        {
            Ok(plays) => plays,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("Unable to read pending plays: {error}");
                }
                Vec::new()
            }
        }
    }

    fn pending_at(&self, root: &OwnedFd) -> io::Result<Vec<Pending>> {
        let prefix = format!("{}.play.", self.0);
        let mut buffer = [MaybeUninit::uninit(); 4096];
        let mut files = RawDir::new(root, &mut buffer);
        let mut plays = Vec::new();
        while let Some(file) = files.next() {
            let file = file?;
            let Ok(name) = file.file_name().to_str() else {
                continue;
            };
            let unconfirmed = name.strip_suffix(".seen").unwrap_or(name);
            if !unconfirmed
                .strip_prefix(&prefix)
                .is_some_and(storage::hex_digest)
            {
                continue;
            }
            match Self::read_value::<Pending>(root, name) {
                Ok(mut play)
                    if play.valid() && self.play_name(&play.receipt.event_id) == unconfirmed =>
                {
                    play.confirmed = name != unconfirmed;
                    plays.push(play)
                }
                _ => eprintln!("Unable to read a pending play"),
            }
        }
        plays.sort_unstable_by_key(|p| p.receipt.occurred_at_ms);
        Ok(plays)
    }

    pub fn enqueue(&self, play: &Pending, live: impl FnOnce() -> bool) -> io::Result<()> {
        self.enqueue_at(&storage::open_default(ROOT)?, play, live)
    }

    fn enqueue_at(
        &self,
        root: &OwnedFd,
        play: &Pending,
        live: impl FnOnce() -> bool,
    ) -> io::Result<()> {
        if !play.valid() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let name = self.play_name(&play.receipt.event_id);
        let result = Self::write_value(root, play, |stage| {
            let _publication = super::PUBLICATION_GATE.lock().unwrap();
            if !live() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            // Never replace an earlier qualification, even after a restart.
            match fs::statat(root, format!("{name}.seen"), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
                Err(rustix::io::Errno::NOENT) => (),
                Err(error) => return Err(error.into()),
            }
            fs::linkat(root, stage, root, &name, AtFlags::empty())?;
            fs::unlinkat(root, stage, AtFlags::empty())?;
            Ok(())
        });
        if matches!(&result, Err(error) if error.kind() == io::ErrorKind::AlreadyExists)
            && Self::read_value::<Pending>(root, &name)
                .is_ok_and(|stored| stored.receipt == play.receipt)
        {
            // A transient error could have occurred in the directory sync
            // *after* publication. Accept only the exact original payload.
            return Ok(fs::fsync(root)?);
        }
        result
    }

    /// Server confirmation retires the display overlay even if the POST ACK
    /// was lost. Keep the original file for idempotent retry under a new name.
    /// A later durable clear fence also syncs these preceding renames.
    pub fn confirm_plays<'a>(&self, mut events: impl Iterator<Item = &'a str>) -> io::Result<()> {
        let root = Self::play_directory()?;
        let result = events.try_for_each(|id| {
            let name = self.play_name(id);
            match fs::renameat(&root, &name, &root, format!("{name}.seen")) {
                // A concurrent drain may already have confirmed or retired it.
                Err(rustix::io::Errno::NOENT) => Ok(()),
                result => result,
            }
        });
        tokio::task::spawn_blocking(move || {
            if let Err(error) = fs::fsync(root) {
                eprintln!("Unable to sync play confirmations: {error}");
            }
        });
        Ok(result?)
    }

    pub fn play_directory() -> io::Result<OwnedFd> {
        Ok(storage::open_default_existing(ROOT)?)
    }

    /// Check the current grant and epoch under PUBLICATION_GATE for the unlink
    /// only; sync the directory outside all reader and publication locks.
    pub fn unlink_play(&self, root: &OwnedFd, receipt: &Receipt) -> io::Result<()> {
        let name = self.play_name(&receipt.event_id);
        match fs::unlinkat(root, &name, AtFlags::empty()) {
            Err(rustix::io::Errno::NOENT) => Ok(fs::unlinkat(
                root,
                format!("{name}.seen"),
                AtFlags::empty(),
            )?),
            result => Ok(result?),
        }
    }
}
