//! Read-only synthetic Swift migration scene.
//!
//! The scene runs the engine's real migration over synthetic payloads: a cached calendar
//! snapshot and a reminder-state array in the shapes the Swift app wrote. It never reads a file,
//! a database or a user payload, and it never writes anything.
//!
//! The engine decides every outcome ([`shield_engine::migration::preview`]); this module only
//! maps the result into view models and renders the report:
//!
//! - the restored scheduler and what it will alert next,
//! - every occurrence with its exact identity,
//! - the display metadata the Swift cache carried,
//! - one line per reminder record, with the outcome the engine reached and why.
//!
//! The scene proves recovery end to end through the adapter: [`preview_state`] builds the engine
//! result, then a second `refresh` drives the same [`crate::state::State`] the rest of the app
//! uses, so the migrated reminders reach the alert surface like any other.

use chrono::{DateTime, Duration, Local};
use shield_engine::Preferences;
use shield_engine::calendar::NormalizedEvent;
use shield_engine::migration::{self, Outcome};
use shield_engine::preferences::CalendarPreference;

use crate::state::{
    Account, Action, Busy, Calendar, CalendarAccess, CalendarOptions, Event, EventType,
    HealthAction, HealthLevel, MeetingLink, Rsvp, State, Surface,
};

/// Swift reference epoch: 2001-01-01 00:00:00 UTC.
const REFERENCE_EPOCH: i64 = 978_307_200;

/// One reminder record as the engine reported it.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionLine {
    /// The exact identity Swift stored, provider and all.
    pub identity: String,
    /// What the engine did with it.
    pub outcome: Outcome,
    /// The snooze the record asked for, in Unix seconds.
    pub snoozed_until: Option<i64>,
    /// True when the record carried a dismissal.
    pub dismissed: bool,
    /// True when the record was a legacy key without account or calendar.
    pub legacy: bool,
}

impl ActionLine {
    /// The outcome in words.
    pub fn label(&self) -> &'static str {
        match self.outcome {
            Outcome::Applied => "Restored",
            Outcome::Unscoped => "Unscoped legacy key",
            Outcome::Blocked => "Migration blocked",
            Outcome::UnsupportedProvider => "Unsupported provider",
            Outcome::MissingOccurrence => "Occurrence not in the cache",
            Outcome::AmbiguousOccurrence => "Ambiguous occurrence",
            Outcome::Ineligible => "Not eligible for an alert",
            Outcome::Expired => "Expired",
            Outcome::ConflictingActions => "Conflicting actions",
            Outcome::NoAction => "Nothing to restore",
            Outcome::MaterialMismatch => "Changed since dismissal",
            Outcome::EndMismatch => "End time changed",
        }
    }

    /// True when the engine restored this record.
    pub fn applied(&self) -> bool {
        self.outcome == Outcome::Applied
    }
}

/// One occurrence the cache carried.
#[derive(Clone, Debug, PartialEq)]
pub struct EventLine {
    pub identity: String,
    pub title: String,
    pub start: DateTime<Local>,
    pub end: DateTime<Local>,
    pub calendar_label: String,
}

/// One account and its calendars, as the cache carried them.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountLine {
    pub id: String,
    pub display_name: String,
    pub calendars: Vec<String>,
}

/// Everything the migration scene shows.
#[derive(Clone, Debug, PartialEq)]
pub struct MigrationReport {
    /// One line per reminder record, in payload order.
    pub actions: Vec<ActionLine>,
    /// How many records the engine restored.
    pub applied: usize,
    /// How many records were retained for review.
    pub retained: usize,
    /// The occurrences the restored scheduler still holds.
    pub scheduled: Vec<String>,
    /// When the scheduler next has to act, in Unix seconds.
    pub next_wake: Option<i64>,
    /// The occurrences the cache carried.
    pub events: Vec<EventLine>,
    /// The accounts and calendars the cache carried.
    pub accounts: Vec<AccountLine>,
    /// When Swift fetched the snapshot, in Unix seconds.
    pub cached_at: i64,
}

impl MigrationReport {
    /// Records that need a person's attention.
    pub fn review_needed(&self) -> Vec<&ActionLine> {
        self.actions.iter().filter(|line| !line.applied()).collect()
    }

    /// The report's one-line summary.
    pub fn summary(&self) -> String {
        format!(
            "{} restored · {} retained · {} occurrences",
            self.applied,
            self.retained,
            self.events.len()
        )
    }
}

/// The synthetic cache payload: three accounts' worth of one work calendar, built from `now`.
fn cache_payload(now: DateTime<Local>) -> String {
    let reference = |offset: Duration| reference(now + offset);
    format!(
        r##"{{
  "cachedAt": {cached_at},
  "accounts": {{
    "acct-work": {{
      "account": {{ "id": "acct-work", "displayName": "Work" }},
      "calendars": [
        {{
          "id": "acct-work::work-primary",
          "sourceCalendarID": "work-primary",
          "accountID": "acct-work",
          "accountDisplayName": "Work",
          "displayName": "Work",
          "isPrimary": true,
          "isSelected": true,
          "colorHex": "#3b82f6",
          "accessRole": "owner"
        }}
      ],
      "fetchedAt": {cached_at},
      "coverage": {{
        "calendarIDs": ["acct-work::work-primary"],
        "window": {{ "start": {window_start}, "end": {window_end} }}
      }}
    }},
    "acct-personal": {{
      "account": {{ "id": "acct-personal", "displayName": "Personal" }},
      "calendars": [
        {{
          "id": "acct-personal::personal-primary",
          "sourceCalendarID": "personal-primary",
          "accountID": "acct-personal",
          "accountDisplayName": "Personal",
          "displayName": "Personal",
          "isPrimary": true,
          "isSelected": true,
          "colorHex": "#22c55e",
          "accessRole": "owner"
        }}
      ],
      "fetchedAt": {cached_at}
    }}
  }},
  "events": [
    {{
      "providerID": "google",
      "eventID": "standup-2026-09-14",
      "calendarID": "acct-work::work-primary",
      "accountID": "acct-work",
      "iCalUID": "standup-2026-09-14@example.test",
      "calendarDisplayName": "Work",
      "accountDisplayName": "Work",
      "isFromCache": true,
      "recurringEventID": null,
      "originalStartDate": null,
      "title": "Daily standup",
      "startDate": {standup_start},
      "endDate": {standup_end},
      "timeZoneIdentifier": "Europe/Berlin",
      "eventType": "default",
      "status": "confirmed",
      "rsvpStatus": "accepted",
      "busyState": "busy",
      "isAllDay": false,
      "organizerDomain": "example.test",
      "attendeeDomains": ["example.test"],
      "location": null,
      "meetingRoom": null,
      "eventDescription": null,
      "conferenceLinks": [
        {{ "url": "https://meet.google.com/abc-defg-hij", "kind": "googleMeet", "source": "conferenceMetadata" }}
      ],
      "htmlLink": null,
      "updatedAt": {cached_at}
    }},
    {{
      "providerID": "google",
      "eventID": "design-review-2026-09-14",
      "calendarID": "acct-work::work-primary",
      "accountID": "acct-work",
      "iCalUID": "design-review-2026-09-14@example.test",
      "calendarDisplayName": "Work",
      "accountDisplayName": "Work",
      "isFromCache": true,
      "recurringEventID": null,
      "originalStartDate": null,
      "title": "Design review",
      "startDate": {review_start},
      "endDate": {review_end},
      "timeZoneIdentifier": "Europe/Berlin",
      "eventType": "default",
      "status": "confirmed",
      "rsvpStatus": "accepted",
      "busyState": "busy",
      "isAllDay": false,
      "organizerDomain": "example.test",
      "attendeeDomains": ["example.test"],
      "location": null,
      "meetingRoom": null,
      "eventDescription": null,
      "conferenceLinks": [],
      "htmlLink": null,
      "updatedAt": {cached_at}
    }},
    {{
      "providerID": "google",
      "eventID": "past-1-1-2026-09-14",
      "calendarID": "acct-work::work-primary",
      "accountID": "acct-work",
      "iCalUID": "past-1-1@example.test",
      "calendarDisplayName": "Work",
      "accountDisplayName": "Work",
      "isFromCache": true,
      "recurringEventID": null,
      "originalStartDate": null,
      "title": "Yesterday's retro",
      "startDate": {past_start},
      "endDate": {past_end},
      "timeZoneIdentifier": "Europe/Berlin",
      "eventType": "default",
      "status": "confirmed",
      "rsvpStatus": "accepted",
      "busyState": "busy",
      "isAllDay": false,
      "organizerDomain": "example.test",
      "attendeeDomains": ["example.test"],
      "location": null,
      "meetingRoom": null,
      "eventDescription": null,
      "conferenceLinks": [],
      "htmlLink": null,
      "updatedAt": {cached_at}
    }},
    {{
      "providerID": "google",
      "eventID": "dentist-2026-09-14",
      "calendarID": "acct-personal::personal-primary",
      "accountID": "acct-personal",
      "iCalUID": "dentist-2026-09-14@example.test",
      "calendarDisplayName": "Personal",
      "accountDisplayName": "Personal",
      "isFromCache": true,
      "recurringEventID": null,
      "originalStartDate": null,
      "title": "Dentist",
      "startDate": {dentist_start},
      "endDate": {dentist_end},
      "timeZoneIdentifier": "Europe/Berlin",
      "eventType": "default",
      "status": "confirmed",
      "rsvpStatus": "accepted",
      "busyState": "busy",
      "isAllDay": false,
      "organizerDomain": "example.test",
      "attendeeDomains": ["example.test"],
      "location": null,
      "meetingRoom": null,
      "eventDescription": null,
      "conferenceLinks": [],
      "htmlLink": null,
      "updatedAt": {cached_at}
    }}
  ]
}}"##,
        cached_at = reference(Duration::minutes(-1)),
        window_start = reference(Duration::hours(-2)),
        window_end = reference(Duration::hours(24)),
        standup_start = reference(Duration::minutes(2)),
        standup_end = reference(Duration::minutes(17)),
        review_start = reference(Duration::minutes(2)),
        review_end = reference(Duration::minutes(47)),
        past_start = reference(Duration::hours(-25)),
        past_end = reference(Duration::hours(-24)),
        dentist_start = reference(Duration::hours(5)),
        dentist_end = reference(Duration::hours(6)),
    )
}

/// The synthetic reminder payload: one record per migration outcome the scene shows.
fn reminder_payload(now: DateTime<Local>) -> String {
    let reference = |offset: Duration| reference(now + offset);
    let updated = reference(Duration::minutes(-1));
    // A fingerprint the engine cannot match: the record is retained for review instead of
    // being replayed, which is the case this scene exists to show.
    let dismissed = "swift-material-stale".to_string();
    format!(
        r##"[
  {{
    "occurrenceKey": {{
      "providerID": "google",
      "eventID": "standup-2026-09-14",
      "originalStartDate": null,
      "accountID": "acct-work",
      "calendarID": "acct-work::work-primary"
    }},
    "snoozedUntil": {snooze},
    "dismissedFingerprint": null,
    "mutedUntilEventEnd": false,
    "updatedAt": {updated},
    "legacyRecoveryDeadline": null,
    "legacyMigrationBlocked": null,
    "legacyObservedSource": null,
    "acknowledgement": null
  }},
  {{
    "occurrenceKey": {{
      "providerID": "google",
      "eventID": "design-review-2026-09-14",
      "originalStartDate": null,
      "accountID": "acct-work",
      "calendarID": "acct-work::work-primary"
    }},
    "snoozedUntil": null,
    "dismissedFingerprint": {{ "value": "{dismissed}" }},
    "mutedUntilEventEnd": false,
    "updatedAt": {updated},
    "legacyRecoveryDeadline": null,
    "legacyMigrationBlocked": null,
    "legacyObservedSource": null,
    "acknowledgement": null
  }},
  {{
    "occurrenceKey": {{
      "providerID": "google",
      "eventID": "past-1-1-2026-09-14",
      "originalStartDate": null,
      "accountID": "acct-work",
      "calendarID": "acct-work::work-primary"
    }},
    "snoozedUntil": {expired_snooze},
    "dismissedFingerprint": null,
    "mutedUntilEventEnd": false,
    "updatedAt": {updated},
    "legacyRecoveryDeadline": null,
    "legacyMigrationBlocked": null,
    "legacyObservedSource": null,
    "acknowledgement": null
  }},
  {{
    "occurrenceKey": {{
      "providerID": "google",
      "eventID": "legacy-unscoped",
      "originalStartDate": null,
      "accountID": null,
      "calendarID": null
    }},
    "snoozedUntil": null,
    "dismissedFingerprint": null,
    "mutedUntilEventEnd": false,
    "updatedAt": {updated},
    "legacyRecoveryDeadline": null,
    "legacyMigrationBlocked": true,
    "legacyObservedSource": null,
    "acknowledgement": null
  }},
  {{
    "occurrenceKey": {{
      "providerID": "outlook",
      "eventID": "external-1",
      "originalStartDate": null,
      "accountID": "acct-work",
      "calendarID": "acct-work::work-primary"
    }},
    "snoozedUntil": null,
    "dismissedFingerprint": null,
    "mutedUntilEventEnd": false,
    "updatedAt": {updated},
    "legacyRecoveryDeadline": null,
    "legacyMigrationBlocked": null,
    "legacyObservedSource": null,
    "acknowledgement": null
  }}
]"##,
        snooze = reference(Duration::minutes(5)),
        expired_snooze = reference(Duration::hours(-23)),
        updated = updated,
        dismissed = dismissed,
    )
}

/// The synthetic preferences the migration is verified against.
fn preferences() -> Preferences {
    let mut preferences = Preferences::default();
    preferences.default_lead_time = 120;
    preferences.global_snooze_duration = 120;
    preferences.sound_enabled = false;
    preferences.select_calendars([
        "acct-work::work-primary".to_string(),
        "acct-personal::personal-primary".to_string(),
    ]);
    for calendar in ["acct-work::work-primary", "acct-personal::personal-primary"] {
        let mut entry = CalendarPreference::defaults(calendar);
        entry.alerts_enabled = true;
        preferences
            .calendar_settings
            .insert(calendar.to_string(), entry);
    }
    preferences
}

/// Runs the migration and returns the report the scene renders.
pub fn report(now: DateTime<Local>) -> Option<MigrationReport> {
    let preview = analysis(now)?;
    Some(report_of(&preview, now))
}

/// Runs the engine migration exactly once.
///
/// Both the report and the scene are built from this one result, so the scheduler, the
/// occurrences and the display metadata can never describe different runs.
fn analysis(now: DateTime<Local>) -> Option<migration::Preview> {
    let cache = cache_payload(now);
    let reminders = reminder_payload(now);
    migration::preview(
        cache.as_bytes(),
        reminders.as_bytes(),
        now.timestamp(),
        &preferences(),
    )
    .ok()
}

/// The report for an already-run migration.
fn report_of(preview: &migration::Preview, now: DateTime<Local>) -> MigrationReport {
    let actions: Vec<ActionLine> = preview
        .actions
        .iter()
        .map(|action| ActionLine {
            identity: action.record.occurrence.to_string(),
            outcome: action.outcome,
            snoozed_until: action.record.snoozed_until,
            dismissed: action.record.dismissed_fingerprint.is_some(),
            legacy: action.record.is_legacy(),
        })
        .collect();

    let events: Vec<EventLine> = preview
        .events
        .iter()
        .map(|event| EventLine {
            identity: identity_of(event),
            title: event.title.clone(),
            start: local_time(event.start),
            end: local_time(event.end),
            calendar_label: label_of(preview, event),
        })
        .collect();

    let accounts: Vec<AccountLine> = preview
        .display
        .accounts
        .iter()
        .map(|account| AccountLine {
            id: account.id.clone(),
            display_name: account.display_name.clone(),
            calendars: account
                .calendars
                .iter()
                .map(|calendar| calendar.display_name.trim().to_string())
                .collect(),
        })
        .collect();

    let applied = actions.iter().filter(|line| line.applied()).count();
    let retained = actions.len() - applied;
    let scheduled: Vec<String> = preview
        .scheduler
        .due(now.timestamp())
        .iter()
        .map(|meeting| meeting.title.clone())
        .collect();

    MigrationReport {
        actions,
        applied,
        retained,
        scheduled,
        next_wake: preview.scheduler.next_action_at(now.timestamp()),
        events,
        accounts,
        cached_at: preview.display.cached_at,
    }
}

/// The calendar name Swift would show for an occurrence: the cached display name, trimmed,
/// and never an account-scoped identifier.
fn label_of(preview: &migration::Preview, event: &NormalizedEvent) -> String {
    let display = preview.display.events.iter().find(|display| {
        display.identity.account == event.account
            && display.identity.calendar == event.calendar
            && display.identity.event == event.id
    });
    match display {
        Some(display) => display.calendar_label().trim().to_string(),
        None => unscoped(&event.calendar)
            .rsplit("::")
            .next()
            .unwrap_or(&event.calendar)
            .to_string(),
    }
}

/// The occurrence's exact identity, provider and all.
fn identity_of(event: &NormalizedEvent) -> String {
    // `<account>::<calendar>::<event>`, with the calendar's own account prefix removed so the
    // account appears exactly once. This mirrors `EventIdentity`'s display form.
    format!(
        "{}::{}::{}",
        event.account,
        unscoped(&event.calendar),
        event.id
    )
}

fn local_time(unix: i64) -> DateTime<Local> {
    crate::engine_adapter::local_time(unix)
}

fn reference(at: DateTime<Local>) -> i64 {
    at.timestamp() - REFERENCE_EPOCH
}

/// A full state that shows the migration scene.
///
/// The migrated reminders are then handed to the ordinary refresh path, so the alert surface
/// offers exactly what the restored scheduler says is due. Read-only: nothing is written.
pub fn preview_state(now: DateTime<Local>) -> State {
    let Some(preview) = analysis(now) else {
        let mut empty = crate::demo::state();
        empty.now = now;
        empty.events.clear();
        empty.surface = Surface::Migration;
        empty.refresh();
        empty.effects.clear();
        return empty;
    };

    let mut state = crate::demo::state();
    state.now = now;
    state.month.today = now.date_naive();

    // The occurrences the migration actually read, not the demo's own meetings.
    state.events = preview.events.iter().map(migrated_event).collect();
    state.accounts = migrated_accounts(&preview);
    state.calendars = migrated_calendars(&preview);
    state.migration = Some(report_of(&preview, now));

    // The restored scheduler becomes the state's scheduler, then the ordinary refresh rebuilds
    // the agenda and alerts from it: a migrated snooze or dismissal is live, not reported.
    state.engine.restore_scheduler(preview.scheduler);
    state.refresh();

    state.surface = Surface::Migration;
    state.health = crate::state::Health {
        level: HealthLevel::Healthy,
        title: "Migration reviewed".to_string(),
        coverage: state
            .migration
            .as_ref()
            .map(MigrationReport::summary)
            .unwrap_or_else(|| "No preview".to_string()),
        schedule: "Read-only: synthetic Swift payloads, nothing written".to_string(),
        actions: vec![HealthAction::OpenSettings],
    };
    state.effects.clear();
    state
}

/// One cached occurrence as the view model the rest of the app uses.
///
/// The identity fields travel unchanged, so the adapter derives the same occurrence the
/// migration scheduler holds.
fn migrated_event(event: &NormalizedEvent) -> Event {
    Event {
        id: event.id.clone(),
        title: event.title.clone(),
        start: local_time(event.start),
        end: local_time(event.end),
        calendar_id: unscoped(&event.calendar),
        account_id: event.account.clone(),
        all_day: event.is_all_day,
        from_cache: true,
        room: event.meeting_room.clone(),
        links: event.links().iter().map(view_link).collect(),
        rsvp: view_rsvp(event.rsvp),
        busy: view_busy(event.busy),
        kind: view_event_type(event.event_type),
        ical_uid: event.ical_uid.clone(),
        original_start: event.original_start,
        recurring_event_id: event.recurring_event_id.clone(),
    }
}

fn migrated_accounts(preview: &migration::Preview) -> Vec<Account> {
    preview
        .display
        .accounts
        .iter()
        .map(|account| Account {
            id: account.id.clone(),
            display_name: account.display_name.trim().to_string(),
            email: String::new(),
            enabled: true,
        })
        .collect()
}

fn migrated_calendars(preview: &migration::Preview) -> Vec<Calendar> {
    let mut calendars = Vec::new();
    for account in &preview.display.accounts {
        for calendar in &account.calendars {
            calendars.push(Calendar {
                id: unscoped(&calendar.id),
                account_id: account.id.clone(),
                display_name: calendar.display_name.trim().to_string(),
                primary: calendar.is_primary,
                selected: calendar.is_selected,
                alert_enabled: calendar.is_selected,
                lead_override: None,
                color: calendar.color_hex.clone(),
                access: view_access(calendar.access_role.as_deref()),
                options: CalendarOptions::default(),
            });
        }
    }
    calendars
}

/// The calendar id without its account prefix.
fn unscoped(calendar: &str) -> String {
    match calendar.split_once("::") {
        Some((_, calendar)) => calendar.to_string(),
        None => calendar.to_string(),
    }
}

fn view_link(link: &shield_engine::links::MeetingLink) -> MeetingLink {
    crate::engine_adapter::view_link(link)
}

fn view_rsvp(rsvp: shield_engine::calendar::Rsvp) -> Rsvp {
    use shield_engine::calendar::Rsvp as Engine;
    match rsvp {
        Engine::Accepted => Rsvp::Accepted,
        Engine::Tentative => Rsvp::Tentative,
        Engine::NeedsAction => Rsvp::NeedsAction,
        Engine::Declined => Rsvp::Declined,
        Engine::Unknown => Rsvp::Unknown,
    }
}

fn view_busy(busy: shield_engine::calendar::Busy) -> Busy {
    use shield_engine::calendar::Busy as Engine;
    match busy {
        Engine::Busy => Busy::Busy,
        Engine::Free => Busy::Free,
        Engine::Unknown => Busy::Unknown,
    }
}

fn view_event_type(kind: shield_engine::calendar::EventType) -> EventType {
    use shield_engine::calendar::EventType as Engine;
    match kind {
        Engine::Default => EventType::Default,
        Engine::FocusTime => EventType::FocusTime,
        Engine::OutOfOffice => EventType::OutOfOffice,
        Engine::WorkingLocation => EventType::WorkingLocation,
        Engine::Birthday => EventType::Birthday,
        Engine::FromGmail => EventType::FromGmail,
        Engine::Unknown => EventType::Unknown,
    }
}

fn view_access(role: Option<&str>) -> CalendarAccess {
    match role {
        None | Some("owner") | Some("writer") | Some("writerWithoutPrivateAccess") => {
            CalendarAccess::Full
        }
        Some("freeBusyReader") => CalendarAccess::Limited,
        Some("none") => CalendarAccess::None,
        Some(_) => CalendarAccess::Limited,
    }
}

/// The migration scene.
pub fn view(state: &State) -> rune::El {
    use rune::tok::type_;
    use rune::{col, el, row, text};

    let t = crate::ui::theme(state);
    let Some(report) = state.migration.as_ref() else {
        return col()
            .key("migration-empty")
            .w_full()
            .h_full()
            .center()
            .fill(t.bg)
            .child(
                text("No migration preview")
                    .font(type_::BODY)
                    .color(t.text2),
            );
    };

    let mut body = col()
        .key("migration")
        .w_full()
        .h_full()
        .gap(16.0)
        .padding(24.0);

    body = body
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    text("Swift migration")
                        .key("migration-title")
                        .font(type_::TITLE)
                        .color(t.text),
                )
                .child(
                    text(report.summary())
                        .key("migration-summary")
                        .font(type_::LABEL)
                        .color(t.text2),
                ),
        )
        .child(crate::ui::caption(
            &t,
            "Synthetic payloads only. Records are verified against the cache, never replayed by guesswork.",
        ));

    let mut actions = col().key("migration-actions").w_full().gap(6.0);
    for (index, line) in report.actions.iter().enumerate() {
        actions = actions.child(
            row()
                .key(format!("migration-action-{index}"))
                .w_full()
                .items_center()
                .gap(10.0)
                .child(
                    text(line.label())
                        .font(type_::LABEL)
                        .color(if line.applied() { t.success } else { t.warning }),
                )
                .child(
                    text(&line.identity)
                        .font(type_::LABEL)
                        .color(t.text2)
                        .truncate()
                        .grow(1.0),
                ),
        );
    }
    body = body.child(crate::ui::section(
        &t,
        "Reminder records",
        vec![crate::ui::card(&t, "migration-records", vec![actions])],
    ));

    let mut scheduled = col().w_full().gap(4.0);
    if report.scheduled.is_empty() {
        scheduled = scheduled.child(crate::ui::caption(
            &t,
            "Nothing is due from the restored state.",
        ));
    }
    for title in &report.scheduled {
        scheduled = scheduled.child(
            text(title)
                .font(type_::BODY)
                .color(t.text)
                .key(format!("migration-due-{}", title.len())),
        );
    }
    body = body.child(crate::ui::section(
        &t,
        "Restored scheduler",
        vec![crate::ui::card(&t, "migration-scheduler", vec![scheduled])],
    ));

    let mut calendar_lines = col().w_full().gap(2.0);
    for account in &report.accounts {
        calendar_lines = calendar_lines.child(
            text(format!(
                "{} · {}",
                account.display_name,
                account.calendars.join(", ")
            ))
            .font(type_::LABEL)
            .color(t.text2)
            .wrap(),
        );
    }
    body = body.child(crate::ui::section(
        &t,
        "Display metadata",
        vec![crate::ui::card(
            &t,
            "migration-display",
            vec![calendar_lines],
        )],
    ));

    body = body.child(
        row()
            .gap(12.0)
            .child(crate::ui::button(
                &t,
                "migration-open-alert",
                "Show the restored alert",
                crate::ui::ButtonKind::Neutral,
                Action::PreviewAlert,
            ))
            .child(crate::ui::button(
                &t,
                "migration-back",
                "Back to the agenda",
                crate::ui::ButtonKind::Quiet,
                Action::CloseSettings,
            )),
    );

    el().key("migration-scroll")
        .w_full()
        .h_full()
        .scroll(rune::ScrollSpec::default())
        .fill(t.bg)
        .child(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Local> {
        Local::now()
    }

    #[test]
    fn the_report_keeps_exact_identities_and_every_record() {
        let report = report(now()).expect("the synthetic payloads decode");
        assert_eq!(report.actions.len(), 5, "one line per reminder record");
        assert!(
            report
                .actions
                .iter()
                .any(|line| line.identity.contains("acct-work::acct-work::work-primary")),
            "identities stay account and calendar scoped: {:?}",
            report.actions
        );
        assert!(report.actions.iter().all(|line| !line.identity.is_empty()));
    }

    #[test]
    fn the_engine_restores_the_snooze_and_retains_the_rest() {
        let report = report(now()).expect("the synthetic payloads decode");
        assert!(report.applied >= 1, "the snoozed standup is restored");
        assert!(report.retained >= 1, "the rest is retained for review");
        assert_eq!(report.applied + report.retained, report.actions.len());
    }

    #[test]
    fn every_retained_record_names_its_reason() {
        let report = report(now()).expect("the synthetic payloads decode");
        for line in report.review_needed() {
            assert_ne!(line.label(), "Nothing to restore");
            assert!(!line.identity.is_empty());
        }
    }

    #[test]
    fn the_scheduler_keeps_what_the_migration_restored() {
        let report = report(now()).expect("the synthetic payloads decode");
        assert!(
            report.next_wake.is_some(),
            "the restored scheduler has a wake time"
        );
        assert!(!report.scheduled.is_empty(), "and something due");
    }

    #[test]
    fn display_metadata_survives_the_migration() {
        let report = report(now()).expect("the synthetic payloads decode");
        assert_eq!(report.accounts.len(), 2);
        assert_eq!(report.events.len(), 4);
        let labels: Vec<&str> = report
            .events
            .iter()
            .map(|event| event.calendar_label.as_str())
            .collect();
        assert!(
            labels.contains(&"Work") && labels.contains(&"Personal"),
            "each occurrence keeps the cached display name: {labels:?}"
        );
        assert!(
            labels
                .iter()
                .all(|label| !label.contains("::") && !label.is_empty()),
            "a label is a name, never an account-scoped identifier: {labels:?}"
        );
        assert!(
            report
                .events
                .iter()
                .all(|event| event.identity.matches("acct-").count() == 1),
            "the account appears once in an identity: {:?}",
            report
                .events
                .iter()
                .map(|event| &event.identity)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_migrated_snooze_survives_the_actual_refresh() {
        let state = preview_state(now());

        // The scene holds the migrated occurrences, not the demo's.
        assert_eq!(state.events.len(), 4, "four cached occurrences");
        assert!(
            state.events.iter().all(|event| event.from_cache),
            "and every one of them came from the cache"
        );

        // The restored snooze is live: the standup is not due, and the wake is its danger point.
        assert!(
            !state
                .derived
                .due
                .contains(&"standup-2026-09-14".to_string()),
            "a migrated snooze keeps the meeting quiet: {:?}",
            state.derived
        );
        let standup = state
            .event("standup-2026-09-14")
            .expect("the standup is in the state");
        assert_eq!(
            state.derived.next_action_at,
            Some(standup.start.timestamp() - 10),
            "the scheduler's next action is the migrated snooze deadline"
        );

        // The sibling is untouched by the snooze.
        assert!(
            state
                .derived
                .due
                .contains(&"design-review-2026-09-14".to_string()),
            "the sibling meeting still alerts: {:?}",
            state.derived
        );
    }

    #[test]
    fn the_scene_retains_no_demo_occurrence() {
        let state = preview_state(now());
        let ids: Vec<&str> = state.events.iter().map(|event| event.id.as_str()).collect();
        let expected = [
            "standup-2026-09-14",
            "design-review-2026-09-14",
            "past-1-1-2026-09-14",
            "dentist-2026-09-14",
        ];
        assert_eq!(
            ids.len(),
            expected.len(),
            "exactly the migrated occurrences: {ids:?}"
        );
        for id in expected {
            assert!(ids.contains(&id), "{id} is present: {ids:?}");
        }
    }

    #[test]
    fn the_scene_drives_the_real_runtime_and_stays_read_only() {
        use rune::{Env, Runtime};

        let mut state = preview_state(now());
        let events_before = state.events.len();
        let mut rt = Runtime::new(
            std::mem::take(&mut state),
            crate::ui::app_view,
            Surface::Migration.size(),
            Env::new(true, 2.0),
        );
        rt.frame(0.0);
        assert!(rt.find("migration").is_some(), "the report renders");
        assert!(rt.find("migration-summary").is_some());
        assert_eq!(
            rt.state.events.len(),
            events_before,
            "the scene never rewrites the demo's events"
        );
        assert!(
            rt.state.effects.is_empty(),
            "and it queues no effect: {:?}",
            rt.state.effects
        );
    }
}
