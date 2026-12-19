//! History header presentation. Calendar still owns period validation and navigation.
use crate::{AppWindow, PeriodCell, PeriodGrid};
use chrono::{Locale, NaiveDate};
use slint::{ModelRc, VecModel};

pub(crate) fn locale() -> Locale {
    sys_locale::get_locale()
        .and_then(|tag| tag.split('.').next()?.replace('-', "_").parse().ok())
        .unwrap_or(Locale::en_US)
}

pub(crate) fn install(ui: &AppWindow) {
    let locale = locale();
    ui.on_history_period_grid(move |key, latest, offset| {
        period_grid(&key, &latest, offset, locale).unwrap_or_default()
    });
}

fn period_grid(key: &str, latest: &str, offset: i32, locale: Locale) -> Option<PeriodGrid> {
    let year = |value: &str| value.get(..4)?.parse::<i32>().ok();
    let current = year(key)?;
    let last = year(latest)?;
    let months = key.contains('-');
    let step = if months { 1 } else { 12 };
    let start = 1 + (current - 1) / step * step + offset * step;
    if !(1..=last).contains(&start) {
        return None;
    }
    let cells = (0..12)
        .map(|i| {
            let (key, label) = if months {
                let date = NaiveDate::from_ymd_opt(start, i + 1, 1).unwrap();
                (
                    date.format("%Y-%m").to_string(),
                    date.format_localized("%b", locale).to_string(),
                )
            } else {
                let year = format!("{:04}", start + i as i32);
                (year.clone(), year)
            };
            PeriodCell {
                key: key.into(),
                label: label.into(),
            }
        })
        .collect::<Vec<_>>();
    Some(PeriodGrid {
        title: if months {
            format!("{start:04}")
        } else {
            format!("{start:04} – {:04}", start + step - 1)
        }
        .into(),
        previous: start > 1,
        next: start + step <= last,
        cells: ModelRc::new(VecModel::from(cells)),
    })
}

pub(crate) fn play_total(plays: u64) -> String {
    let mut digits = plays.to_string();
    let mut end = digits.len();
    while end > 3 {
        end -= 3;
        digits.insert(end, ',');
    }
    format!("{digits} {}", if plays == 1 { "play" } else { "plays" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    #[test]
    fn period_pages_are_padded_bounded_and_contiguous() {
        let grid = |k, last, offset| period_grid(k, last, offset, Locale::en_US).unwrap();
        let first = grid("0001", "2026", 0);
        assert!(!first.previous);
        assert_eq!(first.cells.row_data(0).unwrap().key, "0001");
        assert_eq!(
            grid("0001", "2026", 1).cells.row_data(0).unwrap().key,
            "0013"
        );
        let dec = grid("2025-12", "2026-03", 1);
        assert!(!dec.next);
        assert_eq!(dec.cells.row_data(1).unwrap().key, "2026-02");
        assert_eq!(dec.cells.row_data(1).unwrap().label, "Feb");
        assert_eq!(play_total(1), "1 play");
        assert_eq!(play_total(1234567), "1,234,567 plays");
    }
}
