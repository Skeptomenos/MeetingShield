//! The seam between the Rune UI state and `shield_engine`.
//!
//! Integration owns this file. It is the only place that knows the engine's types.
//!
//! What the engine owns, per its brief: calendar normalization and filtering, meeting-link
//! identification, scheduling, lead times, reminder grouping, snooze recovery and dismissal
//! state. The UI never re-implements those rules; it maps its view models into
//! [`shield_engine::Preferences`] and [`shield_engine::calendar::NormalizedEvent`], asks
//! [`Scheduler::reconcile_events`] for the filtered and scheduled result, and maps the answer
//! back to view event ids.
//!
//! A dismissal is final until the meeting changes materially; a join acknowledgement is not.
//! "Alert again" clears the acknowledgement through [`EngineAdapter::clear_acknowledgement`],
//! so the shell keeps no suppression state of its own.

use chrono::{Local, TimeZone};
use shield_engine::calendar::{
    self, Busy as EngineBusy, EventStatus, EventType as EngineEventType, NormalizedEvent,
    Rsvp as EngineRsvp,
};
use shield_engine::links::{LinkKind as EngineLinkKind, LinkSource, MeetingLink as EngineLink};
use shield_engine::preferences::{
    BrowserSelection as EngineBrowser, CalendarPreference, Preferences, VisibilityWindow,
};
use shield_engine::{Meeting, Scheduler};

use crate::state::{
    Busy, Calendar, Event, EventType, LinkKind, MeetingLink, Rsvp, State, VisibilityKind,
};

/// What the engine derived for the current state.
#[derive(Clone, Debug, Default)]
pub struct Derived {
    /// View event ids in the agenda window, ordered by start then title.
    pub agenda: Vec<String>,
    /// The next meeting that has not started, inside the window.
    pub next: Option<String>,
    /// View event ids whose reminder is due now, earliest first.
    pub due: Vec<String>,
    /// Due meetings grouped into clusters that overlap in time.
    pub overlaps: Vec<Vec<String>>,
    /// The next moment a reminder fires or a meeting ends, in Unix seconds.
    pub next_action_at: Option<i64>,
}

/// Wraps the engine's scheduler and translates between its types and the view models.
#[derive(Clone, Debug, Default)]
pub struct EngineAdapter {
    scheduler: Scheduler,
}

impl EngineAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// The engine's view of the user's choices, built from the view models.
    ///
    /// Calendar ids are account-scoped here (`<account>::<calendar>`), which is the
    /// engine's id shape, so aliases and per-calendar preferences line up.
    pub fn preferences(&self, state: &State) -> Preferences {
        // The selection fields are private to the engine; they are set through its API below.
        let mut prefs = Preferences::default();
        prefs.default_browser = EngineBrowser {
            browser: browser_id(state.settings.browser.browser).to_string(),
            profile_id: state.settings.browser.profile.clone(),
        };
        prefs.default_lead_time = state.settings.default_lead;
        prefs.global_snooze_duration = state.settings.default_snooze;
        prefs.visibility_window = visibility_window(state.settings.visibility);
        prefs.show_event_titles_in_menu_bar = state.settings.show_event_titles;
        prefs.sound_enabled = state.settings.sound_enabled;
        prefs.urgent_repeat_sound_enabled = state.settings.urgent_repeat_sound;
        prefs.presentation_mode_default = state.settings.presentation_default;
        prefs.launch_at_login_enabled = state.settings.launch_at_login;
        prefs.wake_grace_enabled = state.settings.wake_grace;
        prefs.google_oauth_client_id = state.settings.google_client_id.clone();
        let selected: Vec<String> = state
            .calendars
            .iter()
            .filter(|calendar| calendar.selected)
            .map(|calendar| scoped_id(&calendar.account_id, &calendar.id))
            .collect();
        prefs.select_calendars(selected);
        for account in &state.accounts {
            if !account.enabled {
                prefs.disabled_google_account_ids.insert(account.id.clone());
            }
        }
        for (account, nickname) in &state.settings.account_nicknames {
            prefs
                .account_nicknames
                .insert(account.clone(), nickname.clone());
        }
        for (calendar, alias) in &state.settings.calendar_aliases {
            prefs
                .calendar_aliases
                .insert(calendar.clone(), alias.clone());
        }
        for calendar in &state.calendars {
            let key = scoped_id(&calendar.account_id, &calendar.id);
            prefs
                .calendar_settings
                .insert(key.clone(), calendar_preference(&key, calendar));
        }
        prefs
    }

    /// Rebuilds the engine's reminder list and returns what the views need.
    ///
    /// `window_end` is the end of the agenda visibility window in Unix seconds.
    pub fn reconcile(
        &mut self,
        prefs: &Preferences,
        events: &[Event],
        now: i64,
        window_end: i64,
    ) -> Derived {
        let normalized: Vec<NormalizedEvent> = events.iter().map(normalized).collect();

        // Filtering, lead times, grouping and snooze recovery are the engine's.
        self.scheduler.reconcile_events(&normalized, now, prefs);

        // Lookups and actions share one identity: whatever `Scheduler` resolves for the source
        // occurrence. Nothing here formats or infers an id.
        let mut by_meeting = std::collections::BTreeMap::new();
        for (event, normalized) in events.iter().zip(&normalized) {
            by_meeting.insert(
                Scheduler::meeting_for_event(normalized).id,
                event.id.clone(),
            );
        }
        let meetings: Vec<Meeting> = normalized
            .iter()
            .map(Scheduler::meeting_for_event)
            .collect();

        // Swift `MenuEventFilter.nextMeeting`: in window, and eligible to alert. The agenda
        // keeps the window-only rule, which is why a declined meeting can be listed and still
        // never be next.
        let mut eligible = Vec::with_capacity(meetings.len());
        for normalized in &normalized {
            if shield_engine::rules::evaluate(normalized, prefs).enabled {
                eligible.push(Scheduler::meeting_for_event(normalized));
            }
        }
        let next = calendar::next_meeting(&eligible, now, window_end, |meeting| {
            prefs.protects(meeting)
        })
        .and_then(|meeting| by_meeting.get(&meeting.id).cloned());

        let agenda =
            if prefs.visibility_window.kind == visibility_id(VisibilityKind::NextMeetingOnly) {
                next.iter().cloned().collect()
            } else {
                calendar::visible_meetings(&meetings, now, window_end, |meeting| {
                    prefs.protects(meeting)
                })
                .into_iter()
                .filter_map(|meeting| by_meeting.get(&meeting.id).cloned())
                .collect()
            };

        // The alert surface offers the meetings in the same order as the agenda: earliest
        // start first, then title. The engine's fire-time order is not what a person reads.
        let mut due_meetings = self.scheduler.due(now);
        due_meetings.sort_by(|first, second| {
            first
                .start
                .cmp(&second.start)
                .then_with(|| first.title.to_lowercase().cmp(&second.title.to_lowercase()))
        });
        let due: Vec<String> = due_meetings
            .iter()
            .filter_map(|meeting| by_meeting.get(&meeting.id).cloned())
            .collect();

        let overlaps: Vec<Vec<String>> = self
            .scheduler
            .overlaps(now)
            .into_iter()
            .map(|cluster| {
                cluster
                    .iter()
                    .filter_map(|meeting| by_meeting.get(&meeting.id).cloned())
                    .collect()
            })
            .collect();

        Derived {
            agenda,
            next,
            due,
            overlaps,
            next_action_at: self.scheduler.next_action_at(now),
        }
    }

    /// The lead time the engine applies to one event, in seconds.
    pub fn lead_time(&self, state: &State, event: &Event) -> i64 {
        state
            .event_calendar(event)
            .and_then(|calendar| calendar.lead_override)
            .unwrap_or(state.settings.default_lead)
    }

    /// Snoozes the meeting until `until` (Unix seconds). The engine clamps it to the
    /// danger point, so a late snooze fires just before the meeting instead.
    pub fn snooze(&mut self, event: &Event, until: i64) {
        self.scheduler.snooze(&meeting(event), until);
    }

    /// Suppresses the meeting's reminder until the meeting changes materially.
    pub fn dismiss(&mut self, event: &Event) {
        self.scheduler.dismiss(&meeting(event));
    }

    /// Records that the person joined this meeting.
    ///
    /// A join is not a dismissal: it retires with the material context (room, RSVP, event
    /// type, links) and [`Self::clear_acknowledgement`] brings the reminder back.
    pub fn acknowledge(&mut self, event: &Event) {
        self.scheduler.acknowledge(&meeting(event));
    }

    /// Retracts a join acknowledgement. Leaves a dismissal, snooze or mute untouched.
    pub fn clear_acknowledgement(&mut self, event: &Event) {
        self.scheduler.clear_acknowledgement(&meeting(event));
    }

    /// Silences the occurrence until it ends. There is no undo, by design.
    pub fn mute(&mut self, event: &Event) {
        self.scheduler.mute(&meeting(event));
    }

    /// True while a join acknowledgement holds for this occurrence.
    ///
    /// Asked per occurrence, not per copy group: the alert presents one member of a verified
    /// copy group, so the agenda row of every member must still answer for itself. The engine
    /// owns the answer, so a material change, a mute, a dismissal or the meeting's end retires
    /// it without the shell keeping a record.
    pub fn is_acknowledged(&self, event: &Event, now: i64) -> bool {
        let meeting = meeting(event);
        meeting.end > now && self.scheduler.acknowledges(&meeting)
    }

    /// Puts a persisted scheduler back in charge of reminder state.
    ///
    /// The adapter owns the scheduler's lifetime; restoring is the only way persisted state
    /// re-enters it, so a caller can never swap in a scheduler the adapter did not build.
    /// The caller reconciles afterwards, which is what rebuilds the computed reminder list.
    pub fn restore_scheduler(&mut self, scheduler: Scheduler) {
        self.scheduler = scheduler;
    }

    pub fn retain_accounts(&mut self, accounts: &[String]) -> bool {
        self.scheduler
            .retain_accounts(|id| accounts.iter().any(|a| a == id))
    }

    /// The scheduler itself, for diagnostics, persistence and tests.
    pub fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }
}

fn calendar_preference(key: &str, calendar: &Calendar) -> CalendarPreference {
    CalendarPreference {
        calendar: key.to_string(),
        alerts_enabled: calendar.alert_enabled,
        browser: None,
        lead_time_override: calendar.lead_override,
        event_types: calendar
            .options
            .event_types
            .iter()
            .map(|kind| event_type_id(*kind).to_string())
            .collect(),
        rsvp_statuses: calendar
            .options
            .rsvp
            .iter()
            .map(|rsvp| rsvp_id(*rsvp).to_string())
            .collect(),
        busy_states: calendar
            .options
            .busy
            .iter()
            .map(|busy| busy_id(*busy).to_string())
            .collect(),
        include_all_day: calendar.options.include_all_day,
    }
}

/// The account-scoped calendar id the engine uses.
pub fn scoped_id(account: &str, calendar: &str) -> String {
    format!("{account}::{calendar}")
}

fn normalized(event: &Event) -> NormalizedEvent {
    NormalizedEvent {
        id: event.id.clone(),
        account: event.account_id.clone(),
        calendar: scoped_id(&event.account_id, &event.calendar_id),
        title: event.title.clone(),
        start: event.start.timestamp(),
        end: event.end.timestamp(),
        time_zone: None,
        is_all_day: event.all_day,
        event_type: event_type(event.kind),
        status: EventStatus::Confirmed,
        rsvp: rsvp(event.rsvp),
        busy: busy(event.busy),
        recurring_event_id: event.recurring_event_id.clone(),
        ical_uid: event.ical_uid.clone(),
        original_start: event.original_start,
        meeting_room: event.room.clone(),
        location: None,
        description: None,
        conference_links: event
            .links
            .iter()
            .filter_map(|link| {
                EngineLink::new(
                    &link.url,
                    link_kind(link.kind),
                    LinkSource::ConferenceMetadata,
                )
            })
            .collect(),
        html_link: None,
        updated_at: None,
        organizer_domain: None,
        attendee_domains: Vec::new(),
    }
}

fn meeting(event: &Event) -> Meeting {
    Scheduler::meeting_for_event(&normalized(event))
}

/// Unix seconds as a local time; the app's clock always resolves.
pub fn local_time(unix: i64) -> chrono::DateTime<Local> {
    Local
        .timestamp_opt(unix, 0)
        .single()
        .unwrap_or_else(Local::now)
}

fn browser_id(browser: crate::state::BrowserKind) -> &'static str {
    use crate::state::BrowserKind;
    match browser {
        BrowserKind::SystemDefault => shield_engine::preferences::SYSTEM_DEFAULT_BROWSER,
        BrowserKind::Safari => "safari",
        BrowserKind::Chrome => "chrome",
        BrowserKind::Arc => "arc",
        BrowserKind::Chromium => "chromium",
    }
}

pub(crate) fn visibility_window(window: crate::state::VisibilityWindow) -> VisibilityWindow {
    VisibilityWindow {
        kind: visibility_id(window.kind).to_string(),
        hours: window.hours,
        days: window.days,
    }
}

fn visibility_id(kind: VisibilityKind) -> &'static str {
    use shield_engine::preferences as engine;
    match kind {
        VisibilityKind::NextMeetingOnly => engine::VISIBILITY_NEXT_MEETING_ONLY,
        VisibilityKind::NextHours => engine::VISIBILITY_NEXT_HOURS,
        VisibilityKind::Today => engine::VISIBILITY_TODAY,
        VisibilityKind::NextDays => engine::VISIBILITY_NEXT_DAYS,
    }
}

fn event_type_id(kind: EventType) -> &'static str {
    match kind {
        EventType::Default => "default",
        EventType::FocusTime => "focusTime",
        EventType::OutOfOffice => "outOfOffice",
        EventType::WorkingLocation => "workingLocation",
        EventType::Birthday => "birthday",
        EventType::FromGmail => "fromGmail",
        EventType::Unknown => "unknown",
    }
}

fn event_type(kind: EventType) -> EngineEventType {
    match kind {
        EventType::Default => EngineEventType::Default,
        EventType::FocusTime => EngineEventType::FocusTime,
        EventType::OutOfOffice => EngineEventType::OutOfOffice,
        EventType::WorkingLocation => EngineEventType::WorkingLocation,
        EventType::Birthday => EngineEventType::Birthday,
        EventType::FromGmail => EngineEventType::FromGmail,
        EventType::Unknown => EngineEventType::Unknown,
    }
}

fn rsvp_id(rsvp: Rsvp) -> &'static str {
    match rsvp {
        Rsvp::Accepted => "accepted",
        Rsvp::Tentative => "tentative",
        Rsvp::NeedsAction => "needsAction",
        Rsvp::Declined => "declined",
        Rsvp::Unknown => "unknown",
    }
}

fn rsvp(rsvp: Rsvp) -> EngineRsvp {
    match rsvp {
        Rsvp::Accepted => EngineRsvp::Accepted,
        Rsvp::Tentative => EngineRsvp::Tentative,
        Rsvp::NeedsAction => EngineRsvp::NeedsAction,
        Rsvp::Declined => EngineRsvp::Declined,
        Rsvp::Unknown => EngineRsvp::Unknown,
    }
}

fn busy_id(busy: Busy) -> &'static str {
    match busy {
        Busy::Busy => "busy",
        Busy::Free => "free",
        Busy::Unknown => "unknown",
    }
}

fn busy(busy: Busy) -> EngineBusy {
    match busy {
        Busy::Busy => EngineBusy::Busy,
        Busy::Free => EngineBusy::Free,
        Busy::Unknown => EngineBusy::Unknown,
    }
}

fn link_kind(kind: LinkKind) -> EngineLinkKind {
    match kind {
        LinkKind::GoogleMeet => EngineLinkKind::GoogleMeet,
        LinkKind::Zoom => EngineLinkKind::Zoom,
        LinkKind::Teams => EngineLinkKind::Teams,
        LinkKind::Webex => EngineLinkKind::Webex,
        LinkKind::Generic => EngineLinkKind::Generic,
    }
}

/// A view link from an engine link, for tests and callers that read engine output.
pub fn view_link(link: &EngineLink) -> MeetingLink {
    let kind = match link.kind {
        EngineLinkKind::GoogleMeet => LinkKind::GoogleMeet,
        EngineLinkKind::Zoom => LinkKind::Zoom,
        EngineLinkKind::Teams => LinkKind::Teams,
        EngineLinkKind::Webex => LinkKind::Webex,
        EngineLinkKind::Generic => LinkKind::Generic,
    };
    MeetingLink {
        url: link.url.clone(),
        kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        Account, Action, BrowserKind, CalendarAccess, CalendarOptions, DisplayMode, Effect,
        LaunchIntent,
    };
    use chrono::{DateTime, Duration, Local};
    use std::collections::BTreeSet;

    fn state() -> State {
        crate::demo::state()
    }

    fn account_row(id: &str, name: &str) -> Account {
        Account {
            id: id.to_string(),
            display_name: name.to_string(),
            email: format!("{id}@example.test"),
            enabled: true,
        }
    }

    fn team_calendar(account: &str) -> Calendar {
        Calendar {
            id: "team".to_string(),
            account_id: account.to_string(),
            display_name: "Team".to_string(),
            primary: true,
            selected: true,
            alert_enabled: true,
            lead_override: None,
            color: None,
            access: CalendarAccess::Full,
            options: CalendarOptions::default(),
        }
    }

    /// One provider occurrence as the app publishes it.
    ///
    /// It goes through the real conversion, so the view id is the account-scoped occurrence
    /// key the shell publishes, not a name the fixture chose.
    fn provider_event(
        provider_id: &str,
        account: &str,
        start: DateTime<Local>,
        ical_uid: Option<&str>,
    ) -> Event {
        let event = NormalizedEvent {
            id: provider_id.to_string(),
            account: account.to_string(),
            calendar: scoped_id(account, "team"),
            title: "Team sync".to_string(),
            start: start.timestamp(),
            end: (start + Duration::minutes(30)).timestamp(),
            time_zone: None,
            is_all_day: false,
            event_type: EngineEventType::Default,
            status: EventStatus::Confirmed,
            rsvp: EngineRsvp::Accepted,
            busy: EngineBusy::Busy,
            recurring_event_id: None,
            ical_uid: ical_uid.map(str::to_string),
            original_start: None,
            meeting_room: None,
            location: None,
            description: None,
            conference_links: vec![
                EngineLink::new(
                    "https://meet.google.com/abc-defg-hij",
                    EngineLinkKind::GoogleMeet,
                    LinkSource::ConferenceMetadata,
                )
                .expect("a Google Meet link"),
            ],
            html_link: None,
            updated_at: None,
            organizer_domain: None,
            attendee_domains: Vec::new(),
        };
        crate::production::sync::view_event(&event, false)
    }

    /// Studio and Privat, each reporting a calendar with the raw id `team`.
    fn two_accounts_one_calendar() -> State {
        State {
            accounts: vec![
                account_row("work", "Studio"),
                account_row("personal", "Privat"),
            ],
            calendars: vec![team_calendar("work"), team_calendar("personal")],
            ..State::default()
        }
    }

    #[test]
    fn the_demo_agenda_is_the_engines_visible_list() {
        let s = state();
        assert!(!s.derived.agenda.is_empty());
        let agenda: Vec<String> = s.agenda().iter().map(|e| e.id.clone()).collect();
        assert_eq!(agenda, s.derived.agenda);
        // Ordered by start.
        let mut starts: Vec<_> = s.agenda().iter().map(|e| e.start).collect();
        let sorted = {
            let mut copy = starts.clone();
            copy.sort();
            copy
        };
        assert_eq!(starts, sorted);
        starts.clear();
    }

    #[test]
    fn a_calendar_switched_off_leaves_the_engine_agenda() {
        let mut s = state();
        let calendar = s.calendars[0].id.clone();
        let before = s.agenda().len();
        s.dispatch(Action::SetCalendarDisplay {
            calendar,
            mode: DisplayMode::Off,
        });
        assert!(s.agenda().len() < before);
    }

    #[test]
    fn a_per_calendar_lead_override_reaches_the_engine() {
        let mut s = state();
        let event = s.agenda()[0].clone();
        s.dispatch(Action::SetCalendarLeadOverride {
            calendar: event.calendar_id.clone(),
            seconds: Some(300),
        });
        assert_eq!(s.engine.lead_time(&s, &event), 300);
        let prefs = s.engine.preferences(&s);
        let key = scoped_id(&event.account_id, &event.calendar_id);
        assert_eq!(
            prefs.calendar_preference(&key).lead_time_override,
            Some(300)
        );
    }

    #[test]
    fn snooze_choices_end_at_the_engine_danger_point() {
        let s = state();
        let reminder = s.alert.selected_reminder().unwrap();
        let last = reminder.snoozes.last().unwrap();
        let danger = (reminder.event.start - chrono::Duration::seconds(10)).timestamp();
        assert_eq!(s.now.timestamp() + last.seconds, danger);
    }

    #[test]
    fn snoozing_moves_the_scheduler_and_keeps_the_meeting_due_at_the_snooze() {
        let mut s = state();
        let before = s.derived.due.len();
        assert!(before > 0);
        let event = s.alert.selected_reminder().unwrap().event.clone();
        s.dispatch(Action::Snooze(None));
        assert!(
            !s.derived.due.contains(&event.id),
            "a snoozed meeting is not due"
        );
        assert!(s.alert.reminders.iter().all(|r| r.event.id != event.id));
        let next = s.derived.next_action_at.expect("a wake is armed");
        assert!(next > s.now.timestamp());
    }

    #[test]
    fn a_dismissed_meeting_stays_dismissed_after_reconcile() {
        let mut s = state();
        let event = s.alert.selected_reminder().unwrap().event.clone();
        s.dispatch(Action::RequestDismiss);
        s.dispatch(Action::ConfirmDismiss);
        assert!(!s.derived.due.contains(&event.id));
        s.dispatch(Action::Tick);
        assert!(
            !s.derived.due.contains(&event.id),
            "reconcile keeps the dismissal"
        );
    }

    #[test]
    fn a_dismissal_cannot_be_rearmed_but_an_acknowledgement_can() {
        // A dismissal is final until the meeting changes materially. Nothing in the adapter
        // re-arms it, and a join cannot overwrite it: only the engine may retire it.
        let mut s = state();
        let dismissed = s.alert.selected_reminder().unwrap().event.clone();
        s.engine.dismiss(&dismissed);
        s.refresh();
        assert!(!s.derived.due.contains(&dismissed.id), "dismissal holds");

        s.engine.acknowledge(&dismissed);
        s.refresh();
        assert!(
            !s.derived.due.contains(&dismissed.id),
            "a dismissed meeting refuses a join, so it stays out of the due list"
        );
        assert!(
            !s.engine.is_acknowledged(&dismissed, s.now.timestamp()),
            "and the refusal leaves no acknowledgement behind"
        );

        // An acknowledgement is the only suppression a person can take back.
        let acknowledged = s
            .events
            .iter()
            .find(|event| event.id != dismissed.id)
            .cloned()
            .expect("the demo has a second meeting");
        s.engine.acknowledge(&acknowledged);
        s.refresh();
        assert!(
            s.engine.is_acknowledged(&acknowledged, s.now.timestamp()),
            "the join is recorded"
        );
        assert!(!s.derived.due.contains(&acknowledged.id));

        s.engine.clear_acknowledgement(&acknowledged);
        s.refresh();
        assert!(
            !s.engine.is_acknowledged(&acknowledged, s.now.timestamp()),
            "the acknowledgement is retracted"
        );
        assert!(
            s.derived.due.contains(&acknowledged.id),
            "and the meeting alerts again"
        );
        assert!(
            !s.derived.due.contains(&dismissed.id),
            "while the dismissal is still untouched"
        );
    }

    #[test]
    fn overlapping_due_meetings_form_one_cluster() {
        let s = state();
        let clusters = s.overlaps();
        let overlapping = clusters
            .iter()
            .find(|cluster| cluster.len() > 1)
            .expect("the demo opens with two meetings at the same time");
        let ids: Vec<&str> = overlapping.iter().map(|event| event.id.as_str()).collect();
        assert!(ids.contains(&"standup-2026-09-14"));
        assert!(ids.contains(&"design-review-2026-09-14"));
        assert_eq!(
            s.alert.count(),
            s.derived.due.len(),
            "every due meeting is offered on the alert surface"
        );
    }

    #[test]
    fn the_same_provider_event_id_in_two_accounts_stays_two_meetings() {
        // Studio and Privat both report a calendar with the raw id `team`, and Google gives
        // both accounts the same provider event id. Nothing about the id string may merge
        // the meetings: two accounts, two calendars, two alerts.
        let mut s = two_accounts_one_calendar();
        let start = s.now + Duration::minutes(2);
        s.events = vec![
            provider_event("team-sync", "work", start, None),
            provider_event("team-sync", "personal", start, None),
        ];
        s.refresh();

        assert_eq!(
            s.agenda().len(),
            2,
            "the combined agenda keeps both accounts' meetings"
        );
        let ids: BTreeSet<&str> = s.agenda().iter().map(|event| event.id.as_str()).collect();
        assert_eq!(ids.len(), 2, "the two meetings keep distinct view ids");
        for event in s.agenda() {
            let found = s.event(&event.id).expect("every agenda id resolves");
            assert_eq!(
                found.account_id, event.account_id,
                "a lookup by id never crosses accounts"
            );
        }
        assert_eq!(
            s.derived.due.len(),
            2,
            "a raw occurrence never merges on a shared event id"
        );
        assert_eq!(s.alert.count(), 2);

        // They overlap in time, so they share one stack, one entry per meeting.
        let clusters = s.overlaps();
        assert_eq!(clusters.len(), 1);
        let accounts: BTreeSet<&str> = clusters[0]
            .iter()
            .map(|event| event.account_id.as_str())
            .collect();
        assert_eq!(accounts, BTreeSet::from(["work", "personal"]));

        // Acting on one account's meeting leaves the other alerting.
        let dismissed = s.alert.reminders[0].event.clone();
        s.engine.dismiss(&dismissed);
        s.refresh();
        assert_eq!(s.derived.due.len(), 1);
        assert_ne!(
            s.alert.reminders[0].event.account_id, dismissed.account_id,
            "the other account's copy is untouched"
        );
    }

    #[test]
    fn only_a_verified_copy_pair_raises_one_alert() {
        let mut s = two_accounts_one_calendar();
        let start = s.now + Duration::minutes(2);
        s.events = vec![
            provider_event("copy-work", "work", start, Some("team-sync@example.test")),
            provider_event(
                "copy-personal",
                "personal",
                start,
                Some("team-sync@example.test"),
            ),
        ];

        s.refresh();
        assert_eq!(s.agenda().len(), 2, "both copies stay in the agenda");
        assert_eq!(
            s.derived.due.len(),
            1,
            "one meeting seen through two calendars raises one alert"
        );
        assert_eq!(s.alert.count(), 1);

        let presented = s
            .alert
            .selected_reminder()
            .expect("the pair is due")
            .event
            .clone();
        let join = LaunchIntent::Join(Box::new(presented));
        assert!(s.accept_launch(&join), "the join is accepted");
        assert!(
            s.derived.due.is_empty(),
            "the join silences both copies, so neither alerts again"
        );

        // Same times, different UID: two meetings that must keep two alerts.
        let mut distinct = s;
        distinct.events[1].ical_uid = Some("other-sync@example.test".to_string());
        distinct.events[1].title = "Other sync".to_string();
        let joined = distinct.events[0].clone();
        distinct.engine.clear_acknowledgement(&joined);
        distinct.refresh();
        assert_eq!(
            distinct.derived.due.len(),
            2,
            "only a verified identity may collapse two copies"
        );
    }

    #[test]
    fn both_copies_of_a_verified_pair_can_alert_again() {
        // The alert presents one member of a verified copy group, and Swift acknowledges each
        // member. So the agenda row of the copy the alert did not present must answer for
        // itself: the acknowledgement is the only suppression a person can take back.
        let mut s = two_accounts_one_calendar();
        let start = s.now + Duration::minutes(2);
        s.events = vec![
            provider_event("copy-work", "work", start, Some("team-sync@example.test")),
            provider_event(
                "copy-personal",
                "personal",
                start,
                Some("team-sync@example.test"),
            ),
        ];
        s.refresh();
        let presented = s
            .alert
            .selected_reminder()
            .expect("the pair is due")
            .event
            .clone();
        let other = s
            .events
            .iter()
            .find(|event| event.id != presented.id)
            .expect("the pair has two copies")
            .clone();
        assert!(s.accept_launch(&LaunchIntent::Join(Box::new(presented.clone()))));
        assert!(s.derived.due.is_empty(), "the join silences both copies");

        let now = s.now.timestamp();
        assert!(
            s.engine.is_acknowledged(&presented, now),
            "the presented copy is acknowledged"
        );
        assert!(
            s.engine.is_acknowledged(&other, now),
            "so is the copy the alert did not present"
        );
        assert!(
            s.can_alert_again(&other),
            "the other copy's agenda row offers alert again"
        );

        // Taking it back works from either copy and re-arms the pair.
        s.engine.clear_acknowledgement(&other);
        s.refresh();
        assert_eq!(s.derived.due.len(), 1, "the pair alerts again");
        assert!(!s.engine.is_acknowledged(&presented, s.now.timestamp()));
    }

    #[test]
    fn every_launch_uses_the_one_configured_browser_and_no_calendar_override() {
        let mut s = two_accounts_one_calendar();
        s.settings.browser.browser = BrowserKind::Chrome;
        s.settings.browser.profile = Some("Profile 1".to_string());
        let start = s.now + Duration::minutes(2);
        s.events = vec![provider_event("team-sync", "work", start, None)];
        s.present_alert();

        // No calendar invents a route of its own, so the engine and the view agree on one.
        let prefs = s.engine.preferences(&s);
        for calendar in &s.calendars {
            let key = scoped_id(&calendar.account_id, &calendar.id);
            assert_eq!(
                prefs.calendar_preference(&key).browser,
                None,
                "a calendar carries no browser of its own"
            );
        }
        let decision = shield_engine::rules::evaluate(&normalized(&s.events[0]), &prefs);
        assert!(decision.enabled);
        assert_eq!(decision.browser.browser, "chrome");
        assert_eq!(decision.browser.profile_id.as_deref(), Some("Profile 1"));

        let join = s.dispatch(Action::Join);
        assert!(
            join.iter().any(|effect| matches!(
                effect,
                Effect::OpenMeeting { browser: BrowserKind::Chrome, profile: Some(profile), .. }
                    if profile == "Profile 1"
            )),
            "the alert launch uses the configured browser and profile: {join:?}"
        );

        let event = s.events[0].clone();
        let open = s.dispatch(Action::OpenEvent(event.id));
        assert!(
            open.iter().any(|effect| matches!(
                effect,
                Effect::OpenMeeting { browser: BrowserKind::Chrome, profile: Some(profile), urgent: false, .. }
                    if profile == "Profile 1"
            )),
            "an agenda open takes the same route: {open:?}"
        );
    }
}
