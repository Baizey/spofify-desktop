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
    pub fn key(&self) -> (&str, &str) {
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

#[derive(Serialize, Deserialize)]
pub(crate) struct Pending {
    pub receipt: Receipt,
    pub track: CatalogItem,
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
    fn play_name(&self, receipt: &Receipt) -> String {
        let digest = ring::digest::digest(&ring::digest::SHA256, receipt.event_id.as_bytes());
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
            if !name.strip_prefix(&prefix).is_some_and(storage::hex_digest) {
                continue;
            }
            match Self::read_value::<Pending>(root, name) {
                Ok(play) if play.valid() && self.play_name(&play.receipt) == name => {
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
        Self::write_value(root, play, |stage| {
            let _publication = super::PUBLICATION_GATE.lock().unwrap();
            if !live() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // Never replace an earlier qualification, even after a restart.
            fs::linkat(
                root,
                stage,
                root,
                self.play_name(&play.receipt),
                AtFlags::empty(),
            )?;
            fs::unlinkat(root, stage, AtFlags::empty())?;
            Ok(())
        })
    }

    pub fn play_directory() -> io::Result<OwnedFd> {
        Ok(storage::open_default_existing(ROOT)?)
    }

    /// Check the current grant and epoch under PUBLICATION_GATE for the unlink
    /// only; sync the directory outside all reader and publication locks.
    pub fn unlink_play(&self, root: &OwnedFd, receipt: &Receipt) -> io::Result<()> {
        Ok(fs::unlinkat(
            root,
            self.play_name(receipt),
            AtFlags::empty(),
        )?)
    }
}
