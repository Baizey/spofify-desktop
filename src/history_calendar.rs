//! Device-zone History rankings, independent of Recent reads and playback.
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Datelike, FixedOffset, Local, Locale, NaiveDate, NaiveDateTime, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use tokio::task::JoinHandle;

use crate::{
    api::catalog::{CatalogItem, CatalogKind, WireItem},
    api::{ApiError, Session},
    desk::Access,
};

#[cfg(test)]
#[path = "history_calendar_tests.rs"]
mod tests;

pub(crate) const TOP_PATH: &str = "/api/me/history/v1/top";
const RETRIES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];
const CACHE_BUCKETS: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Zone {
    wire: String,
    clock: Clock,
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum Clock {
    Iana(Tz),
    Fixed(FixedOffset),
}

impl Zone {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let clock = if let Ok(zone) = text.parse::<Tz>() {
            Clock::Iana(zone)
        } else {
            let digits = |s: &[u8]| s.iter().all(u8::is_ascii_digit);
            let bytes = text.as_bytes();
            if bytes.len() != 6
                || !matches!(bytes[0], b'+' | b'-')
                || bytes[3] != b':'
                || !digits(&bytes[1..3])
                || !digits(&bytes[4..6])
            {
                return None;
            }
            let hours = text[1..3].parse::<i32>().ok()?;
            let minutes = text[4..6].parse::<i32>().ok()?;
            if minutes >= 60 || hours * 60 + minutes > 14 * 60 {
                return None;
            }
            let sign = if bytes[0] == b'-' { -1 } else { 1 };
            Clock::Fixed(FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))?)
        };
        Some(Self {
            wire: text.into(),
            clock,
        })
    }

    pub(crate) fn device() -> Self {
        if let Ok(name) = iana_time_zone::get_timezone()
            && let Some(zone) = Self::parse(&name)
        {
            return zone;
        }
        let seconds = Local::now().offset().local_minus_utc();
        let minute = seconds.unsigned_abs() / 60;
        let sign = if seconds < 0 { '-' } else { '+' };
        Self::parse(&format!("{sign}{:02}:{:02}", minute / 60, minute % 60))
            .unwrap_or_else(|| Self::parse("UTC").expect("UTC timezone"))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.wire
    }

    fn local_time(&self, now: DateTime<Utc>) -> NaiveDateTime {
        match self.clock {
            Clock::Iana(zone) => now.with_timezone(&zone).naive_local(),
            Clock::Fixed(zone) => now.with_timezone(&zone).naive_local(),
        }
    }

    pub(crate) fn date(&self, now: DateTime<Utc>) -> NaiveDate {
        self.local_time(now).date()
    }

    pub(crate) fn played_at(&self, value: &str) -> Option<String> {
        let instant = DateTime::parse_from_rfc3339(value)
            .ok()?
            .with_timezone(&Utc);
        Some(
            self.local_time(instant)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    #[default]
    Tracks,
    Artists,
    Albums,
    Genres,
}
impl Kind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Tracks => "tracks",
            Self::Artists => "artists",
            Self::Albums => "albums",
            Self::Genres => "genres",
        }
    }
    fn catalog(self) -> Option<CatalogKind> {
        Some(match self {
            Self::Tracks => CatalogKind::Track,
            Self::Artists => CatalogKind::Artist,
            Self::Albums => CatalogKind::Album,
            Self::Genres => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Leaf {
    #[default]
    Top,
    Year,
    Month,
}
impl Leaf {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "top" => Self::Top,
            "year" => Self::Year,
            "month" => Self::Month,
            _ => return None,
        })
    }
    fn name(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Year => "year",
            Self::Month => "month",
        }
    }
    fn current(self, date: NaiveDate) -> i32 {
        let year = date.year().clamp(1, 9998) - 1;
        if self == Self::Year {
            year
        } else {
            year * 12 + date.month0() as i32
        }
    }
    fn index(self, s: &str) -> Option<i32> {
        if !valid_period(s) || s == "all" || (self == Self::Year) != (s.len() == 4) {
            return None;
        }
        let year = s.get(..4)?.parse::<i32>().ok()? - 1;
        Some(if self == Self::Year {
            year
        } else {
            year * 12 + s[5..].parse::<i32>().ok()? - 1
        })
    }
    fn period(self, index: i32) -> String {
        match self {
            Self::Top => "all".into(),
            Self::Year => format!("{:04}", index + 1),
            Self::Month => format!("{:04}-{:02}", index / 12 + 1, index % 12 + 1),
        }
    }
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireTop {
    pub(crate) artist_id: Option<String>,
    period: String,
    kind: Kind,
    time_zone: String,
    #[serde(default, deserialize_with = "present")]
    start_at: Option<String>,
    #[serde(default, deserialize_with = "present")]
    end_at: Option<String>,
    as_of: String,
    total_plays: u64,
    items: Vec<WireRank>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireRank {
    id: String,
    name: String,
    plays: u64,
    item: Option<WireItem>,
    #[serde(default)]
    metadata_missing: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rank {
    pub id: String,
    pub name: String,
    pub plays: u64,
    pub item: Option<CatalogItem>,
    pub metadata_missing: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) bounds: Option<(OffsetDateTime, OffsetDateTime)>,
    pub total: u64,
    pub items: Vec<Rank>,
}

pub(crate) fn valid_period(period: &str) -> bool {
    if period == "all" {
        return true;
    }
    let (year, month) = period
        .split_once('-')
        .map_or((period, None), |(y, m)| (y, Some(m)));
    let digits = |s: &str, len: usize| s.len() == len && s.bytes().all(|c| c.is_ascii_digit());
    digits(year, 4)
        && (1..=9998).contains(&year.parse::<u16>().unwrap_or(0))
        && month.is_none_or(|m| digits(m, 2) && (1..=12).contains(&m.parse::<u8>().unwrap_or(0)))
}

impl WireTop {
    pub(crate) fn project(self, period: &str, kind: Kind, zone: &Zone) -> Option<Snapshot> {
        let utc = |s: &str| {
            OffsetDateTime::parse(s, &Rfc3339)
                .ok()
                .filter(|d| d.offset() == UtcOffset::UTC)
        };
        if self.period != period
            || self.kind != kind
            || self.time_zone != zone.as_str()
            || self.items.len() > 100
        {
            return None;
        }
        let bounds = match (period, self.start_at.as_deref(), self.end_at.as_deref()) {
            ("all", None, None) => None,
            (p, Some(start), Some(end)) if p != "all" => {
                let (start, end) = (utc(start)?, utc(end)?);
                if start >= end {
                    return None;
                }
                Some((start, end))
            }
            _ => return None,
        };
        utc(&self.as_of)?;
        let mut ids = HashSet::new();
        let mut items = Vec::with_capacity(self.items.len());
        for rank in self.items {
            if rank.id.is_empty()
                || rank.id.len() > 1024
                || rank.id.chars().any(char::is_control)
                || rank.name.len() > 1024
                || rank.name.chars().any(char::is_control)
                || rank.plays == 0
                || rank.plays > self.total_plays
                || !ids.insert(rank.id.clone())
                || rank.metadata_missing && (kind == Kind::Genres || rank.item.is_some())
            {
                return None;
            }
            let item = if let Some(item) = rank.item {
                let item = item.project(Some(kind.catalog()?), false, false).ok()?;
                if item.id != rank.id {
                    return None;
                }
                Some(item)
            } else {
                None
            };
            items.push(Rank {
                id: rank.id,
                name: rank.name,
                plays: rank.plays,
                item,
                metadata_missing: rank.metadata_missing,
            });
        }
        Some(Snapshot {
            bounds,
            total: self.total_plays,
            items,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    period: String,
    zone: Zone,
    kind: Kind,
}
#[derive(Default)]
struct Cache(VecDeque<(Key, Arc<Snapshot>)>);
impl Cache {
    fn put(&mut self, key: Key, snapshot: Snapshot) {
        self.0.retain(|(old, _)| *old != key);
        self.0.push_front((key, Arc::new(snapshot)));
        self.0.truncate(CACHE_BUCKETS);
    }
    fn get(&self, key: &Key) -> Option<Arc<Snapshot>> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, data)| data.clone())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct View {
    pub scope: String,
    pub leaf: &'static str,
    pub period: String,
    pub period_compact: String,
    pub period_key: String,
    pub latest: String,
    pub can_previous: bool,
    pub can_next: bool,
    pub kind: &'static str,
    pub message: &'static str,
    pub data: Option<Arc<Snapshot>>,
}

#[derive(PartialEq, Eq)]
struct Account(u64, String, String);
struct Online(Session, u64);
type Outcome = Result<Snapshot, ApiError>;

pub(crate) struct Calendar {
    account: Option<Account>,
    online: Option<Online>,
    clear: Option<String>,
    leaf: Leaf,
    last_calendar: Option<Leaf>,
    past_year: Option<i32>,
    past_month: Option<i32>,
    kind: Kind,
    zone: Zone,
    locale: Locale,
    cache: Cache,
    key: Option<Key>,
    worked: Option<(Key, u64)>,
    task: Option<(Key, u64, JoinHandle<Outcome>)>,
    done: Option<Outcome>,
    unavailable: bool,
    failed: bool,
    serial: u64,
}
impl Default for Calendar {
    fn default() -> Self {
        let locale = sys_locale::get_locale()
            .and_then(|tag| tag.split('.').next()?.replace('-', "_").parse().ok())
            .unwrap_or(Locale::en_US);
        Self {
            account: None,
            online: None,
            clear: None,
            leaf: Leaf::Top,
            last_calendar: None,
            past_year: None,
            past_month: None,
            kind: Kind::Tracks,
            zone: Zone::parse("UTC").unwrap(),
            locale,
            cache: Cache::default(),
            key: None,
            worked: None,
            task: None,
            done: None,
            unavailable: false,
            failed: false,
            serial: 0,
        }
    }
}
impl Drop for Calendar {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn read_bounded<F: std::future::Future<Output = Outcome>>(
    mut fetch: impl FnMut() -> F,
) -> Outcome {
    for delay in RETRIES {
        match fetch().await {
            Err(e) if e.can_retry_offline_read() => tokio::time::sleep(delay).await,
            result => return result,
        }
    }
    fetch().await
}

impl Calendar {
    fn cancel(&mut self) {
        if let Some((_, _, handle)) = self.task.take() {
            handle.abort();
        }
        self.done = None;
    }

    fn period_at(&self, now: DateTime<Utc>) -> (i32, i32) {
        let current = self.leaf.current(self.zone.date(now));
        let past = if self.leaf == Leaf::Year {
            self.past_year
        } else {
            self.past_month
        };
        (past.unwrap_or(current).min(current), current)
    }

    fn switch_leaf(&mut self, leaf: Leaf, now: DateTime<Utc>) {
        let date = self.zone.date(now);
        if leaf != Leaf::Top && self.last_calendar != Some(leaf) {
            match (self.last_calendar, leaf) {
                (Some(Leaf::Month), Leaf::Year) => {
                    let year = self.past_month.unwrap_or_else(|| Leaf::Month.current(date)) / 12;
                    self.past_year = (year < Leaf::Year.current(date)).then_some(year);
                }
                (Some(Leaf::Year), Leaf::Month) => {
                    self.past_month = self
                        .past_year
                        .filter(|y| *y < Leaf::Year.current(date))
                        .map(|year| year * 12 + 11);
                }
                _ => {}
            }
            self.last_calendar = Some(leaf);
        }
        self.leaf = leaf;
    }

    pub(crate) fn sync(
        &mut self,
        access: Option<&Access>,
        active: Option<Leaf>,
        zone: &Zone,
    ) -> View {
        self.sync_at(access, active, zone, SystemTime::now().into())
    }

    fn sync_at(
        &mut self,
        access: Option<&Access>,
        active: Option<Leaf>,
        zone: &Zone,
        now: DateTime<Utc>,
    ) -> View {
        let access = access.and_then(|a| {
            a.api
                .authenticated_account(&a.session)
                .ok()
                .map(|(origin, id)| (a, origin, id))
        });
        let account = access.map(|(a, origin, id)| (a.epoch, origin, id));
        if self
            .account
            .as_ref()
            .map(|Account(epoch, origin, id)| (*epoch, origin.as_str(), id.as_str()))
            != account
        {
            let serial = self.serial.wrapping_add(1);
            *self = Self::default();
            self.account =
                account.map(|(epoch, origin, id)| Account(epoch, origin.into(), id.into()));
            self.serial = serial;
        }
        let stamp = access.and_then(|(a, _, _)| {
            let mode = *a.session.network_changes().borrow();
            let (clear, revision) = a.personal.history_calendar_stamp(a, mode)?;
            Some((a, mode, clear, revision))
        });
        if let Some((_, _, clear, _)) = &stamp
            && *clear != self.clear
        {
            self.clear.clone_from(clear);
            self.cancel();
            self.cache.0.clear();
            self.worked = None;
            self.serial = self.serial.wrapping_add(1);
        }
        let wanted = stamp
            .as_ref()
            .and_then(|(a, mode, _, rev)| Some((*a, *mode, (*rev)?)))
            .filter(|_| active.is_some());
        if self.online.as_ref().is_some_and(|Online(session, stamp)| {
            !wanted.is_some_and(|(a, mode, _)| mode == *stamp && a.session.same_grant(session))
        }) {
            self.cancel();
            self.online = None;
        }
        if let Some((a, mode, _)) = wanted.filter(|_| self.online.is_none()) {
            self.online = Some(Online(a.session.clone(), mode));
            self.worked = None;
        }
        self.zone.clone_from(zone);
        if let Some(leaf) = active {
            self.switch_leaf(leaf, now);
        }
        if matches!(active, None | Some(Leaf::Top)) {
            self.last_calendar = None;
        }
        let (period, current) = self.period_at(now);
        let key = Key {
            period: self.leaf.period(period),
            zone: zone.clone(),
            kind: self.kind,
        };
        if self.key.as_ref() != Some(&key) {
            self.cancel();
            self.key = Some(key.clone());
            self.failed = false;
            self.serial = self.serial.wrapping_add(1);
        }
        if let Some(result) = self.done.take()
            && let Some((key, rev, _)) = self.task.take()
        {
            self.worked = Some((key.clone(), rev));
            match result {
                Ok(data) => {
                    self.cache.put(key, data);
                    self.failed = false;
                }
                Err(e) if e.status == 404 => self.unavailable = true,
                Err(_) => self.failed = true,
            }
        }
        if let Some((a, _, revision)) = wanted
            && !self.unavailable
            && self.task.is_none()
            && self
                .worked
                .as_ref()
                .is_none_or(|(old, r)| *old != key || *r != revision)
        {
            let (a, request) = (a.clone(), key.clone());
            self.task = Some((
                key.clone(),
                revision,
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    read_bounded(|| {
                        a.api
                            .history_top(&a.session, &request.period, request.kind, &request.zone)
                    })
                    .await
                }),
            ));
        }
        let data = stamp
            .as_ref()
            .filter(|_| !self.unavailable)
            .and_then(|_| self.cache.get(&key));
        let message = if self.unavailable {
            "Rankings unavailable"
        } else if let Some(data) = &data {
            if data.total == 0 {
                "No plays"
            } else if data.items.is_empty() {
                "No ranked results"
            } else {
                ""
            }
        } else if access.is_none() {
            ""
        } else if access.is_some_and(|(a, _, _)| a.offline || a.session.is_offline()) {
            "Rankings aren’t saved offline"
        } else if self.failed && self.task.is_none() {
            "Couldn’t load rankings"
        } else {
            "Loading…"
        };
        let label = |compact| {
            if self.leaf != Leaf::Month {
                return key.period.clone();
            }
            let date =
                NaiveDate::from_ymd_opt(period / 12 + 1, (period % 12 + 1) as u32, 1).unwrap();
            let format = match self.locale {
                Locale::ja_JP | Locale::zh_CN | Locale::zh_HK | Locale::zh_TW => "%Y年%-m月",
                Locale::ko_KR => "%Y년 %-m월",
                _ if compact => "%b %Y",
                _ => "%B %Y",
            };
            date.format_localized(format, self.locale).to_string()
        };
        View {
            scope: self.serial.to_string(),
            leaf: self.leaf.name(),
            period: label(false),
            period_compact: label(true),
            period_key: key.period,
            latest: self.leaf.period(current),
            can_previous: period > 0,
            can_next: period < current,
            kind: self.kind.as_str(),
            message,
            data,
        }
    }

    pub(crate) async fn wait(&mut self) -> Option<Outcome> {
        match &mut self.task {
            Some((_, _, handle)) => handle.await.ok(),
            None => std::future::pending().await,
        }
    }
    pub(crate) fn complete(&mut self, result: Option<Outcome>) {
        if result.is_none() {
            self.cancel();
            self.failed = true;
        }
        self.done = result;
    }
    pub(crate) fn select(&mut self, op: &str, value: &str) {
        self.select_at(op, value, SystemTime::now().into());
    }
    fn select_at(&mut self, op: &str, value: &str, now: DateTime<Utc>) {
        if op == "kind" {
            self.kind = match value {
                "tracks" => Kind::Tracks,
                "artists" => Kind::Artists,
                "albums" => Kind::Albums,
                "genres" => Kind::Genres,
                _ => return,
            };
        } else if self.leaf != Leaf::Top {
            let (selected, current) = self.period_at(now);
            let target = match (op, value) {
                ("period", "previous") => selected.saturating_sub(1).max(0),
                ("period", "next") => (selected + 1).min(current),
                ("jump", value) => match self.leaf.index(value) {
                    Some(i) if i <= current => i,
                    _ => return,
                },
                _ => return,
            };
            let past = if self.leaf == Leaf::Year {
                &mut self.past_year
            } else {
                &mut self.past_month
            };
            *past = (target < current).then_some(target);
        }
    }
}
