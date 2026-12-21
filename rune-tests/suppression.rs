//! Suppression semantics: acknowledge, mute, and the queries that read them.
//!
//! Swift keeps four distinct decisions per occurrence (`ReminderStateStore`): snooze,
//! dismissal, join acknowledgement and mute until end. The engine scheduler now has one API
//! each — `snooze`, `dismiss`, `acknowledge`/`clear_acknowledgement`, `mute` — plus
//! `due_with_acknowledgements`. The adapter must expose them without collapsing any two.
//!
//! Required adapter surface:
//!
//! ```text
//! pub fn acknowledge(&mut self, event: &Event);
//! pub fn clear_acknowledgement(&mut self, event: &Event);
//! pub fn mute(&mut self, event: &Event);
//! pub fn is_acknowledged(&self, event: &Event, now: i64) -> bool;
//! ```
//!
//! `is_acknowledged` takes the clock because an acknowledgement is only observable as "in the
//! inclusive due list and not the exclusive one"; that comparison needs `now`.
//!
//! `is_muted` has no public scheduler query yet, so these tests pin the mute's *effect* (the
//! occurrence never returns to the due list, even after a retitle) rather than a flag. If the
//! UI needs the flag, the engine needs `pub fn is_muted(&self, meeting: &Meeting) -> bool`.

use chrono::{DateTime, Duration, Local};
use meeting_shield::engine_adapter::EngineAdapter;
use meeting_shield::state::{
    Account, Busy, Calendar, CalendarAccess, CalendarOptions, Event, EventType, Rsvp, State,
};

fn now() -> DateTime<Local> {
    Local::now()
}

fn two_meetings() -> State {
    let now = now();
    let start = now + Duration::minutes(2);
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
    state.events = vec![
        meeting("standup", start),
        meeting("review", start - Duration::seconds(15)),
    ];
    state
}

fn meeting(id: &str, start: DateTime<Local>) -> Event {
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

fn reconcile(engine: &mut EngineAdapter, state: &State) -> meeting_shield::engine_adapter::Derived {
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
fn acknowledging_stops_one_meeting_and_keeps_its_sibling() {
    let state = two_meetings();
    let mut engine = EngineAdapter::new();
    let before = reconcile(&mut engine, &state);
    assert_eq!(before.due.len(), 2);

    engine.acknowledge(&state.events[0]);
    let after = reconcile(&mut engine, &state);

    assert_eq!(
        after.due,
        vec!["review".to_string()],
        "only the joined meeting stops: {after:?}"
    );
    assert!(engine.is_acknowledged(&state.events[0], state.now.timestamp()));
    assert!(!engine.is_acknowledged(&state.events[1], state.now.timestamp()));
}

#[test]
fn an_acknowledgement_is_not_a_dismissal() {
    let state = two_meetings();
    let mut engine = EngineAdapter::new();
    reconcile(&mut engine, &state);
    engine.acknowledge(&state.events[0]);

    // A dismissal is durable until the meeting changes materially; an acknowledgement is a
    // join and can be retracted. The engine keeps them apart, and so must the adapter.
    assert!(engine.is_acknowledged(&state.events[0], state.now.timestamp()));
    engine.clear_acknowledgement(&state.events[0]);
    assert!(!engine.is_acknowledged(&state.events[0], state.now.timestamp()));

    let after = reconcile(&mut engine, &state);
    assert_eq!(
        after.due.len(),
        2,
        "clearing brings the reminder back: {after:?}"
    );
}

#[test]
fn muting_holds_until_the_meeting_ends_and_has_no_undo() {
    let state = two_meetings();
    let mut engine = EngineAdapter::new();
    reconcile(&mut engine, &state);

    engine.mute(&state.events[0]);

    let after = reconcile(&mut engine, &state);
    assert_eq!(
        after.due,
        vec!["review".to_string()],
        "a muted meeting does not alert: {after:?}"
    );
    assert!(
        !engine.is_acknowledged(&state.events[0], state.now.timestamp()),
        "a mute is not an acknowledgement"
    );
}

#[test]
fn a_dismissal_is_not_an_acknowledgement() {
    let state = two_meetings();
    let mut engine = EngineAdapter::new();
    reconcile(&mut engine, &state);

    engine.dismiss(&state.events[0]);
    assert!(!engine.is_acknowledged(&state.events[0], state.now.timestamp()));
}

#[test]
fn a_muted_meeting_stays_muted_after_it_is_retitled() {
    let mut state = two_meetings();
    let mut engine = EngineAdapter::new();
    reconcile(&mut engine, &state);

    engine.mute(&state.events[0]);
    // The regression: a retitled mute came back to the due list.
    state.events[0].title = "Renamed after the mute".to_string();
    state.events[0].room = Some("Room 9".to_string());
    let after = reconcile(&mut engine, &state);

    assert_eq!(
        after.due,
        vec!["review".to_string()],
        "a mute survives retitling: {after:?}"
    );
}

#[test]
fn a_join_replaces_a_snooze_and_a_mute_refuses_a_join() {
    let state = two_meetings();
    let mut engine = EngineAdapter::new();
    reconcile(&mut engine, &state);

    engine.snooze(&state.events[0], state.now.timestamp() + 60);
    engine.acknowledge(&state.events[0]);
    assert!(
        engine.is_acknowledged(&state.events[0], state.now.timestamp()),
        "the join replaces the snooze"
    );

    engine.mute(&state.events[1]);
    engine.acknowledge(&state.events[1]);
    assert!(
        !engine.is_acknowledged(&state.events[1], state.now.timestamp()),
        "a muted meeting refuses a join"
    );
}
