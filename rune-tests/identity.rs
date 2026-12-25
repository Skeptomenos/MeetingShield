//! Identity regression tests: recurrence, copies, missing evidence, inconsistent ids.
//!
//! Source identities survive grouping. Swift `ReminderScheduler.CopyIdentity` groups true
//! copies across accounts and requires the original start when a series id is present.
//!
//! Every case drives the real adapter (`engine_adapter::EngineAdapter`) over the real engine
//! scheduler, with synthetic events only.

mod diagnostic_privacy;

use chrono::{DateTime, Duration, Local};
use meeting_shield::demo;
use meeting_shield::engine_adapter::EngineAdapter;
use meeting_shield::state::{
    Busy, Calendar, CalendarAccess, CalendarOptions, Event, EventType, Rsvp, State,
};

fn now() -> DateTime<Local> {
    Local::now()
}

/// A state with one account and one calendar, so only the event under test is in play.
fn bare() -> State {
    let mut state = State::default();
    state.now = now();
    state.accounts = vec![meeting_shield::state::Account {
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
    state.events.clear();
    state
}

fn event(id: &str, start: DateTime<Local>) -> Event {
    Event {
        id: id.to_string(),
        title: "Recurring review".to_string(),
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

/// Two instances of one series, carrying the UID and their own recurrence origin.
fn series(state: &mut State) {
    let start = state.now + Duration::minutes(2);
    let mut first = event("instance-a", start);
    first.ical_uid = Some("series-42@example.test".to_string());
    first.recurring_event_id = Some("series-42".to_string());
    first.original_start = Some(start.timestamp());
    let mut second = event("instance-b", start);
    second.ical_uid = Some("series-42@example.test".to_string());
    second.recurring_event_id = Some("series-42".to_string());
    second.original_start = Some((start + Duration::days(1)).timestamp());
    state.events = vec![first, second];
}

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

#[test]
fn dismissing_one_instance_leaves_the_other_series_instance_alerting() {
    let mut state = bare();
    series(&mut state);
    let mut engine = EngineAdapter::new();
    let preferences = engine.preferences(&state);
    let window_end = state.settings.visibility.end(state.now).timestamp();
    let report = engine.reconcile(
        &preferences,
        &state.events,
        state.now.timestamp(),
        window_end,
    );
    assert_eq!(report.due.len(), 2);

    // Dismiss the first instance through the same adapter the UI uses.
    engine.dismiss(&state.events[0]);
    let after = engine.reconcile(
        &preferences,
        &state.events,
        state.now.timestamp(),
        window_end,
    );

    assert_eq!(
        after.due,
        vec![state.events[1].id.clone()],
        "the other instance of the series keeps its alert: {after:?}"
    );
}

#[test]
fn two_instances_of_one_series_are_both_due_and_distinct() {
    let mut state = bare();
    series(&mut state);
    let report = derived(&mut state);

    assert_eq!(
        report.due.len(),
        2,
        "both instances need attention: {report:?}"
    );
    let unique: std::collections::BTreeSet<&String> = report.due.iter().collect();
    assert_eq!(unique.len(), 2, "and they are distinct ids: {report:?}");
    for id in &report.due {
        assert!(
            state.events.iter().any(|event| &event.id == id),
            "every due id resolves to a view event ({id})"
        );
    }
}

#[test]
fn only_verified_copies_group_across_accounts_and_keep_each_sources_decision() {
    let mut state = bare();
    let start = state.now + Duration::minutes(2);
    let mut work = event("copy-work", start);
    work.ical_uid = Some("copy@example.test".to_string());
    let mut personal = event("copy-personal", start);
    personal.account_id = "acct-personal".to_string();
    personal.calendar_id = "personal-primary".to_string();
    personal.ical_uid = Some("copy@example.test".to_string());

    state.accounts.push(meeting_shield::state::Account {
        id: "acct-personal".to_string(),
        display_name: "Personal".to_string(),
        email: "personal@example.test".to_string(),
        enabled: true,
    });
    state.calendars.push(Calendar {
        id: "personal-primary".to_string(),
        account_id: "acct-personal".to_string(),
        display_name: "Personal".to_string(),
        primary: true,
        selected: true,
        alert_enabled: true,
        lead_override: None,
        color: None,
        access: CalendarAccess::Full,
        options: CalendarOptions::default(),
    });
    state.events = vec![work, personal];
    for event in &mut state.events {
        event.links.push(meeting_shield::state::MeetingLink {
            kind: meeting_shield::state::LinkKind::GoogleMeet,
            url: "https://meet.google.com/abc-defg-hij".into(),
        });
    }

    state.refresh();
    assert_eq!(state.derived.agenda.len(), 2);
    assert_eq!(state.derived.due.len(), 1);
    let representative = state.alert.selected_reminder().unwrap().event.id.clone();
    assert!(state.event(&representative).is_some());
    let mut joined = state.clone();
    let intent = meeting_shield::state::LaunchIntent::Join(Box::new(
        joined.event(&representative).unwrap().clone(),
    ));
    assert!(joined.accept_launch(&intent));
    joined.events.retain(|e| e.id != representative);
    joined.refresh();
    assert!(joined.derived.due.is_empty());
    assert!(joined.can_alert_again(&joined.events[0]));
    for action in [
        meeting_shield::state::Action::Mute,
        meeting_shield::state::Action::ConfirmDismiss,
        meeting_shield::state::Action::Snooze(None),
    ] {
        let mut copy = state.clone();
        if action == meeting_shield::state::Action::ConfirmDismiss {
            copy.dispatch(meeting_shield::state::Action::RequestDismiss);
        }
        copy.dispatch(action.clone());
        copy.events.retain(|e| e.id != representative);
        copy.refresh();
        assert!(
            copy.derived.due.is_empty(),
            "{action:?} missed the surviving copy"
        );
    }

    for change in [
        "missing uid",
        "different uid",
        "missing origin",
        "changed end",
    ] {
        let mut separate = state.clone();
        let other = &mut separate.events[1];
        match change {
            "missing uid" => other.ical_uid = None,
            "different uid" => other.ical_uid = Some("different@example.test".into()),
            "missing origin" => other.recurring_event_id = Some("series".into()),
            _ => other.end += Duration::minutes(1),
        }
        separate.refresh();
        assert_eq!(separate.derived.due.len(), 2, "{change}");
        separate.dispatch(meeting_shield::state::Action::Mute);
        assert_eq!(separate.derived.due.len(), 1, "{change}");
    }
}

#[test]
fn an_occurrence_with_a_uid_but_no_series_is_still_reachable() {
    let mut state = bare();
    let start = state.now + Duration::minutes(2);
    let mut plain = event("plain-with-uid", start);
    plain.ical_uid = Some("plain@example.test".to_string());
    state.events = vec![plain];

    let report = derived(&mut state);
    assert_eq!(
        report.due,
        vec!["plain-with-uid".to_string()],
        "a UID alone must not hide the meeting: {report:?}"
    );
}

#[test]
fn missing_recurrence_evidence_does_not_hide_a_meeting() {
    let mut state = bare();
    let start = state.now + Duration::minutes(2);
    let mut orphan = event("orphan-instance", start);
    // An instance whose series is unknown: no UID, no series id, no origin.
    orphan.ical_uid = None;
    orphan.original_start = None;
    orphan.recurring_event_id = None;
    state.events = vec![orphan];

    let report = derived(&mut state);
    assert_eq!(report.due, vec!["orphan-instance".to_string()]);
}

#[test]
fn a_snooze_targets_the_meeting_the_scheduler_stored() {
    let mut state = demo::state();
    let meeting = state
        .alert
        .selected_reminder()
        .expect("a due meeting")
        .event
        .clone();

    state.dispatch(meeting_shield::state::Action::Snooze(None));

    assert!(
        !state.due().iter().any(|event| event.id == meeting.id),
        "the snoozed meeting leaves the due list"
    );
    let wake = state.derived.next_action_at.expect("a wake is armed");
    assert!(
        wake > state.now.timestamp(),
        "and the wake belongs to the snoozed occurrence"
    );
}

#[test]
fn migration_restores_the_scheduler_into_the_view_state() {
    let state = demo::migration_preview();
    let report = state.migration.as_ref().expect("the migration scene ran");

    // The restored scheduler must be the state's scheduler, not a copy inside the report.
    let wake = state
        .engine
        .scheduler()
        .next_action_at(state.now.timestamp());
    assert_eq!(
        wake, report.next_wake,
        "the report's wake and the state's engine wake are one scheduler"
    );
    assert!(report.applied >= 1, "a record was restored");
    assert!(
        !state.due().is_empty(),
        "the restored meeting reaches the ordinary view state: {:?}",
        state.derived
    );
}
