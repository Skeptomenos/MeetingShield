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
fn today_with_a_failed_fetch_reports_unknown_coverage_not_a_range_notice() {
    let mut s = crate::demo::state();
    s.settings.visibility.kind = VisibilityKind::Today;
    s.warnings.agenda_coverage = AgendaCoverage::Unknown;
    // A failed refresh keeps the last successful window, which lies before now.
    let yesterday = s.now.date_naive().pred_opt().unwrap();
    s.warnings.fetch_window = shield_engine::sync::timing::local_day(yesterday, &Local);
    let today = s.now.date_naive();
    let coverage = Coverage::new(&s);
    assert!(!coverage.in_window(today));
    assert_eq!(
        coverage.notice(today),
        Some(("agenda-unknown", "Kalenderdaten nicht bestätigt"))
    );
}

#[test]
fn days_beyond_the_requested_range_keep_the_out_of_range_notice() {
    let mut s = crate::demo::state();
    s.settings.visibility.kind = VisibilityKind::NextDays;
    s.settings.visibility.days = 2;
    s.warnings.agenda_coverage = AgendaCoverage::Unknown;
    s.warnings.fetch_window = None;
    let today = s.now.date_naive();
    let beyond = today
        .checked_add_days(chrono::Days::new(3))
        .expect("date in range");
    assert_eq!(
        Coverage::new(&s).notice(beyond),
        Some(("agenda-unknown", "Außerhalb des angezeigten Zeitraums"))
    );
    assert_eq!(
        Coverage::new(&s).notice(today),
        Some(("agenda-unknown", "Kalenderdaten nicht bestätigt"))
    );
}

#[test]
fn a_day_inside_the_requested_range_without_evidence_is_partial() {
    let mut s = crate::demo::state();
    s.settings.visibility.kind = VisibilityKind::NextDays;
    s.settings.visibility.days = 3;
    s.warnings.agenda_coverage = AgendaCoverage::Complete;
    // The only successful fetch covered today, so tomorrow has no evidence yet.
    let today = s.now.date_naive();
    s.warnings.fetch_window = shield_engine::sync::timing::local_day(today, &Local);
    assert_eq!(
        Coverage::new(&s).notice(today.succ_opt().unwrap()),
        Some(("agenda-partial", "Termine möglicherweise unvollständig"))
    );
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
    /// The end of the range the person asked to see, from the visibility setting alone.
    requested_end: DateTime<Local>,
    /// The end of the range fetch evidence supports. Never later than `requested_end`.
    ///
    /// A failed refresh leaves the last successful window in place, so this value can lie
    /// before now. It limits claims about completeness. Only `requested_end` decides
    /// whether a day is out of range.
    end: DateTime<Local>,
    next_only: bool,
}

impl<'a> Coverage<'a> {
    pub(super) fn new(state: &'a State) -> Self {
        let visibility = state.settings.visibility;
        Self {
            state,
            today: state.now.date_naive(),
            requested_end: visibility.end(state.now),
            end: state.agenda_coverage_end(),
            next_only: visibility.kind == VisibilityKind::NextMeetingOnly,
        }
    }

    /// True when the person's visibility setting includes the day, whatever was fetched.
    ///
    /// A day inside this range but without evidence is a coverage problem to disclose, not a
    /// range problem: a failed fetch must never read as "outside the displayed period". The
    /// agenda keeps the cached events of such a day and discloses the gap beside them.
    pub(super) fn requested(&self, day: NaiveDate) -> bool {
        covers_day(self.requested_end, self.state.now, self.today, day)
    }

    /// True when fetch evidence covers the day. Test-only: production paints from
    /// [`Self::requested`] so a stale window cannot hide known meetings.
    #[cfg(test)]
    pub(super) fn in_window(&self, day: NaiveDate) -> bool {
        covers_day(self.end, self.state.now, self.today, day)
    }

    pub(super) fn verified(&self, day: NaiveDate) -> bool {
        self.notice(day).is_none()
    }

    pub(super) fn notice(&self, day: NaiveDate) -> Option<(&'static str, &'static str)> {
        if !self.requested(day) {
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

/// Whether `day` falls inside the half-open range `end`, counted from `now`.
///
/// An `end` at local midnight excludes its own date; a later `end` includes it partially.
fn covers_day(
    end: DateTime<Local>,
    now: DateTime<Local>,
    today: NaiveDate,
    day: NaiveDate,
) -> bool {
    end > now
        && day >= today
        && (day < end.date_naive() || (day == end.date_naive() && end.time() != NaiveTime::MIN))
}
