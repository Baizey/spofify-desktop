//! Seven device-calendar days of qualified play events. The server has no
//! weekly aggregate; neither a track's duration nor its presence in a ranking
//! tells us how long the account listened.
use std::collections::HashSet;

use chrono::{DateTime, Days, NaiveDate, Utc};
use slint::{ModelRc, VecModel};

use super::Browser;
use crate::{
    RailDay, RailWeek,
    api::{Session, library::HistoryEntry},
    history_calendar::Zone,
    history_recent::event_key,
    personal::MAX_RECENT,
    personal_bridge::HistoryPlays,
};

#[derive(Default)]
pub(super) struct Week(Option<Rendered>);

struct Rendered {
    epoch: u64,
    grant: Session,
    zone: Zone,
    today: NaiveDate,
    source: Option<(u64, bool)>,
    days: [Count; 7],
}

impl Week {
    // The browser wakes for personal changes and already checks the device
    // zone on a timer. No extra reader, polling, or network grant is needed.
    pub(super) fn sync(&mut self, browser: &Browser, zone: &Zone) {
        let Some(access) = browser.access.as_ref().filter(|a| a.usable()) else {
            if self.0.take().is_some() {
                browser.scoped_ui(|ui| ui.set_rail_week(Default::default()));
            }
            return;
        };
        let today = zone.date(Utc::now());
        let plays = access.personal.history_plays(access);
        let source = plays.as_ref().map(|p| (p.version, p.live));
        let prior = self.0.as_ref().filter(|r| {
            r.epoch == access.epoch && r.grant.same_grant(&access.session) && r.today == today
        });
        if prior.is_some_and(|r| r.zone == *zone && r.source == source) {
            return;
        }
        let days = counts(today, zone, &plays.unwrap_or_default());
        if prior.is_none_or(|r| r.days != days) {
            browser.scoped_ui(move |ui| ui.set_rail_week(chart(today, days)));
        }
        self.0 = Some(Rendered {
            epoch: access.epoch,
            grant: access.session.clone(),
            zone: zone.clone(),
            today,
            source,
            days,
        });
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Count {
    plays: usize,
    complete: bool,
}

impl Count {
    fn label(self) -> String {
        match (self.plays, self.complete) {
            (0, false) => "—".into(),
            (n, false) => format!("{n}+ plays"),
            (1, true) => "1 play".into(),
            (n, true) => format!("{n} plays"),
        }
    }

    fn spoken(self) -> String {
        match (self.plays, self.complete) {
            (0, false) => "unknown".into(),
            (1, false) => "at least 1 play".into(),
            (n, false) => format!("at least {n} plays"),
            _ => self.label(),
        }
    }
}

fn counts(today: NaiveDate, zone: &Zone, plays: &HistoryPlays) -> [Count; 7] {
    let recent = plays.recent.as_deref().map(Vec::as_slice);
    let raw = plays
        .snapshot
        .as_ref()
        .map(|s| s.recent.as_slice())
        // A retained empty Recent must not refill from a stale socket tail.
        .filter(|_| plays.live || recent.is_none_or(|items| !items.is_empty()));
    let mut days = [Count {
        plays: 0,
        complete: plays.live && raw.is_some(),
    }; 7];
    let mut seen = HashSet::new();
    let index = |event: &HistoryEntry| {
        let at = DateTime::parse_from_rfc3339(&event.played_at).ok()?;
        Some(6 - (today - zone.date(at.to_utc())).num_days())
    };
    // The socket is a raw tail, not Recent's distinct-track projection. At
    // capacity even the oldest *day* present can be missing earlier plays.
    // The independent local overlay has the same retention bound.
    let mut include_recent = raw.is_none() || (!plays.live && raw.is_some_and(<[_]>::is_empty));
    if let Some(at) = plays
        .local_omitted_at
        .and_then(|ts| DateTime::from_timestamp(ts, 0))
    {
        let affected = 7 - (today - zone.date(at)).num_days();
        for day in days.iter_mut().take(affected.clamp(0, 7) as usize) {
            day.complete = false;
        }
    }
    for (remote, events) in [
        (true, raw.unwrap_or_default()),
        (false, plays.local.as_slice()),
    ] {
        let mut oldest = 7;
        for event in events {
            let Some(i) = index(event) else {
                days.iter_mut().for_each(|day| day.complete = false);
                continue;
            };
            oldest = oldest.min(i);
            if seen.insert(event_key(event)) && (0..7).contains(&i) {
                days[i as usize].plays += 1;
            }
        }
        if events.len() >= MAX_RECENT {
            for day in days.iter_mut().take((oldest + 1).clamp(0, 7) as usize) {
                day.complete = false;
            }
            // Only extend a truncated socket tail when a common event ties
            // the two windows together. Don't revive pre-clear REST rows.
            if remote && let Some(items) = recent {
                include_recent = items.iter().any(|e| seen.contains(&event_key(e)));
            }
        }
    }
    // A REST row proves one play, never absence or a complete count.
    if let Some(items) = recent.filter(|_| include_recent) {
        for event in items {
            if let Some(i @ 0..=6) = index(event)
                && !days[i as usize].complete
                && seen.insert(event_key(event))
            {
                days[i as usize].plays += 1;
            }
        }
    }
    days
}

fn chart(today: NaiveDate, counts: [Count; 7]) -> RailWeek {
    let peak = counts.iter().map(|day| day.plays).max().unwrap().max(1);
    let total = Count {
        plays: counts.iter().map(|day| day.plays).sum(),
        complete: counts.iter().all(|day| day.complete),
    };
    let mut description = format!("Last 7 days: {}.", total.spoken());
    let mut days = Vec::with_capacity(7);
    for (i, day) in counts.iter().enumerate() {
        let date = today - Days::new(6 - i as u64);
        let name = date.format("%A").to_string();
        description.push_str(&format!(" {name}: {}.", day.spoken()));
        days.push(RailDay {
            initial: name[..1].into(),
            name: name.into(),
            value: day.label().into(),
            fraction: day.plays as f32 / peak as f32,
        });
    }
    RailWeek {
        days: ModelRc::new(VecModel::from(days)),
        value: total.label().into(),
        description: description.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::library::WireHistory, personal::Snapshot};
    use slint::Model;
    use std::sync::Arc;

    fn play(id: &str, at: &str) -> HistoryEntry {
        serde_json::from_value::<WireHistory>(serde_json::json!({
            "id": id, "playedAt": at,
            "track": {"kind":"track", "id":"same", "name":"Song", "hasAudio":true,
                      "coverage":{"tracks":1,"inLibrary":1,"albums":0}}
        }))
        .unwrap()
        .project()
        .unwrap()
    }

    fn live(recent: Vec<HistoryEntry>) -> HistoryPlays {
        HistoryPlays {
            live: true,
            snapshot: Some(Arc::new(Snapshot {
                recent,
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[test]
    fn local_days_across_dst_keep_repeats_and_exclude_outside_dates() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 9).unwrap();
        let zone = Zone::parse("America/New_York").unwrap();
        let plays = live(vec![
            play("future", "2026-03-10T04:00:00Z"),
            play("today", "2026-03-09T04:00:00Z"),
            play("last", "2026-03-09T03:59:59Z"),
            play("first", "2026-03-08T05:00:00Z"),
            play("start", "2026-03-03T05:00:00Z"),
            play("old", "2026-03-03T04:59:59Z"),
        ]);
        let days = counts(today, &zone, &plays);
        assert_eq!(days.map(|d| d.plays), [1, 0, 0, 0, 0, 2, 1]);
        assert!(days.iter().all(|d| d.complete));
        let view = chart(today, days);
        assert_eq!(view.value, "4 plays");
        assert_eq!(view.days.row_data(0).unwrap().name, "Tuesday");
        assert_eq!(view.days.row_data(5).unwrap().fraction, 1.0);
        assert_eq!(view.days.row_data(6).unwrap().value, "1 play");
    }

    #[test]
    fn origin_and_id_reconcile_local_visits_before_bucketing() {
        let today = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mut plays = live(vec![play("shared", "2025-12-31T23:59:58Z")]);
        let mut local = play("shared", "2026-01-01T00:00:01Z");
        local.origin = Some("online".into());
        let mut offline = local.clone();
        offline.origin = Some("offline".into());
        plays.local = Arc::new(vec![local, offline]);
        let days = counts(today, &Zone::parse("UTC").unwrap(), &plays);
        assert_eq!(days.map(|d| d.plays), [0, 0, 0, 0, 0, 1, 1]);
    }

    #[test]
    fn a_full_window_leaves_the_cutoff_day_and_earlier_days_partial() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 9).unwrap();
        let zone = Zone::parse("UTC").unwrap();
        let events: Vec<_> = (0..MAX_RECENT)
            .map(|i| play(&format!("event-{i}"), "2026-03-08T05:00:00Z"))
            .collect();
        let mut plays = live(events.clone());
        let older = play("older", "2026-03-07T05:00:00Z");
        plays.recent = Some(Arc::new(vec![older.clone()]));
        let days = counts(today, &zone, &plays);
        assert_eq!(days[6].label(), "0 plays");
        assert_eq!(days[5].label(), format!("{MAX_RECENT}+ plays"));
        assert_eq!(days[4].label(), "—");
        plays.recent = Some(Arc::new(vec![events[0].clone(), older]));
        let days = counts(today, &zone, &plays);
        assert_eq!(days[4].plays, 1);
        assert_eq!(days[5].plays, MAX_RECENT);
        assert_eq!(
            chart(today, days).value,
            format!("{}+ plays", MAX_RECENT + 1)
        );
        let mut local = live(vec![]);
        local.local = Arc::new(events);
        assert!(!counts(today, &zone, &local)[5].complete);
    }

    #[test]
    fn incomplete_sources_do_not_claim_exact_totals_or_zero() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 9).unwrap();
        let zone = Zone::parse("UTC").unwrap();
        let read = |plays: &HistoryPlays| counts(today, &zone, plays)[6];
        let event = play("one", "2026-03-09T04:00:00Z");
        let mut plays = HistoryPlays::default();
        assert_eq!(read(&plays).label(), "—");
        plays.recent = Some(Arc::new(vec![event.clone()]));
        assert_eq!(read(&plays).spoken(), "at least 1 play");
        let mut cached = live(vec![]);
        cached.live = false;
        cached.recent = plays.recent.clone();
        assert_eq!(read(&cached).label(), "1+ plays");
        let mut reconciled = live(vec![]);
        reconciled.local_omitted_at = Some(
            DateTime::parse_from_rfc3339(&event.played_at)
                .unwrap()
                .timestamp(),
        );
        assert_eq!(read(&reconciled).label(), "—");
        let mut cached = live(vec![event]);
        cached.live = false;
        assert_eq!(read(&cached).spoken(), "at least 1 play");
        cached.recent = Some(Arc::default());
        assert_eq!(read(&cached).label(), "—");
        let mut invalid = play("bad", "2026-03-09T04:00:00Z");
        invalid.played_at.clear();
        assert_eq!(read(&live(vec![invalid])).label(), "—");
        assert_eq!(read(&live(vec![])).label(), "0 plays");
    }
}
