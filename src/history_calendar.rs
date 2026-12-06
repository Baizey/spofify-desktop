//! Calendar rankings are account-scoped display data, independent of Recent and playback.
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Datelike, Locale, NaiveDate, Utc};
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
pub(crate) const PREFERENCES_PATH: &str = "/api/me/history/v1/preferences";
const RETRIES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];
const CACHE_BUCKETS: usize = 8;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Preferences {
    pub zone: Tz,
    pub revision: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WirePreferences {
    time_zone: String,
    revision: u64,
}
impl WirePreferences {
    pub(crate) fn project(self) -> Option<Preferences> {
        (1..=(1 << 53) - 1)
            .contains(&self.revision)
            .then_some(Preferences {
                zone: self.time_zone.parse().ok()?,
                revision: self.revision,
            })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireTop {
    period: String,
    kind: Kind,
    time_zone: String,
    start_at: String,
    end_at: String,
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
    zone: Tz,
    start: OffsetDateTime,
    end: OffsetDateTime,
    pub total: u64,
    pub items: Vec<Rank>,
}

pub(crate) fn valid_period(period: &str) -> bool {
    let (year, month) = period
        .split_once('-')
        .map_or((period, None), |(y, m)| (y, Some(m)));
    let digits = |s: &str, len| s.len() == len && s.bytes().all(|c| c.is_ascii_digit());
    digits(year, 4)
        && (1..=9998).contains(&year.parse::<u16>().unwrap_or(0))
        && month.is_none_or(|m| digits(m, 2) && (1..=12).contains(&m.parse::<u8>().unwrap_or(0)))
}

impl WireTop {
    pub(crate) fn project(self, period: &str, kind: Kind) -> Option<Snapshot> {
        let utc = |s: &str| {
            OffsetDateTime::parse(s, &Rfc3339)
                .ok()
                .filter(|d| d.offset() == UtcOffset::UTC)
        };
        let (start, end) = (utc(&self.start_at)?, utc(&self.end_at)?);
        if self.period != period || self.kind != kind || start >= end || self.items.len() > 100 {
            return None;
        }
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
            zone: self.time_zone.parse().ok()?,
            start,
            end,
            total: self.total_plays,
            items,
        })
    }
}

pub(crate) fn zones(query: &str) -> Vec<&'static str> {
    if query.len() > 128 {
        return Vec::new();
    }
    let query = query.trim().replace(' ', "_").to_ascii_lowercase();
    let mut list = chrono_tz::TZ_VARIANTS
        .iter()
        .map(|zone| zone.name())
        .filter_map(|name| {
            let lower = name.to_ascii_lowercase();
            let index = lower.find(&query)?;
            let common = name == "UTC" || name.contains('/') && !name.starts_with("Etc/");
            Some((
                (lower != query, name != "UTC", !common, index != 0, name),
                name,
            ))
        })
        .collect::<Vec<_>>();
    list.sort_unstable_by_key(|(key, _)| *key);
    list.into_iter().take(6).map(|(_, name)| name).collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Selection {
    year: bool,
    // A selected past bucket stays put across a clock rollover. None follows
    // the current month or year in the account's zone.
    past: Option<i32>,
    kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    period: String,
    zone: Tz,
    kind: Kind,
}

fn locale() -> Locale {
    let Some(tag) = sys_locale::get_locale() else {
        return Locale::en_US;
    };
    let tag = tag.split('.').next().unwrap_or(&tag).replace('-', "_");
    tag.parse()
        .or_else(|_| tag.split('_').next().unwrap_or_default().parse())
        .or_else(|_| {
            // chrono's POSIX locale set has few bare language tags. Use a matching
            // regional locale where the OS supplies only a language (e.g. "fr").
            let language = tag.split('_').next().unwrap_or_default();
            let region = match language {
                "en" => "US",
                "ja" => "JP",
                "ko" => "KR",
                "zh" => "CN",
                "uk" => "UA",
                "sv" => "SE",
                "cs" => "CZ",
                "da" => "DK",
                "el" => "GR",
                "he" => "IL",
                _ => return format!("{language}_{}", language.to_uppercase()).parse(),
            };
            format!("{language}_{region}").parse()
        })
        .unwrap_or(Locale::en_US)
}

impl Selection {
    fn current(self, now: DateTime<Utc>, zone: Tz) -> i32 {
        let local = now.with_timezone(&zone);
        let year = local.year().clamp(1, 9998) - 1;
        if self.year {
            year
        } else {
            year * 12 + local.month0() as i32
        }
    }

    fn selected(self, current: i32) -> i32 {
        self.past.unwrap_or(current).min(current)
    }

    fn step(&mut self, now: DateTime<Utc>, zone: Tz, delta: i32) {
        let current = self.current(now, zone);
        let target = (self.selected(current) + delta).clamp(0, current);
        self.past = (target < current).then_some(target);
    }

    fn set_unit(&mut self, year: bool, now: DateTime<Utc>, zone: Option<Tz>) {
        if self.year == year {
            return;
        }
        let anchor = self
            .past
            .map(|past| if year { past / 12 } else { past * 12 + 11 });
        self.year = year;
        self.past = anchor.filter(|past| zone.is_some_and(|zone| *past < self.current(now, zone)));
    }

    fn bucket(self, now: DateTime<Utc>, zone: Tz, locale: Locale) -> Option<(Key, String)> {
        let selected = self.selected(self.current(now, zone));
        let (year, month) = if self.year {
            (selected + 1, 1)
        } else {
            (selected / 12 + 1, (selected % 12 + 1) as u32)
        };
        let (period, label) = if self.year {
            (format!("{year:04}"), format!("{year:04}"))
        } else {
            let date = NaiveDate::from_ymd_opt(year, month, 1)?;
            (
                format!("{year:04}-{month:02}"),
                date.format_localized(
                    match locale {
                        Locale::ja_JP | Locale::zh_CN | Locale::zh_HK | Locale::zh_TW => {
                            "%Y年%-m月"
                        }
                        Locale::ko_KR => "%Y년 %-m월",
                        _ => "%B %Y",
                    },
                    locale,
                )
                .to_string(),
            )
        };
        Some((
            Key {
                period,
                zone,
                kind: self.kind,
            },
            label,
        ))
    }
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
    pub period: String,
    pub year: bool,
    pub can_previous: bool,
    pub can_next: bool,
    pub kind: &'static str,
    pub zone: Option<Tz>,
    pub can_write: bool,
    pub saving: bool,
    pub message: &'static str,
    pub changed_elsewhere: bool,
    pub write_failed: bool,
    pub data: Option<Arc<Snapshot>>,
}

#[derive(PartialEq, Eq)]
struct Account(u64, String, String);

struct Online {
    session: Session,
    mode: u64,
}
impl Online {
    fn matches(&self, access: &Access, mode: u64) -> bool {
        self.mode == mode && access.session.same_grant(&self.session)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Work {
    Preferences,
    Top(Key, u64),
    Write,
}
pub(crate) enum Outcome {
    Preferences(Result<Preferences, ApiError>),
    Top(Result<Snapshot, ApiError>),
    Written(Result<Preferences, ApiError>, bool),
}

pub(crate) struct Calendar {
    account: Option<Account>,
    online: Option<Online>,
    clear: Option<String>,
    selection: Selection,
    locale: Locale,
    prefs: Option<Preferences>,
    preferences_due: bool,
    mismatched: bool,
    cache: Cache,
    key: Option<Key>,
    worked: Option<(Key, u64)>,
    task: Option<(Work, JoinHandle<Outcome>)>,
    done: Option<Outcome>,
    unavailable: bool,
    failed: bool,
    changed_elsewhere: bool,
    write_failed: bool,
    serial: u64,
}

impl Default for Calendar {
    fn default() -> Self {
        Self {
            account: None,
            online: None,
            clear: None,
            selection: Selection::default(),
            locale: locale(),
            prefs: None,
            preferences_due: true,
            mismatched: false,
            cache: Cache::default(),
            key: None,
            worked: None,
            task: None,
            done: None,
            unavailable: false,
            failed: false,
            changed_elsewhere: false,
            write_failed: false,
            serial: 0,
        }
    }
}

impl Drop for Calendar {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn read_bounded<T, F: Future<Output = Result<T, ApiError>>>(
    mut fetch: impl FnMut() -> F,
) -> Result<T, ApiError> {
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
        if let Some((work, handle)) = self.task.take() {
            handle.abort();
            if work == Work::Write {
                // The server could have committed before the cancellation.
                self.prefs = None;
                self.invalidate();
            }
        }
        self.done = None;
    }

    fn invalidate(&mut self) {
        self.cache.0.clear();
        self.worked = None;
        self.serial = self.serial.wrapping_add(1);
    }

    fn set_preferences(&mut self, result: Result<Preferences, ApiError>) {
        match result {
            Ok(prefs) => {
                if self.prefs != Some(prefs) {
                    self.invalidate();
                }
                self.prefs = Some(prefs);
            }
            Err(e) if e.status == 404 => {
                self.prefs = None;
                self.invalidate();
                self.unavailable = true;
            }
            Err(_) => self.failed = true,
        }
    }

    fn accept_outcome(&mut self) {
        let Some(outcome) = self.done.take() else {
            return;
        };
        let Some((work, _)) = self.task.take() else {
            return;
        };
        match (work, outcome) {
            (Work::Preferences, Outcome::Preferences(result)) => self.set_preferences(result),
            (Work::Write, Outcome::Written(result, conflict)) => {
                self.changed_elsewhere = conflict;
                self.write_failed = result.is_err() && !conflict;
                if result.is_err() {
                    self.prefs = None;
                    self.invalidate();
                    self.preferences_due = true;
                } else {
                    self.set_preferences(result);
                }
            }
            (Work::Top(key, revision), Outcome::Top(result)) => {
                self.worked = Some((key.clone(), revision));
                match result {
                    Ok(data) if data.zone == key.zone => {
                        self.mismatched = false;
                        self.failed = false;
                        self.cache.put(key, data);
                    }
                    Ok(_) => {
                        // Another client may have changed the account zone. Do
                        // not display a response calculated for the wrong key.
                        self.invalidate();
                        self.worked = Some((key, revision));
                        self.prefs = None;
                        if !std::mem::replace(&mut self.mismatched, true) {
                            self.preferences_due = true;
                        } else {
                            self.failed = true;
                        }
                    }
                    Err(e) if e.status == 404 => {
                        self.invalidate();
                        self.unavailable = true;
                    }
                    Err(_) => self.failed = true,
                }
            }
            _ => self.failed = true,
        }
    }

    pub(crate) fn sync(&mut self, access: Option<&Access>, active: bool) -> View {
        self.sync_at(access, active, SystemTime::now().into())
    }

    fn sync_at(&mut self, access: Option<&Access>, active: bool, now: DateTime<Utc>) -> View {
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
        let marker = stamp.as_ref().map(|(_, _, clear, _)| clear);
        if let Some(clear) = marker.filter(|clear| **clear != self.clear) {
            self.clear = clear.clone();
            if matches!(self.task, Some((Work::Top(..), _))) {
                self.cancel();
            }
            self.invalidate();
        }
        let wanted = stamp
            .as_ref()
            .and_then(|(a, mode, _, revision)| Some((*a, *mode, (*revision)?)))
            .filter(|_| active);
        let online = wanted.is_some();
        if self
            .online
            .as_ref()
            .is_some_and(|old| !wanted.is_some_and(|(a, mode, _)| old.matches(a, mode)))
        {
            self.cancel();
            self.online = None;
        }
        if let Some((a, mode, _)) = wanted.filter(|_| self.online.is_none()) {
            self.online = Some(Online {
                session: a.session.clone(),
                mode,
            });
            self.preferences_due = true;
            self.unavailable = false;
            self.mismatched = false;
            self.failed = false;
            self.worked = None;
        }
        let bucket = |prefs: Option<Preferences>| {
            prefs.and_then(|p| self.selection.bucket(now, p.zone, self.locale))
        };
        if matches!(self.task, Some((Work::Top(..), _)))
            && self.key.as_ref() != bucket(self.prefs).as_ref().map(|(key, _)| key)
        {
            self.cancel();
        }
        self.accept_outcome();
        let bucket = self
            .prefs
            .and_then(|p| self.selection.bucket(now, p.zone, self.locale));
        let next_key = bucket.as_ref().map(|(key, _)| key);
        if self.key.as_ref() != next_key {
            self.key = next_key.cloned();
            self.serial = self.serial.wrapping_add(1);
            if next_key.is_some() {
                self.failed = false;
            }
        }
        if let Some((a, _, revision)) = wanted
            && self.task.is_none()
            && !self.unavailable
        {
            if std::mem::take(&mut self.preferences_due) {
                let a = a.clone();
                self.task = Some((
                    Work::Preferences,
                    tokio::spawn(async move {
                        Outcome::Preferences(
                            read_bounded(|| a.api.history_preferences(&a.session)).await,
                        )
                    }),
                ));
            } else if let Some(key) = self.key.as_ref()
                && self
                    .worked
                    .as_ref()
                    .is_none_or(|(old, r)| old != key || *r != revision)
            {
                let (a, request) = (a.clone(), key.clone());
                self.task = Some((
                    Work::Top(key.clone(), revision),
                    tokio::spawn(async move {
                        // A fixed small window keeps bursty personal updates cheap.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        Outcome::Top(
                            read_bounded(|| {
                                a.api.history_top(&a.session, &request.period, request.kind)
                            })
                            .await,
                        )
                    }),
                ));
            }
        }
        // Do not display a result until the grant's clear marker can be checked.
        let data = self
            .key
            .as_ref()
            .filter(|_| marker.is_some() && !self.unavailable)
            .and_then(|key| self.cache.get(key));
        let saving = matches!(self.task, Some((Work::Write, _)));
        let message = if self.unavailable {
            "Top history unavailable"
        } else if let Some(data) = &data {
            if data.total == 0 {
                "No plays in this period"
            } else if data.items.is_empty() {
                "No ranked results"
            } else {
                ""
            }
        } else if access.is_none() {
            ""
        } else if !online && access.is_some_and(|(a, _, _)| a.offline || a.session.is_offline()) {
            "Top history isn’t saved offline"
        } else if self.failed && self.task.is_none() {
            "Couldn’t load Top history"
        } else {
            "Loading…"
        };
        View {
            scope: self.serial.to_string(),
            period: bucket.map_or_else(String::new, |(_, label)| label),
            year: self.selection.year,
            can_previous: self
                .prefs
                .is_some_and(|p| self.selection.selected(self.selection.current(now, p.zone)) > 0),
            can_next: self.prefs.is_some_and(|p| {
                self.selection.selected(self.selection.current(now, p.zone))
                    < self.selection.current(now, p.zone)
            }),
            kind: self.selection.kind.as_str(),
            zone: self.prefs.map(|p| p.zone),
            can_write: online
                && self.prefs.is_some()
                && !self.unavailable
                && !saving
                && !matches!(self.task, Some((Work::Preferences, _))),
            saving,
            message,
            changed_elsewhere: self.changed_elsewhere,
            write_failed: self.write_failed,
            data,
        }
    }

    pub(crate) async fn wait(&mut self) -> Option<Outcome> {
        if let Some((_, task)) = self.task.as_mut() {
            task.await.ok()
        } else {
            std::future::pending().await
        }
    }

    pub(crate) fn complete(&mut self, result: Option<Outcome>) {
        if result.is_none() {
            self.cancel();
            self.failed = true;
        }
        self.done = result;
    }

    pub(crate) fn select(&mut self, field: &str, value: &str) {
        let mut next = self.selection;
        let now = SystemTime::now().into();
        let zone = self.prefs.map(|p| p.zone);
        match (field, value) {
            ("unit", "month" | "year") => next.set_unit(value == "year", now, zone),
            ("period", "previous" | "next") => {
                let Some(zone) = zone else {
                    return;
                };
                next.step(now, zone, if value == "previous" { -1 } else { 1 });
            }
            ("kind", "tracks") => next.kind = Kind::Tracks,
            ("kind", "artists") => next.kind = Kind::Artists,
            ("kind", "albums") => next.kind = Kind::Albums,
            ("kind", "genres") => next.kind = Kind::Genres,
            _ => return,
        }
        if next != self.selection {
            self.selection = next;
            if self.prefs.is_some() {
                self.failed = false;
            }
            self.mismatched = false;
            self.worked = None;
            self.changed_elsewhere = false;
            self.write_failed = false;
            self.serial = self.serial.wrapping_add(1);
            if matches!(self.task, Some((Work::Top(..), _))) {
                self.cancel();
            }
        }
    }

    pub(crate) fn set_zone(&mut self, access: &Access, scope: &str, zone: &str) {
        let Some(prefs) = self.prefs else {
            return;
        };
        let Ok(zone) = zone.parse::<Tz>() else {
            return;
        };
        let mode = *access.session.network_changes().borrow();
        if scope != self.serial.to_string()
            || zone == prefs.zone
            || self.unavailable
            || !self
                .online
                .as_ref()
                .is_some_and(|old| old.matches(access, mode))
            || access.personal.history_stamp(access, mode).is_none()
            || matches!(self.task, Some((Work::Preferences | Work::Write, _)))
        {
            return;
        }
        self.cancel();
        self.changed_elsewhere = false;
        self.write_failed = false;
        self.failed = false;
        self.worked = None;
        let a = access.clone();
        self.task = Some((
            Work::Write,
            tokio::spawn(async move {
                match a
                    .api
                    .set_history_time_zone(&a.session, zone, prefs.revision)
                    .await
                {
                    Err(e) if e.status == 409 => Outcome::Written(
                        read_bounded(|| a.api.history_preferences(&a.session)).await,
                        true,
                    ),
                    result => Outcome::Written(result, false),
                }
            }),
        ));
    }
}
