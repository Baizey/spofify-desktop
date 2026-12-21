//! Recent is a view of the accepted History page, never a separate read.
use std::{collections::BTreeSet, sync::Arc};

use chrono::{Datelike, NaiveDate};
use slint::{Model, ModelRc, VecModel};

use super::{Browser, Page, Route};
use crate::{AppWindow, RecentControls, RecentDay, pages};

#[derive(Default)]
pub(super) struct Recent {
    selected: Option<NaiveDate>,
    days: BTreeSet<NaiveDate>,
    filtered: Option<Arc<Page>>,
}

impl Browser {
    // Build the snapshot once per row generation. Actions and artwork must use
    // those exact occurrences, while availability updates still see all rows.
    pub(super) fn display_page(&self) -> Arc<Page> {
        if self.route == Route::History
            && let Some(page) = &self.recent.filtered
        {
            return page.clone();
        }
        self.page.clone()
    }
}

impl Recent {
    fn choices(&self) -> impl Iterator<Item = NaiveDate> + '_ {
        self.days
            .iter()
            .rev()
            .take(crate::history_recent::LIMIT)
            .copied()
    }

    pub(super) fn refresh(&mut self, source: Option<&Page>) {
        self.filtered = None;
        self.days.clear();
        // Navigation and loading shells do not invalidate an account's choice.
        let Some(page) = source else {
            return;
        };
        self.days
            .extend(page.rows.iter().filter_map(|row| row.played_on));
        self.selected = self
            .selected
            .filter(|day| self.choices().any(|d| d == *day));
        if let Some(day) = self.selected {
            let mut shown = page.clone();
            shown.rows.retain(|row| row.played_on == Some(day));
            shown.total = Some(shown.rows.len() as u64);
            self.filtered = Some(Arc::new(shown));
        }
    }

    pub(super) fn select(&mut self, key: &str) -> bool {
        let day = if key.is_empty() {
            None
        } else if let Some(day) = self.choices().find(|day| day.to_string() == key) {
            Some(day)
        } else {
            return false;
        };
        if day == self.selected {
            return false;
        }
        self.selected = day;
        true
    }

    pub(super) fn controls(&self, today: NaiveDate, count: usize) -> Controls {
        let days = self
            .choices()
            .map(|day| RecentDay {
                key: day.to_string().into(),
                label: if day == today {
                    "Today".into()
                } else if Some(day) == today.pred_opt() {
                    "Yesterday".into()
                } else {
                    let format = if day.year() == today.year() {
                        "%b %-d"
                    } else {
                        "%b %-d ’%y"
                    };
                    day.format(format).to_string().into()
                },
            })
            .collect();
        let selected = self.selected;
        let period = match (selected, self.days.first(), self.days.last()) {
            (Some(day), _, _) => day.format("%B %-d, %Y").to_string(),
            (_, Some(first), Some(last)) if first == last => first.format("%B %-d, %Y").to_string(),
            (_, Some(first), Some(last)) => {
                let start = if first.year() == last.year() {
                    "%b %-d"
                } else {
                    "%b %-d, %Y"
                };
                format!("{} – {}", first.format(start), last.format("%b %-d, %Y"))
            }
            _ => String::new(),
        };
        Controls {
            days,
            selected: selected.map_or_else(String::new, |day| day.to_string()),
            period,
            count: pages::count_label(count as u64, "track", "tracks"),
        }
    }
}

pub(super) struct Controls {
    days: Vec<RecentDay>,
    selected: String,
    period: String,
    count: String,
}

impl Controls {
    // Only the shortcuts and calendar cursor use the index. Commands and scroll
    // identity always use the date key, even as the available days change.
    fn selected_index(&self) -> i32 {
        self.days
            .iter()
            .position(|day| day.key == self.selected)
            .map_or(-1, |index| index as i32)
    }

    pub(super) fn publish(self, ui: &AppWindow) {
        let current = ui.get_history_recent_controls();
        let selected_index = self.selected_index();
        let days = if current.days.iter().eq(self.days.iter().cloned()) {
            current.days
        } else {
            ModelRc::new(VecModel::from(self.days))
        };
        ui.set_history_recent_controls(RecentControls {
            days,
            selected: self.selected.into(),
            selected_index,
            period: self.period.into(),
            count: self.count.into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_come_from_rows_and_selection_survives_rollover_and_refresh() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 3).unwrap();
        let yesterday = today.pred_opt().unwrap();
        let old = NaiveDate::from_ymd_opt(2025, 12, 31).unwrap();
        let row = |day| pages::Row {
            played_on: Some(day),
            ..Default::default()
        };
        let mut page = Page {
            rows: vec![row(yesterday), row(today), row(old), row(today)],
            local_audio: true,
            ..Default::default()
        };
        let mut recent = Recent::default();
        recent.refresh(Some(&page));
        let all = recent.controls(today, page.rows.len());
        assert_eq!(all.period, "Dec 31, 2025 – Mar 3, 2026");
        assert_eq!(all.count, "4 tracks");
        assert_eq!(all.selected, "");
        assert_eq!(all.selected_index(), -1);
        assert_eq!(all.days.len(), 3);
        assert_eq!(all.days[0].key, "2026-03-03");
        assert_eq!(all.days[0].label, "Today");
        assert_eq!(all.days[1].label, "Yesterday");
        assert_eq!(all.days[2].label, "Dec 31 ’25");
        assert!(!recent.select("2026-3-2"));
        assert!(!recent.select("2026-03-01"));
        assert!(recent.select("2026-03-02"));
        recent.refresh(None);
        page.rows[0].local_recording = Some(crate::offline::Recording::fixture());
        page.rows[0].playable = true;
        page.rows.swap(0, 3);
        recent.refresh(Some(&page));
        let shown = recent.filtered.as_ref().unwrap();
        assert!(shown.local_audio);
        assert_eq!(shown.rows, [page.rows[3].clone()]);
        let next = recent.controls(today.succ_opt().unwrap(), shown.rows.len());
        assert_eq!(next.days[0].label, "Yesterday");
        assert_eq!(next.days[1].label, "Mar 2");
        assert_eq!(next.selected, "2026-03-02");
        assert_eq!(next.selected_index(), 1);
        assert_eq!(next.period, "March 2, 2026");
        assert_eq!(next.count, "1 track");
        page.rows.pop();
        recent.refresh(Some(&page));
        assert!(recent.selected.is_none() && recent.filtered.is_none());
    }

    #[test]
    fn only_the_newest_hundred_dates_are_selectable_without_truncating_the_range() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let page = Page {
            rows: (0..101)
                .map(|offset| pages::Row {
                    played_on: start.checked_add_days(chrono::Days::new(offset)),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let mut recent = Recent::default();
        recent.refresh(Some(&page));
        let controls = recent.controls(start, page.rows.len());
        assert_eq!(controls.days.len(), 100);
        assert_eq!(controls.period, "Jan 1 – Apr 11, 2026");
        assert!(!recent.select("2026-01-01"));
        assert!(recent.select("2026-01-02"));
        recent.refresh(Some(&page));
        let active = recent.controls(start, 1);
        assert_eq!(active.selected_index(), 99);
        assert_eq!(active.days[99].key, "2026-01-02");
        assert!(recent.select(""));
        recent.refresh(Some(&page));
        assert!(recent.filtered.is_none());
        assert_eq!(recent.controls(start, page.rows.len()).selected_index(), -1);
    }
}
