//! Recent is a read projection, never a socket reducer or playback grant.
use std::{collections::HashSet, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use tokio::{task::JoinHandle, time::Instant};

use crate::{
    api::{
        ApiError, Session,
        library::{HistoryEntry, WireHistory},
    },
    desk::Access,
};

pub(crate) const PATH: &str = "/api/me/history/v1/recent";
const LIMIT: usize = 100;
const COALESCE: Duration = Duration::from_millis(250);
const RETRIES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Envelope {
    items: Vec<WireHistory>,
}

impl Envelope {
    pub(crate) fn project(self, invalid: ApiError) -> Result<Vec<HistoryEntry>, ApiError> {
        if self.items.len() > LIMIT {
            return Err(invalid);
        }
        let mut tracks = HashSet::new();
        let mut events = HashSet::new();
        let mut prior = None;
        let mut items = Vec::with_capacity(self.items.len());
        for wire in self.items {
            let item = wire.project()?;
            let at = timestamp(&item)
                .filter(|at| at.offset() == UtcOffset::UTC)
                .ok_or(invalid)?;
            if prior.is_some_and(|prior| prior < at)
                || !tracks.insert(item.track.id.clone())
                || !events.insert((origin(&item).to_owned(), item.id.clone()))
            {
                return Err(invalid);
            }
            prior = Some(at);
            items.push(item);
        }
        Ok(items)
    }
}

#[cfg(test)]
#[path = "history_recent_tests.rs"]
mod tests;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Retained {
    pub items: Option<Arc<Vec<HistoryEntry>>>,
    // Matches the durable clear marker before any cached server rows may load.
    pub clear: Option<String>,
}

fn timestamp(item: &HistoryEntry) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(&item.played_at, &Rfc3339).ok()
}

fn origin(item: &HistoryEntry) -> &str {
    item.origin.as_deref().unwrap_or("online")
}

fn event_key(item: &HistoryEntry) -> (&str, &str) {
    (origin(item), &item.id)
}

pub(crate) fn rows(
    complete: Option<&[HistoryEntry]>,
    live: &[HistoryEntry],
    local: &[HistoryEntry],
) -> Vec<HistoryEntry> {
    let authoritative: std::collections::HashMap<_, _> =
        live.iter().map(|item| (event_key(item), item)).collect();
    let mut events = HashSet::new();
    // Preserve the feed's ordering for equal timestamps, but prefer the
    // accepted account row for the exact event before comparing timestamps.
    let mut entries: Vec<_> = complete
        .unwrap_or_default()
        .iter()
        .chain(live)
        .chain(local)
        .filter(|item| events.insert(event_key(item)))
        .map(|item| authoritative.get(&event_key(item)).copied().unwrap_or(item))
        .collect();
    entries.sort_by_cached_key(|item| std::cmp::Reverse(timestamp(item)));
    let mut tracks = HashSet::new();
    entries
        .into_iter()
        .filter(|item| tracks.insert(item.track.id.as_str()))
        .take(LIMIT)
        .cloned()
        .collect()
}

/// One cancellable reader for the visible History visit. The socket supplies
/// invalidations, not a prerequisite for REST. A fixed window (not trailing
/// debounce) coalesces bursts without starving a busy feed.
#[derive(Default)]
pub(crate) struct Reader(Option<(Session, u64, JoinHandle<()>)>);

impl Reader {
    pub(crate) fn update(&mut self, access: Option<&Access>) {
        self.update_with(
            access,
            |a| async move { a.api.history_recent(&a.session).await },
        );
    }

    pub(crate) fn update_with<F, Fut>(&mut self, access: Option<&Access>, fetch: F)
    where
        F: Fn(Access) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<HistoryEntry>, ApiError>> + Send + 'static,
    {
        let wanted =
            access.filter(|a| !a.offline && !a.session.is_offline() && !a.session.is_expired());
        if let Some((session, epoch, task)) = &self.0 {
            if wanted.is_some_and(|a| a.epoch == *epoch && a.session.same_grant(session))
                && !task.is_finished()
            {
                return;
            }
            task.abort();
            self.0 = None;
        }
        if let Some(access) = wanted {
            self.0 = Some((
                access.session.clone(),
                access.epoch,
                tokio::spawn(read_visible(access.clone(), fetch)),
            ));
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some((_, _, task)) = &self.0 {
            task.abort();
        }
    }
}

async fn read_visible<Fut>(access: Access, fetch: impl Fn(Access) -> Fut)
where
    Fut: Future<Output = Result<Vec<HistoryEntry>, ApiError>>,
{
    let mut mode = access.session.network_changes();
    let generation = *mode.borrow_and_update();
    let mut changes = access.personal.changes();
    tokio::select! {
        biased;
        _ = mode.changed() => (),
        _ = async {
            let mut deadline = Instant::now() + COALESCE;
            'refresh: loop {
                tokio::time::sleep_until(deadline).await;
                let Some((revision, clear)) = access.personal.history_stamp(&access, generation) else { return; };
                let mut retries = RETRIES.into_iter();
                loop {
                    let retry = match fetch(access.clone()).await {
                        Ok(items) => {
                            access.personal.publish_history(&access, generation, clear.as_deref(), items);
                            None
                        }
                        Err(error) if error.can_retry_offline_read() => retries.next(),
                        Err(_) => None,
                    };
                    let retry_at = retry.map(|delay| Instant::now() + delay);
                    loop {
                        let Some((latest, _)) = access.personal.history_stamp(&access, generation) else { return; };
                        if latest != revision {
                            deadline = Instant::now() + COALESCE;
                            continue 'refresh;
                        }
                        tokio::select! {
                            biased;
                            result = changes.changed() => if result.is_err() { return; },
                            _ = async {
                                match retry_at {
                                    Some(wake) => tokio::time::sleep_until(wake).await,
                                    None => std::future::pending().await,
                                }
                            } => break,
                        }
                    }
                }
            }
        } => (),
    }
}
