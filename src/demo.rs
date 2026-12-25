//! Isolated synthetic demo data.
//!
//! The standard fixture has two accounts, four calendars and five meetings. The multi-client
//! Settings scene adds two more accounts. No live account, no user data, no network.
//! The demo exists so every surface can be rendered and driven headlessly, and it is German:
//! it is the fixture a person reads in the design review.

use chrono::{Datelike, Duration, Local, NaiveDate, Timelike};

use crate::state::{
    Account, AlertState, BrowserKind, BrowserProfile, BrowserSelection, Busy, Calendar,
    CalendarAccess, CalendarOptions, Event, EventType, FallbackState, Health, HealthAction,
    HealthLevel, LinkKind, MeetingLink, MonthView, Rsvp, Settings, State, Surface, VisibilityKind,
    VisibilityWindow,
};

/// The synthetic account for work meetings.
pub const WORK_ACCOUNT: &str = "acct-work";
/// The synthetic account for personal meetings.
pub const PERSONAL_ACCOUNT: &str = "acct-personal";
/// The synthetic primary work calendar.
pub const WORK_CALENDAR: &str = "work-primary";
/// The synthetic second work calendar.
pub const FOCUS_CALENDAR: &str = "work-focus";
/// The synthetic primary personal calendar.
pub const PERSONAL_CALENDAR: &str = "personal-primary";
/// The synthetic secondary personal calendar, switched off.
pub const FAMILY_CALENDAR: &str = "personal-family";

/// A full demo state: settings, calendars, meetings, and the alert those meetings raise.
pub fn state() -> State {
    state_at(now())
}

pub(crate) fn state_at(now: chrono::DateTime<Local>) -> State {
    let mut state = base_state(now);
    state.seed_google_clients_for_demo(
        &["synthetic-studio"],
        &[
            (WORK_ACCOUNT, "synthetic-studio"),
            (PERSONAL_ACCOUNT, "synthetic-studio"),
        ],
    );
    state.present_alert();
    state.effects.clear();
    state
}

fn base_state(now: chrono::DateTime<Local>) -> State {
    State {
        surface: Surface::Agenda,
        now,
        dark: true,
        settings: settings(),
        accounts: accounts(),
        calendars: calendars(),
        events: events(now),
        engine: crate::engine_adapter::EngineAdapter::new(),
        derived: crate::engine_adapter::Derived::default(),
        next_focus: None,
        agenda_day: None,
        agenda_details: None,
        month: MonthView {
            expanded: false,
            month: first_of_month(now.date_naive()),
            today: now.date_naive(),
        },
        health: health(),
        diagnostics: Default::default(),
        warnings: crate::state::Warnings {
            agenda_coverage: crate::state::AgendaCoverage::Complete,
            ..Default::default()
        },
        notification: Default::default(),
        presentation_mode: false,
        health_expanded: false,
        alert: AlertState::default(),
        fallbacks: Vec::new(),
        strip_sequence: 0,
        pane: crate::state::SettingsPane::Calendars,
        preview: crate::state::Preview::Off,
        migration: None,
        pending_removal: None,
        edit: Default::default(),
        effects: Vec::new(),
        last_action: None,
    }
}

/// The general demo deliberately includes one cached event. Keep this control case fresh.
pub fn normal_agenda() -> State {
    let mut state = state();
    state.surface = Surface::Agenda;
    for event in &mut state.events {
        event.from_cache = false;
    }
    state.warnings.fetched_at = Some(state.now.timestamp());
    state.refresh();
    state
}

/// Cached meetings remain actionable when the latest calendar refresh is stale.
pub fn stale_agenda() -> State {
    let mut state = state();
    state.surface = Surface::Agenda;
    for event in &mut state.events {
        event.from_cache = true;
    }
    state.warnings.fetched_at =
        Some(state.now.timestamp() - shield_engine::sync::timing::REFRESH_STALE_SECONDS - 1);
    state.health.level = HealthLevel::Partial;
    state.health.title = "Kalenderdaten eventuell veraltet".into();
    state.health.coverage = "Gespeicherte Termine sind möglicherweise nicht aktuell.".into();
    state.refresh();
    state
}

/// Settings scene for two independent Google desktop clients.
pub fn multiclient() -> State {
    let mut state = base_state(now());
    for (id, name, email) in [
        ("acct-team", "Atelier", "atelier@example.com"),
        ("acct-club", "Verein", "verein@example.com"),
    ] {
        state.accounts.push(Account {
            id: id.into(),
            display_name: name.into(),
            email: email.into(),
            enabled: true,
        });
        state.calendars.push(Calendar {
            account_id: id.into(),
            id: "primary".into(),
            ..state.calendars[0].clone()
        });
    }
    // Interleave owners so grouping by account order would produce the wrong rows.
    state.seed_google_clients_for_demo(
        &["synthetic-studio", "synthetic-private"],
        &[
            (WORK_ACCOUNT, "synthetic-studio"),
            (PERSONAL_ACCOUNT, "synthetic-private"),
            ("acct-team", "synthetic-studio"),
            ("acct-club", "synthetic-private"),
        ],
    );
    // One failing account keeps its problem, its fix and its healthy neighbours on screen.
    let now = state.now.timestamp();
    for id in [WORK_ACCOUNT, PERSONAL_ACCOUNT, "acct-team", "acct-club"] {
        state.diagnostics.record(id, Some(now - 60), None, 0, None);
    }
    state.diagnostics.record(
        WORK_ACCOUNT,
        None,
        Some(shield_engine::sync::Failure::OAuth {
            status: Some(400),
            reason: shield_engine::sync::OAuthFailure::InvalidRequestWithoutSecret,
        }),
        1,
        Some(now + 60),
    );
    state.refresh();
    state.surface = Surface::Settings;
    state
}

#[cfg(test)]
#[test]
fn multiclient_scene_has_four_distinct_accounts_and_no_effects() {
    let state = multiclient();
    assert_eq!(state.surface, Surface::Settings);
    assert_eq!(state.accounts.len(), 4);
    let clients = state.google_clients();
    assert_eq!(clients.len(), 2);
    assert_ne!(clients[0].instance, clients[1].instance);
    assert!(clients.iter().all(|c| c.ready && !c.connecting));
    for (index, account) in state.accounts.iter().enumerate() {
        assert_eq!(
            state.account_client_id(&account.id),
            Some(clients[index % 2].id.as_str())
        );
        assert!(
            state.accounts[..index]
                .iter()
                .all(|other| { other.id != account.id && other.email != account.email })
        );
        assert!(state.calendars.iter().any(|c| c.account_id == account.id));
    }
    assert!(state.effects.is_empty());
}

/// A synthetic day anchored at local noon so past and future rows stay on one date.
pub fn timeline() -> State {
    let today = now();
    let noon = today
        .with_hour(12)
        .and_then(|t| t.with_minute(0))
        .unwrap_or(today);
    let mut state = state_at(noon);
    state.warnings.fetch_window = shield_engine::sync::timing::local_day(noon.date_naive(), &Local);
    state.warnings.fetched_at = Some(noon.timestamp());
    let mut appointment = state.events[0].clone();
    appointment.calendar_id = FOCUS_CALENDAR.into();
    appointment.links.clear();
    for (id, title, start, end) in [
        ("morning", "Morgenrunde", -180, -135),
        ("planning", "Planung", 60, 105),
        ("workshop", "Werkstatt", 75, 120),
    ] {
        state.events.push(Event {
            id: id.into(),
            title: title.into(),
            start: noon + Duration::minutes(start),
            end: noon + Duration::minutes(end),
            ..appointment.clone()
        });
    }
    state.refresh();
    state.effects.clear();
    state
}

/// Now, truncated to the minute so a run and its snapshot agree.
pub fn now() -> chrono::DateTime<Local> {
    let now = Local::now();
    now.with_second(0)
        .and_then(|time| time.with_nanosecond(0))
        .unwrap_or(now)
}

fn settings() -> Settings {
    Settings {
        default_lead: 120,
        visibility: VisibilityWindow {
            kind: VisibilityKind::Today,
            hours: 4,
            days: 1,
        },
        browser: BrowserSelection {
            browser: BrowserKind::Chrome,
            profile: Some("profile-work".to_string()),
        },
        profiles: vec![
            BrowserProfile {
                id: "profile-work".to_string(),
                display_name: "Studio".to_string(),
                browser: BrowserKind::Chrome,
            },
            BrowserProfile {
                id: "profile-personal".to_string(),
                display_name: "Persönlich".to_string(),
                browser: BrowserKind::Chrome,
            },
            BrowserProfile {
                id: "profile-arc".to_string(),
                display_name: "Standard".to_string(),
                browser: BrowserKind::Arc,
            },
        ],
        has_client_configuration: true,
        ..Settings::default()
    }
}

fn accounts() -> Vec<Account> {
    vec![
        Account {
            id: WORK_ACCOUNT.to_string(),
            display_name: "Studio".to_string(),
            email: "studio@example.com".to_string(),
            enabled: true,
        },
        Account {
            id: PERSONAL_ACCOUNT.to_string(),
            display_name: "Persönlich".to_string(),
            email: "privat@example.com".to_string(),
            enabled: true,
        },
    ]
}

fn calendars() -> Vec<Calendar> {
    vec![
        Calendar {
            id: WORK_CALENDAR.to_string(),
            account_id: WORK_ACCOUNT.to_string(),
            display_name: "Team".to_string(),
            primary: true,
            selected: true,
            alert_enabled: true,
            lead_override: None,
            color: Some("#df996d".to_string()),
            access: CalendarAccess::Full,
            options: CalendarOptions::default(),
        },
        Calendar {
            id: FOCUS_CALENDAR.to_string(),
            account_id: WORK_ACCOUNT.to_string(),
            display_name: "Projekte".to_string(),
            primary: false,
            selected: true,
            alert_enabled: false,
            lead_override: Some(60),
            color: Some("#81958c".to_string()),
            access: CalendarAccess::Full,
            options: CalendarOptions {
                event_types: vec![EventType::Default, EventType::FocusTime],
                include_all_day: true,
                ..CalendarOptions::default()
            },
        },
        Calendar {
            id: PERSONAL_CALENDAR.to_string(),
            account_id: PERSONAL_ACCOUNT.to_string(),
            display_name: "Team".to_string(),
            primary: true,
            selected: true,
            alert_enabled: true,
            lead_override: None,
            color: Some("#978ba0".to_string()),
            access: CalendarAccess::Limited,
            options: CalendarOptions::default(),
        },
        Calendar {
            id: FAMILY_CALENDAR.to_string(),
            account_id: PERSONAL_ACCOUNT.to_string(),
            display_name: "Familie".to_string(),
            primary: false,
            selected: false,
            alert_enabled: false,
            lead_override: None,
            color: Some("#b59b74".to_string()),
            access: CalendarAccess::Full,
            options: CalendarOptions::default(),
        },
    ]
}

fn events(now: chrono::DateTime<Local>) -> Vec<Event> {
    vec![
        Event {
            id: "standup-2026-09-14".to_string(),
            title: "Designrunde".to_string(),
            start: now + Duration::minutes(2),
            end: now + Duration::minutes(17),
            calendar_id: WORK_CALENDAR.to_string(),
            account_id: WORK_ACCOUNT.to_string(),
            all_day: false,
            from_cache: false,
            room: None,
            links: vec![MeetingLink {
                url: "https://meet.google.com/abc-defg-hij".to_string(),
                kind: LinkKind::GoogleMeet,
            }],
            rsvp: Rsvp::Accepted,
            busy: Busy::Busy,
            kind: EventType::Default,
            ical_uid: None,
            original_start: None,
            recurring_event_id: None,
        },
        Event {
            id: "design-review-2026-09-14".to_string(),
            title: "Projektstart".to_string(),
            start: now + Duration::minutes(2),
            end: now + Duration::minutes(47),
            calendar_id: WORK_CALENDAR.to_string(),
            account_id: WORK_ACCOUNT.to_string(),
            all_day: false,
            from_cache: false,
            room: Some("Raum 4 · Dritter Stock".to_string()),
            links: vec![MeetingLink {
                url: "https://example.test.zoom.us/j/123456789".to_string(),
                kind: LinkKind::Zoom,
            }],
            rsvp: Rsvp::Accepted,
            busy: Busy::Busy,
            kind: EventType::Default,
            ical_uid: None,
            original_start: None,
            recurring_event_id: None,
        },
        Event {
            id: "one-on-one-2026-09-14".to_string(),
            title: "Einzelgespräch mit Alex".to_string(),
            start: now + Duration::minutes(90),
            end: now + Duration::minutes(120),
            calendar_id: WORK_CALENDAR.to_string(),
            account_id: WORK_ACCOUNT.to_string(),
            all_day: false,
            from_cache: true,
            room: None,
            links: Vec::new(),
            rsvp: Rsvp::Tentative,
            busy: Busy::Busy,
            kind: EventType::Default,
            ical_uid: None,
            original_start: None,
            recurring_event_id: None,
        },
        Event {
            id: "deep-work-2026-09-14".to_string(),
            title: "Fokuszeit".to_string(),
            start: now + Duration::hours(2),
            end: now + Duration::hours(4),
            calendar_id: FOCUS_CALENDAR.to_string(),
            account_id: WORK_ACCOUNT.to_string(),
            all_day: false,
            from_cache: false,
            room: None,
            links: Vec::new(),
            rsvp: Rsvp::Accepted,
            busy: Busy::Free,
            kind: EventType::FocusTime,
            ical_uid: None,
            original_start: None,
            recurring_event_id: None,
        },
        Event {
            id: "dentist-2026-09-14".to_string(),
            title: "Zahnarzt".to_string(),
            start: now + Duration::hours(5),
            end: now + Duration::hours(6),
            calendar_id: PERSONAL_CALENDAR.to_string(),
            account_id: PERSONAL_ACCOUNT.to_string(),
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
        },
    ]
}

fn health() -> Health {
    Health {
        level: HealthLevel::Healthy,
        title: "Schutz ist aktiv".to_string(),
        coverage: "Studio und Persönlich · 4 Meetings im heutigen Fenster".to_string(),
        schedule: "Erinnerungen 2 Minuten vor jedem Meeting".to_string(),
        actions: vec![HealthAction::Refresh, HealthAction::OpenSettings],
    }
}

/// A synthetic join-fallback strip, for rendering that surface.
pub fn fallback() -> FallbackState {
    FallbackState {
        event_id: Some("standup-2026-09-14".to_string()),
        opened_in: "Google Chrome · Studio".to_string(),
        warning: None,
        error: None,
    }
}

/// The read-only synthetic Swift migration scene.
pub fn migration_preview() -> State {
    crate::migration::preview_state(now())
}

/// Two overlapping strips: a launch with a profile fallback, and a launch that failed.
pub fn fallbacks() -> Vec<FallbackState> {
    vec![
        FallbackState {
            event_id: Some("standup-2026-09-14".to_string()),
            opened_in: "Google Chrome".to_string(),
            warning: Some(
                "Profil Studio wurde nicht geöffnet; Google Chrome Standard geöffnet.".to_string(),
            ),
            error: None,
        },
        FallbackState {
            event_id: Some("design-review-2026-09-14".to_string()),
            opened_in: String::new(),
            warning: None,
            error: Some("Zoom ist nicht installiert oder wurde nicht gefunden.".to_string()),
        },
    ]
}

fn first_of_month(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date)
}
