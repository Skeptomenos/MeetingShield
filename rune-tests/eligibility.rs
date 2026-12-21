//! Complete alert eligibility for the next meeting, per the Swift oracle.
//!
//! Oracle: `Sources/Services/MenuEventFilter.swift:12-18` picks the first event that is inside
//! the visibility window **and** `EventEligibilityEngine.evaluate(..).isEligible`, while
//! `visibleEvents` (lines 27-35) applies only the window and account/calendar selection.
//!
//! So the agenda and the next meeting intentionally differ: a declined, free, all-day or
//! excluded occurrence is listed in the agenda but may never be the next meeting, because it
//! will never alert.
//!
//! These tests are red today: `engine_adapter::reconcile` builds `next` with
//! `calendar::next_meeting(.., |meeting| preferences.protects(meeting))`, which checks only the
//! account and calendar, so a declined meeting can become the next meeting.
//!
//! Every case uses `Event` fields that already exist (`rsvp`, `busy`, `kind`, `all_day`) and
//! `Calendar` fields (`alert_enabled`, `options`), so the file compiles today and the red is
//! behavioural.

use chrono::{DateTime, Duration, Local};
use meeting_shield::engine_adapter::EngineAdapter;
use meeting_shield::state::{
    Account, Busy, Calendar, CalendarAccess, CalendarOptions, Event, EventType, Rsvp, State,
};

fn now() -> DateTime<Local> {
    Local::now()
}

/// One account and one calendar with default filters, one eligible meeting at `start`.
fn base(start: DateTime<Local>) -> State {
    let now = now();
    let mut state = State::default();
    state.now = now;
    state.accounts = vec![Account {
        id: "acct-work".to_string(),
        display_name: "Work".to_string(),
        email: "work@example.test".to_string(),
        enabled: true,
    }];
    state.calendars = vec![Calendar {
        id: "work-primary".to_string(),
        account_id: "acct-work".to_string(),
        display_name: "Work".to_string(),
        primary: true,
        selected: true,
        alert_enabled: true,
        lead_override: None,
        color: None,
        access: CalendarAccess::Full,
        options: CalendarOptions::default(),
    }];
    state.events = vec![event("first", start)];
    state
}

fn event(id: &str, start: DateTime<Local>) -> Event {
    Event {
        id: id.to_string(),
        title: format!("Meeting {id}"),
        start,
        end: start + Duration::minutes(30),
        calendar_id: "work-primary".to_string(),
        account_id: "acct-work".to_string(),
        all_day: false,
        from_cache: false,
        room: None,
        links: Vec::new(),
        rsvp: Rsvp::Accepted,
        busy: Busy::Busy,
        kind: EventType::Default,
        ical_uid: None,
        original_start: None,
        recurring_event_id: None,
    }
}

/// Runs the adapter's derivation exactly as the app does.
fn derived(state: &mut State) -> meeting_shield::engine_adapter::Derived {
    let mut engine = EngineAdapter::new();
    let preferences = engine.preferences(state);
    let window_end = state.settings.visibility.end(state.now).timestamp();
    engine.reconcile(
        &preferences,
        &state.events,
        state.now.timestamp(),
        window_end,
    )
}

/// A second meeting that must be chosen once the first is ineligible.
fn add_eligible(state: &mut State) {
    let start = state.events[0].start + Duration::minutes(15);
    state.events.push(event("second", start));
}

#[test]
fn next_meeting_only_lists_one_eligible_future_event_or_nothing() {
    let mut state = base(now() + Duration::minutes(5));
    state.settings.visibility.kind = meeting_shield::state::VisibilityKind::NextMeetingOnly;
    state.events[0].rsvp = Rsvp::Declined;
    add_eligible(&mut state);
    state
        .events
        .push(event("ongoing", state.now - Duration::minutes(1)));
    state
        .events
        .push(event("later", state.now + Duration::hours(1)));
    let report = derived(&mut state);
    assert_eq!(report.agenda, ["second"]);
    assert_eq!(report.next.as_deref(), Some("second"));
    state
        .events
        .retain(|e| e.id == "first" || e.id == "ongoing");
    let empty = derived(&mut state);
    assert!(empty.agenda.is_empty());
    assert!(empty.next.is_none());
}

#[test]
fn a_declined_meeting_is_never_the_next_meeting_but_stays_in_the_agenda() {
    let start = now() + Duration::minutes(20);
    let mut state = base(start);
    state.events[0].rsvp = Rsvp::Declined;
    add_eligible(&mut state);

    let report = derived(&mut state);
    assert_eq!(
        report.next.as_deref(),
        Some("second"),
        "a declined invitation never alerts, so it is not next: {report:?}"
    );
    assert!(
        report.agenda.contains(&"first".to_string()),
        "the agenda still lists it, as Swift visibleEvents does: {report:?}"
    );
}

#[test]
fn a_free_meeting_is_never_the_next_meeting() {
    let start = now() + Duration::minutes(20);
    let mut state = base(start);
    state.events[0].busy = Busy::Free;
    add_eligible(&mut state);

    let report = derived(&mut state);
    assert_eq!(report.next.as_deref(), Some("second"), "{report:?}");
}

#[test]
fn an_excluded_event_type_is_never_the_next_meeting() {
    let start = now() + Duration::minutes(20);
    let mut state = base(start);
    state.events[0].kind = EventType::FocusTime;
    add_eligible(&mut state);

    let report = derived(&mut state);
    assert_eq!(
        report.next.as_deref(),
        Some("second"),
        "focus time is not in the calendar's included types: {report:?}"
    );
}

#[test]
fn an_all_day_meeting_is_never_next_unless_the_calendar_includes_it() {
    let start = now() + Duration::minutes(20);
    let mut state = base(start);
    state.events[0].all_day = true;
    add_eligible(&mut state);

    let report = derived(&mut state);
    assert_eq!(
        report.next.as_deref(),
        Some("second"),
        "all-day events are excluded by default: {report:?}"
    );

    // Opting in makes it eligible again.
    state.calendars[0].options.include_all_day = true;
    let opted_in = derived(&mut state);
    assert_eq!(opted_in.next.as_deref(), Some("first"), "{opted_in:?}");
}

#[test]
fn a_calendar_with_alerts_off_never_supplies_the_next_meeting() {
    let start = now() + Duration::minutes(20);
    let mut state = base(start);
    state.calendars[0].alert_enabled = false;

    let report = derived(&mut state);
    assert_eq!(
        report.next, None,
        "an agenda-only calendar never alerts, so nothing is next: {report:?}"
    );
    assert!(
        report.agenda.contains(&"first".to_string()),
        "but it is still on the agenda: {report:?}"
    );
}

#[test]
fn an_invalid_interval_never_supplies_the_next_meeting() {
    let start = now() + Duration::minutes(20);
    let mut state = base(start);
    state.events[0].end = state.events[0].start - Duration::minutes(1);
    add_eligible(&mut state);

    let report = derived(&mut state);
    assert_eq!(
        report.next.as_deref(),
        Some("second"),
        "end before start is not a meeting: {report:?}"
    );
}

#[test]
fn the_next_meeting_is_the_first_eligible_one_in_window_order() {
    let start = now() + Duration::minutes(20);
    let mut state = base(start);
    state.events[0].rsvp = Rsvp::Declined;
    add_eligible(&mut state);
    // A third, later and eligible.
    state
        .events
        .push(event("third", start + Duration::hours(1)));

    let report = derived(&mut state);
    assert_eq!(
        report.next.as_deref(),
        Some("second"),
        "order is by start time, and the first eligible wins: {report:?}"
    );
}

#[test]
fn an_rsvp_threshold_that_excludes_everyone_leaves_no_next_meeting() {
    let start = now() + Duration::minutes(20);
    let mut state = base(start);
    state.calendars[0].options.rsvp = vec![Rsvp::Tentative];

    let report = derived(&mut state);
    assert_eq!(report.next, None, "{report:?}");
}
