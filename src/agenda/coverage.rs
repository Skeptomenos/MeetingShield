use chrono::{DateTime, Local, NaiveDate, NaiveTime};

use super::{State, VisibilityKind};
use crate::state::AgendaCoverage;

#[test]
fn fetch_caps_calendar_days_across_dst_and_elapsed_edges() {
    use chrono::TimeZone;
    use shield_engine::sync::timing::local_day;
    for (month, date) in [(3, 29), (10, 25)] {
        let mut s = crate::demo::state();
        s.now = Local
            .with_ymd_and_hms(2026, month, date - 1, 12, 0, 0)
            .earliest()
            .unwrap();
        s.warnings.fetched_at = Some(s.now.timestamp());
        s.settings.visibility.kind = VisibilityKind::NextDays;
        s.settings.visibility.days = 3;
        let today = s.now.date_naive();
        let tomorrow = today.succ_opt().unwrap();
        let mut window = local_day(tomorrow, &Local).unwrap();
        window.start = s.now.timestamp();
        s.warnings.fetch_window = Some(window);
        assert!(Coverage::new(&s).verified(tomorrow));
        assert!(!Coverage::new(&s).in_window(tomorrow.succ_opt().unwrap()));
        window.end -= 1;
        s.warnings.fetch_window = Some(window);
        assert!(!Coverage::new(&s).verified(tomorrow));
        window.end = s.now.timestamp();
        s.warnings.fetch_window = Some(window);
        assert!(!Coverage::new(&s).in_window(today));
    }
}

#[test]
fn future_days_need_full_day_evidence() {
    let mut s = crate::demo::state();
    s.warnings.fetch_window = None;
    s.settings.visibility.kind = VisibilityKind::NextDays;
    s.settings.visibility.days = 3;
    assert!(!Coverage::new(&s).verified(s.now.date_naive().succ_opt().unwrap()));
}
/// What the agenda can claim about remaining meetings. Never changes the scheduler window.
pub(super) struct Coverage<'a> {
    state: &'a State,
    today: NaiveDate,
    end: DateTime<Local>,
    next_only: bool,
}

impl<'a> Coverage<'a> {
    pub(super) fn new(state: &'a State) -> Self {
        let visibility = state.settings.visibility;
        Self {
            state,
            today: state.now.date_naive(),
            end: state.agenda_coverage_end(),
            next_only: visibility.kind == VisibilityKind::NextMeetingOnly,
        }
    }

    pub(super) fn in_window(&self, day: NaiveDate) -> bool {
        self.end > self.state.now
            && day >= self.today
            && (day < self.end.date_naive()
                || (day == self.end.date_naive() && self.end.time() != NaiveTime::MIN))
    }

    pub(super) fn verified(&self, day: NaiveDate) -> bool {
        self.notice(day).is_none()
    }

    pub(super) fn notice(&self, day: NaiveDate) -> Option<(&'static str, &'static str)> {
        if !self.in_window(day) {
            return Some(("agenda-unknown", "Außerhalb des angezeigten Zeitraums"));
        }
        // Today's list starts at now. Future dates require a full local day.
        let status = if day == self.today {
            self.state.agenda_coverage()
        } else {
            self.state.day_coverage(day)
        };
        match status {
            AgendaCoverage::Unknown => Some(("agenda-unknown", "Kalenderdaten nicht bestätigt")),
            AgendaCoverage::Loading => Some(("agenda-loading", "Kalender werden geladen …")),
            AgendaCoverage::Partial => {
                Some(("agenda-partial", "Termine möglicherweise unvollständig"))
            }
            AgendaCoverage::Complete if self.next_only => {
                Some(("agenda-partial", "Nur der nächste Termin wird angezeigt"))
            }
            AgendaCoverage::Complete if day == self.end.date_naive() => {
                Some(("agenda-partial", "Nur ein Teil des Tages ist sichtbar"))
            }
            AgendaCoverage::Complete => None,
        }
    }
}
