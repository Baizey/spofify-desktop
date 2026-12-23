//! The sidebar is a rendering of the server's seven account-wide day totals.
//! Nothing here depends on which History pages this computer has visited.
use chrono::Days;
use slint::{ModelRc, VecModel};

use crate::{
    RailDay, RailWeek,
    history_calendar::{WeekSnapshot, picker::play_total},
};

pub(super) fn chart(week: &WeekSnapshot) -> RailWeek {
    let peak = week.counts.into_iter().max().unwrap().max(1);
    let total = play_total(week.total);
    let mut description = format!("Last 7 days: {total}.");
    let mut days = Vec::with_capacity(7);
    for (i, count) in week.counts.into_iter().enumerate() {
        let date = week.today - Days::new(6 - i as u64);
        let name = date.format("%A").to_string();
        let value = play_total(count);
        description.push_str(&format!(" {name}: {value}."));
        days.push(RailDay {
            initial: name[..1].into(),
            name: name.into(),
            value: value.into(),
            fraction: count as f32 / peak as f32,
        });
    }
    RailWeek {
        days: ModelRc::new(VecModel::from(days)),
        value: total.into(),
        description: description.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history_calendar::WireWeek;
    use slint::Model;

    #[test]
    fn full_week_uses_server_dates_and_repeats_beyond_both_recent_limits() {
        let week: WireWeek =
            serde_json::from_str(r#"{"today":"2026-03-09","counts":[110,0,1,0,55,0,2]}"#).unwrap();
        let view = chart(&week.project().unwrap());
        assert_eq!(view.value, "168 plays");
        assert_eq!(view.days.row_count(), 7);
        assert_eq!(view.days.row_data(0).unwrap().name, "Tuesday");
        assert_eq!(view.days.row_data(6).unwrap().name, "Monday");
        assert_eq!(view.days.row_data(1).unwrap().value, "0 plays");
        assert_eq!(view.days.row_data(2).unwrap().value, "1 play");
        assert_eq!(view.days.row_data(4).unwrap().fraction, 0.5);
    }
}
