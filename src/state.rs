//! Published contract between the integration shell and every view module.
//!
//! Ownership: integration owns this file. A view module (`agenda`, `alerts`, `settings`,
//! `native`) reads [`State`] and emits [`Action`]. It never mutates state directly and never
//! adds fields here; it asks the parent for a contract change.
//!
//! Rules the whole app follows:
//!
//! - Views are pure: `pub fn view(state: &State) -> El`, no I/O, no clock reads. Time is
//!   `state.now`, updated by the shell.
//! - Controls call `s.dispatch(Action::..)`. [`State::dispatch`] runs the reducer and returns
//!   the [`Effect`]s the shell or native layer must carry out.
//! - Demo data is synthetic only and enters through [`State::new`] and `crate::demo`.

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Timelike};
use rune::TextEdit;

/// The product name shown in window titles and surfaces.
pub const APP_NAME: &str = "Meeting Shield";

/// Window sizes in points, one per surface.
pub mod size {
    /// Menu bar popover.
    pub const AGENDA: (f32, f32) = (340.0, 480.0);
    /// Settings window.
    pub const SETTINGS: (f32, f32) = (800.0, 560.0);
    /// Full-screen alert.
    pub const ALERT: (f32, f32) = (900.0, 720.0);
    pub const COMPACT: (f32, f32) = (470.0, 304.0);
    /// Join fallback strip.
    pub const FALLBACK: (f32, f32) = (548.0, 86.0);
}

/// Default lead time, in seconds.
pub const DEFAULT_LEAD_SECONDS: i64 = 120;
/// Default snooze duration, in seconds.
pub const DEFAULT_SNOOZE_SECONDS: i64 = shield_engine::preferences::DEFAULT_SNOOZE_DURATION;
/// Lead time bounds and step, in seconds.
pub const LEAD_RANGE: (i64, i64) = (30, 900);
/// Snooze bounds and step, in seconds.
pub const SNOOZE_RANGE: (i64, i64) = (30, 900);
/// Step shared by lead time and snooze durations, in seconds.
pub const DURATION_STEP: i64 = 30;
/// How long a join-fallback strip stays on screen before it closes itself.
///
/// The native fallback window owns this number; the state mirrors it so the countdown and the
/// window can never disagree.
pub const FALLBACK_TIMEOUT_SECONDS: i64 = crate::native::fallback::TIMEOUT.as_secs() as i64;

/// The surface a window renders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    /// Menu bar popover: next meeting, agenda, month, actions.
    Agenda,
    /// Settings window.
    Settings,
    /// Full-screen meeting alert.
    Alert,
    /// Join fallback strip shown after a join attempt.
    Fallback,
    /// Read-only Swift migration report.
    Migration,
}

impl Surface {
    /// Every surface, in window order.
    pub const ALL: [Self; 5] = [
        Self::Agenda,
        Self::Settings,
        Self::Alert,
        Self::Fallback,
        Self::Migration,
    ];

    /// Stable window key, used for Rune window routing and headless selects.
    pub fn key(self) -> &'static str {
        match self {
            Self::Agenda => "agenda",
            Self::Settings => "settings",
            Self::Alert => "alert",
            Self::Fallback => "fallback",
            Self::Migration => "migration",
        }
    }

    /// Window title.
    pub fn title(self) -> &'static str {
        match self {
            Self::Agenda => "Meeting Shield",
            Self::Settings => "Meeting Shield Settings",
            Self::Alert => "Meeting Shield Alert",
            Self::Fallback => "Meeting Shield Join",
            Self::Migration => "Meeting Shield Migration",
        }
    }

    /// Window size in points.
    pub fn size(self) -> (f32, f32) {
        match self {
            Self::Agenda => size::AGENDA,
            Self::Settings => size::SETTINGS,
            Self::Alert => size::ALERT,
            Self::Fallback => size::FALLBACK,
            Self::Migration => size::SETTINGS,
        }
    }

    /// Parses a surface name from the launch arguments.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "agenda" | "popover" | "menu" => Some(Self::Agenda),
            "settings" => Some(Self::Settings),
            "alert" => Some(Self::Alert),
            "fallback" => Some(Self::Fallback),
            "migration" => Some(Self::Migration),
            _ => None,
        }
    }
}

/// Settings panes, in sidebar order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsPane {
    Calendars,
    Alerts,
    MenuBar,
    General,
}

impl SettingsPane {
    pub const ALL: [Self; 4] = [Self::Calendars, Self::Alerts, Self::MenuBar, Self::General];

    pub fn title(self) -> &'static str {
        match self {
            Self::Calendars => "Calendars",
            Self::Alerts => "Alerts",
            Self::MenuBar => "Menu bar",
            Self::General => "General",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Calendars => "Decide what appears, and what gets your attention.",
            Self::Alerts => "A little time to finish what you are doing.",
            Self::MenuBar => "Your next meeting, at a glance.",
            Self::General => "Make Meeting Shield feel at home.",
        }
    }

    /// SF Symbol name for the pane, mirrored as text where an icon set is unavailable.
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Calendars => "calendar",
            Self::Alerts => "bell",
            Self::MenuBar => "menubar.rectangle",
            Self::General => "gearshape",
        }
    }
}

/// A connected calendar account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub display_name: String,
    pub email: String,
    pub enabled: bool,
}

impl Account {
    /// The provider identifies an account by its primary calendar. A summary is
    /// editable and must never be treated as confirmation of an email address.
    pub(crate) fn address(value: &str) -> Option<&str> {
        let (local, domain) = value.split_once('@')?;
        let domain = domain.to_ascii_lowercase();
        (!local.is_empty()
            && value.len() <= 254
            && !local.starts_with('.')
            && !local.ends_with('.')
            && !local.contains("..")
            && local
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
            && domain.contains('.')
            && !domain.ends_with(".calendar.google.com")
            && !domain.ends_with(".gserviceaccount.com")
            && domain.split('.').all(|label| {
                !label.is_empty()
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }))
        .then_some(value)
    }

    /// A shared source label for Settings and Agenda, including restored rows
    /// that predate the email field. Never display an opaque provider key.
    pub fn display_identity(&self) -> String {
        if let Some(address) = Self::address(&self.email).or_else(|| Self::address(&self.id)) {
            return address.into();
        }
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(self.id.as_bytes());
        let name = self.display_name.trim();
        let label = if name.is_empty()
            || name.contains(&self.id)
            || name.contains('@')
            || name.chars().any(char::is_control)
        {
            "Google-Konto"
        } else {
            name
        };
        format!(
            "{label} · {:02X}{:02X}{:02X}{:02X}",
            digest[0], digest[1], digest[2], digest[3]
        )
    }

    /// The name to show: the user's nickname when set, else the account name.
    pub fn shown_name<'a>(&'a self, settings: &'a Settings) -> &'a str {
        let name = self.display_name.trim();
        let hidden = name.is_empty()
            || name.chars().any(char::is_control)
            || (name.contains(&self.id) && Self::address(&self.id).is_none());
        settings
            .account_nickname(&self.id)
            .unwrap_or(if hidden { "Google-Konto" } else { name })
    }
}

/// How much of a calendar the app can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalendarAccess {
    Full,
    Limited,
    None,
}

impl CalendarAccess {
    /// A warning to show beside the calendar name, when access is partial.
    pub fn warning(self) -> Option<&'static str> {
        match self {
            Self::Full => None,
            Self::Limited => Some("Limited access: some meeting details are unavailable."),
            Self::None => Some("Calendar access is unavailable. Ask its owner for access."),
        }
    }
}

/// Event kinds a calendar may include.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventType {
    Default,
    FocusTime,
    OutOfOffice,
    WorkingLocation,
    Birthday,
    FromGmail,
    Unknown,
}

impl EventType {
    pub const ALL: [Self; 7] = [
        Self::Default,
        Self::FocusTime,
        Self::OutOfOffice,
        Self::WorkingLocation,
        Self::Birthday,
        Self::FromGmail,
        Self::Unknown,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::FocusTime => "Focus time",
            Self::OutOfOffice => "Out of office",
            Self::WorkingLocation => "Working location",
            Self::Birthday => "Birthday",
            Self::FromGmail => "From Gmail",
            Self::Unknown => "Unknown",
        }
    }
}

/// The user's response to an invitation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rsvp {
    Accepted,
    Tentative,
    NeedsAction,
    Declined,
    Unknown,
}

impl Rsvp {
    pub const ALL: [Self; 5] = [
        Self::Accepted,
        Self::Tentative,
        Self::NeedsAction,
        Self::Declined,
        Self::Unknown,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Accepted => "Accepted",
            Self::Tentative => "Tentative",
            Self::NeedsAction => "No reply yet",
            Self::Declined => "Declined",
            Self::Unknown => "Unknown",
        }
    }
}

/// The busy state an event carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Busy {
    Busy,
    Free,
    Unknown,
}

impl Busy {
    pub const ALL: [Self; 3] = [Self::Busy, Self::Free, Self::Unknown];

    pub fn label(self) -> &'static str {
        match self {
            Self::Busy => "Busy",
            Self::Free => "Free",
            Self::Unknown => "Unknown",
        }
    }
}

/// The service a meeting link opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
    GoogleMeet,
    Zoom,
    Teams,
    Webex,
    Generic,
}

impl LinkKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::GoogleMeet => "Google Meet",
            Self::Zoom => "Zoom",
            Self::Teams => "Teams",
            Self::Webex => "Webex",
            Self::Generic => "Meeting link",
        }
    }
}

/// A detected meeting link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeetingLink {
    pub url: String,
    pub kind: LinkKind,
}

/// Per-calendar filtering, as the Calendars pane edits it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarOptions {
    pub event_types: Vec<EventType>,
    pub rsvp: Vec<Rsvp>,
    pub busy: Vec<Busy>,
    pub include_all_day: bool,
}

impl Default for CalendarOptions {
    fn default() -> Self {
        Self {
            event_types: vec![EventType::Default],
            rsvp: vec![
                Rsvp::Accepted,
                Rsvp::Tentative,
                Rsvp::NeedsAction,
                Rsvp::Unknown,
            ],
            busy: vec![Busy::Busy],
            include_all_day: false,
        }
    }
}

impl CalendarOptions {
    pub fn includes_type(&self, kind: EventType) -> bool {
        self.event_types.contains(&kind)
    }

    pub fn includes_rsvp(&self, rsvp: Rsvp) -> bool {
        self.rsvp.contains(&rsvp)
    }

    pub fn includes_busy(&self, busy: Busy) -> bool {
        self.busy.contains(&busy)
    }
}

/// A calendar in one connected account.
#[derive(Clone, Debug, PartialEq)]
pub struct Calendar {
    pub id: String,
    pub account_id: String,
    pub display_name: String,
    pub primary: bool,
    pub selected: bool,
    /// Per-calendar alert switch; only meaningful while `selected`.
    pub alert_enabled: bool,
    /// Per-calendar lead time override, in seconds.
    pub lead_override: Option<i64>,
    /// `#rrggbb` swatch colour, when the provider reports one.
    pub color: Option<String>,
    pub access: CalendarAccess,
    pub options: CalendarOptions,
}

impl Calendar {
    /// The three-state presentation of this calendar's selection and alert flags.
    pub fn display_mode(&self) -> DisplayMode {
        if !self.selected {
            DisplayMode::Off
        } else if self.alert_enabled {
            DisplayMode::AlertsAndAgenda
        } else {
            DisplayMode::AgendaOnly
        }
    }
}

/// Presentation of a calendar's selection and alert flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayMode {
    AlertsAndAgenda,
    AgendaOnly,
    Off,
}

impl DisplayMode {
    pub const ALL: [Self; 3] = [Self::AlertsAndAgenda, Self::AgendaOnly, Self::Off];

    pub fn label(self) -> &'static str {
        match self {
            Self::AlertsAndAgenda => "Alerts & agenda",
            Self::AgendaOnly => "Agenda only",
            Self::Off => "Off",
        }
    }
}

/// A provider ID is unique only within a calendar. An instance keeps its
/// original start even when rescheduled. Copy grouping is a separate decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct OccurrenceKey<'a> {
    account: &'a str,
    calendar: &'a str,
    provider_id: &'a str,
    original_start: Option<i64>,
}

impl<'a> OccurrenceKey<'a> {
    pub(crate) fn from_event(event: &'a shield_engine::calendar::NormalizedEvent) -> Self {
        let calendar = event
            .calendar
            .strip_prefix(&event.account)
            .and_then(|suffix| suffix.strip_prefix("::"))
            .unwrap_or(&event.calendar);
        Self {
            account: &event.account,
            calendar,
            provider_id: &event.id,
            original_start: event.original_start,
        }
    }

    /// Rune controls, scheduler and action payloads use the same opaque string.
    /// Length prefixes make embedded separators and Unicode unambiguous.
    pub(crate) fn encode(self) -> String {
        let mut key = String::new();
        for field in [self.account, self.calendar, self.provider_id] {
            key.push_str(&field.len().to_string());
            key.push(':');
            key.push_str(field);
        }
        match self.original_start {
            Some(origin) => key.push_str(&origin.to_string()),
            None => key.push('-'),
        }
        key
    }
}

/// One meeting occurrence, as a view renders it.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// Stable occurrence key.
    pub id: String,
    pub title: String,
    pub start: DateTime<Local>,
    pub end: DateTime<Local>,
    pub calendar_id: String,
    pub account_id: String,
    pub all_day: bool,
    /// True when the occurrence came from the local cache.
    pub from_cache: bool,
    pub room: Option<String>,
    pub links: Vec<MeetingLink>,
    pub rsvp: Rsvp,
    pub busy: Busy,
    pub kind: EventType,
    /// The provider's iCalendar UID, when it reports one.
    ///
    /// Only the engine can verify copies from the UID, origin and current times.
    pub ical_uid: Option<String>,
    /// The original start of this recurring instance, in Unix seconds.
    ///
    /// `None` means no origin; zero is a valid timestamp.
    pub original_start: Option<i64>,
    /// The series id, when this occurrence is an instance of a recurring event.
    ///
    /// Required, not decoration: the engine's copy identity treats an occurrence whose series
    /// is known but whose origin is missing as unverifiable, and refuses to group it. Without
    /// this field the adapter would claim "no series", which is a different fact.
    pub recurring_event_id: Option<String>,
}

impl Event {
    /// Fetch provenance alone may change without replacing the meeting
    /// the person acted on. All alert decisions share this comparison.
    pub(crate) fn same_version(&self, captured: &Self) -> bool {
        self.id == captured.id
            && self.account_id == captured.account_id
            && self.calendar_id == captured.calendar_id
            && self.original_start == captured.original_start
            && self.recurring_event_id == captured.recurring_event_id
            && self.ical_uid == captured.ical_uid
            && self.start == captured.start
            && self.end == captured.end
            && self.title == captured.title
            && self.room == captured.room
            && self.links == captured.links
            && self.rsvp == captured.rsvp
            && self.kind == captured.kind
            && self.busy == captured.busy
            && self.all_day == captured.all_day
    }

    pub fn has_link(&self) -> bool {
        !self.links.is_empty()
    }

    pub fn link(&self) -> Option<&MeetingLink> {
        self.links.first()
    }

    /// Length in whole minutes, floored at zero.
    pub fn minutes(&self) -> i64 {
        (self.end - self.start).num_minutes().max(0)
    }

    /// True when the event has started at `now`.
    pub fn started(&self, now: DateTime<Local>) -> bool {
        self.start <= now
    }
}

/// One offer under "Other snooze options".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnoozeChoice {
    pub label: String,
    pub seconds: i64,
}

/// An event that currently needs attention.
#[derive(Clone, Debug, PartialEq)]
pub struct Reminder {
    pub event: Event,
    /// Empty when the meeting is too close to safe-snooze.
    pub snoozes: Vec<SnoozeChoice>,
}

/// The full-screen alert surface's data.
#[derive(Clone, Debug, Default)]
pub struct AlertState {
    /// Remount controls when a press would otherwise target a different meeting.
    pub(crate) interaction_revision: u64,
    dismissal_target: Option<Event>,
    pub compact: bool,
    pub compact_until: Option<DateTime<Local>>,
    pub reminders: Vec<Reminder>,
    /// Index into `reminders`; clamped by [`Self::selected_reminder`].
    pub selected: usize,
    /// "Other snooze options" disclosure.
    pub show_snoozes: bool,
    /// True while the dismiss confirmation is open.
    pub confirming_dismiss: bool,
}

impl AlertState {
    pub(crate) fn expand(&mut self) {
        self.compact = false;
        self.compact_until = None;
    }

    pub(crate) fn invalidate_selection(&mut self) {
        self.interaction_revision = self.interaction_revision.wrapping_add(1);
        self.confirming_dismiss = false;
        self.dismissal_target = None;
        self.show_snoozes = false;
    }

    pub(crate) fn select(&mut self, index: usize) {
        if index < self.count() {
            if self.selected != index {
                self.invalidate_selection();
            }
            self.selected = index;
            self.show_snoozes = false;
        }
    }

    pub fn count(&self) -> usize {
        self.reminders.len()
    }

    pub fn is_empty(&self) -> bool {
        self.reminders.is_empty()
    }

    pub fn selected_reminder(&self) -> Option<&Reminder> {
        self.reminders.get(self.selected)
    }

    pub fn reminder(&self, index: usize) -> Option<&Reminder> {
        self.reminders.get(index)
    }

    /// True when any visible meeting can still be snoozed.
    pub fn any_snoozable(&self) -> bool {
        self.reminders.iter().any(|r| !r.snoozes.is_empty())
    }

    /// True when any visible meeting carries no link.
    pub fn any_without_link(&self) -> bool {
        self.reminders.iter().any(|r| !r.event.has_link())
    }

    /// True when any visible meeting came from the cache.
    pub fn any_stale(&self) -> bool {
        self.reminders.iter().any(|r| r.event.from_cache)
    }

    /// Removes the reminder at `index` and keeps the selection in range.
    pub fn remove(&mut self, index: usize) -> Option<Reminder> {
        if index >= self.reminders.len() {
            return None;
        }
        let removed = self.reminders.remove(index);
        if self.selected >= self.reminders.len() {
            self.selected = self.reminders.len().saturating_sub(1);
        }
        Some(removed)
    }
}

/// The join fallback strip's data.
#[derive(Clone, Debug, Default)]
pub struct FallbackState {
    /// The meeting the strip talks about.
    pub event_id: Option<String>,
    /// Browser the meeting opened in.
    pub opened_in: String,
    /// Non-fatal note about the launch.
    pub warning: Option<String>,
    /// Set when the launch failed.
    pub error: Option<String>,
}

impl FallbackState {
    /// True when the launch succeeded but something is worth saying.
    pub fn is_warning(&self) -> bool {
        self.error.is_some() || self.warning.is_some()
    }

    /// The one line under the title.
    pub fn detail(&self) -> Option<&str> {
        self.error.as_deref().or(self.warning.as_deref())
    }

    /// The strip's headline.
    pub fn headline(&self) -> String {
        if self.error.is_some() {
            "Meeting did not open".to_string()
        } else {
            format!("Opened in {}", self.opened_in)
        }
    }
}

/// One join-fallback strip that is on screen, with its own timeout.
///
/// Overlapping meetings open overlapping strips; each one closes on its own timer, and
/// closing one never touches the alert of another meeting.
#[derive(Clone, Debug)]
pub struct FallbackAlert {
    pub(crate) instance: u64,
    target: Option<Event>,
    /// The browser this launch used, so reopening repeats it.
    ///
    /// A strip says which browser opened the meeting. Reopening reads the same selection, so a
    /// later settings change cannot make the strip open somewhere else than it reports.
    launch: BrowserSelection,
    pub state: FallbackState,
    /// When the strip last opened or was reopened.
    pub shown_at: DateTime<Local>,
    /// How long it stays on screen, in seconds.
    pub timeout: i64,
}

impl FallbackAlert {
    /// A strip that starts its timeout now.
    pub fn new(state: FallbackState, now: DateTime<Local>) -> Self {
        Self {
            instance: 0,
            target: None,
            launch: BrowserSelection::default(),
            state,
            shown_at: now,
            timeout: FALLBACK_TIMEOUT_SECONDS,
        }
    }

    /// When the strip closes itself.
    pub fn expires_at(&self) -> DateTime<Local> {
        self.shown_at + Duration::seconds(self.timeout)
    }

    /// True once the timeout has passed.
    pub fn expired(&self, now: DateTime<Local>) -> bool {
        now >= self.expires_at()
    }

    /// Round up so an unexpired strip never displays zero.
    pub fn seconds_left(&self, now: DateTime<Local>) -> i64 {
        let left = self.expires_at() - now;
        left.num_seconds().max(0) + i64::from(left.subsec_nanos() > 0)
    }

    /// Restarts the timeout, as reopening the link does.
    pub fn reopen(&mut self, now: DateTime<Local>) {
        self.shown_at = now;
    }
}

/// How well the app is protecting the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthLevel {
    Healthy,
    Partial,
    Unavailable,
}

impl HealthLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Healthy => "Protected",
            Self::Partial => "Partly protected",
            Self::Unavailable => "Needs attention",
        }
    }
}

/// A next step offered by the health block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthAction {
    Refresh,
    Reconnect,
    OpenSettings,
}

impl HealthAction {
    pub const ALL: [Self; 3] = [Self::Refresh, Self::Reconnect, Self::OpenSettings];

    pub fn label(self) -> &'static str {
        match self {
            Self::Refresh => "Refresh",
            Self::Reconnect => "Reconnect",
            Self::OpenSettings => "Open Settings",
        }
    }
}

/// The protection summary the agenda shows.
#[derive(Clone, Debug)]
pub struct Health {
    pub level: HealthLevel,
    pub title: String,
    pub coverage: String,
    pub schedule: String,
    pub actions: Vec<HealthAction>,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            level: HealthLevel::Unavailable,
            title: "Calendar not connected".to_string(),
            coverage: "No calendar account is connected.".to_string(),
            schedule: "Connect a calendar to receive meeting alerts.".to_string(),
            actions: vec![HealthAction::OpenSettings],
        }
    }
}

/// Live fetch coverage for the current agenda selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgendaCoverage {
    #[default]
    Unknown,
    Loading,
    Partial,
    Complete,
}

/// Non-blocking problems the agenda surface reports.
#[derive(Clone, Debug, Default)]
pub struct Warnings {
    pub(crate) browser_failure: Option<BrowserFailure>,
    pub(crate) agenda_coverage: AgendaCoverage,
    pub(crate) fetch_window: Option<shield_engine::sync::Window>,
    pub(crate) fetched_at: Option<i64>,
    /// Settings could not be read or written.
    pub persistence: bool,
    /// Notifications are unavailable.
    pub notification: Option<String>,
    /// A short status line, such as a refresh failure.
    pub status: Option<String>,
    /// A Google sign-in is in progress.
    pub connecting: bool,
    /// The last desktop OAuth JSON import, as the session's safe feedback.
    ///
    /// Volatile session state: it is never persisted, and it never carries a file path,
    /// file contents or the client secret. A changed client id clears it.
    pub oauth_import: Option<String>,
}

impl Warnings {
    pub fn any(&self) -> bool {
        // `oauth_import` is the session's confirmation of an import, not a problem, so it
        // never raises the agenda's warning block.
        self.persistence || self.notification.is_some() || self.status.is_some() || self.connecting
    }
}

/// Which meetings the agenda lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibilityKind {
    NextMeetingOnly,
    NextHours,
    Today,
    NextDays,
}

impl VisibilityKind {
    pub const ALL: [Self; 4] = [
        Self::NextMeetingOnly,
        Self::NextHours,
        Self::Today,
        Self::NextDays,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::NextMeetingOnly => "Next meeting",
            Self::NextHours => "Next hours",
            Self::Today => "Today",
            Self::NextDays => "Next days",
        }
    }
}

/// The agenda's visible window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisibilityWindow {
    pub kind: VisibilityKind,
    /// Used by [`VisibilityKind::NextHours`], clamped to 1...12.
    pub hours: i32,
    /// Used by [`VisibilityKind::NextDays`], clamped to 1...7.
    pub days: i32,
}

impl Default for VisibilityWindow {
    fn default() -> Self {
        Self {
            kind: VisibilityKind::Today,
            hours: 4,
            days: 1,
        }
    }
}

impl VisibilityWindow {
    /// Ends the window at this instant.
    pub fn end(&self, now: DateTime<Local>) -> DateTime<Local> {
        let visibility = crate::engine_adapter::visibility_window(*self);
        shield_engine::sync::timing::visibility_end(now.timestamp(), &visibility, &Local)
            .and_then(|end| DateTime::from_timestamp(end, 0))
            .map_or(now, |end| end.with_timezone(&Local))
    }

    /// The window's one-line description.
    pub fn summary(&self) -> String {
        match self.kind {
            VisibilityKind::NextMeetingOnly => "your next meeting".to_string(),
            VisibilityKind::NextHours => format!("the next {} hours", self.hours),
            VisibilityKind::Today => "today".to_string(),
            VisibilityKind::NextDays => format!("the next {} days", self.days),
        }
    }
}

/// Browsers the app can hand a meeting link to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserKind {
    SystemDefault,
    Safari,
    Chrome,
    Arc,
    Chromium,
}

impl BrowserKind {
    pub const ALL: [Self; 5] = [
        Self::SystemDefault,
        Self::Safari,
        Self::Chrome,
        Self::Arc,
        Self::Chromium,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::SystemDefault => "System Default",
            Self::Safari => "Safari",
            Self::Chrome => "Google Chrome",
            Self::Arc => "Arc",
            Self::Chromium => "Chromium",
        }
    }

    /// The bundle identifier, or `None` for the system default.
    pub fn bundle_id(self) -> Option<&'static str> {
        match self {
            Self::SystemDefault => None,
            Self::Safari => Some("com.apple.Safari"),
            Self::Chrome => Some("com.google.Chrome"),
            Self::Arc => Some("company.thebrowser.Browser"),
            Self::Chromium => Some("org.chromium.Chromium"),
        }
    }

    /// True when the browser has selectable profiles.
    pub fn supports_profiles(self) -> bool {
        matches!(self, Self::Chrome | Self::Arc | Self::Chromium)
    }
}

/// A browser profile the user can pick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserProfile {
    pub id: String,
    pub display_name: String,
    pub browser: BrowserKind,
}

/// Browser plus optional profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserSelection {
    pub browser: BrowserKind,
    pub profile: Option<String>,
}

impl Default for BrowserSelection {
    fn default() -> Self {
        Self {
            browser: BrowserKind::SystemDefault,
            profile: None,
        }
    }
}

impl BrowserSelection {
    /// True when a profile is chosen for a browser that supports one.
    pub fn has_profile(&self) -> bool {
        self.browser.supports_profiles() && self.profile.is_some()
    }
}

/// One Google desktop client, as the Settings surface renders it.
///
/// The rows are ephemeral: [`State::sync_google_clients`] rebuilds them from the saved list in
/// [`Settings::google_client_ids`], and the saved list is the only persisted truth.
///
/// `instance` is an opaque control key. Capture [`Self::id`] and [`Self::instance`] together
/// when a control is built; a request that names a removed or replaced row is rejected without
/// an effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoogleClient {
    /// The exact trimmed public desktop client ID.
    pub id: String,
    /// The name the surface shows, such as "Google-Client 1".
    pub label: String,
    pub instance: u64,
    /// True only while this client's own sign-in attempt is in progress.
    pub connecting: bool,
    /// True while this client's imported file is still being stored.
    pub importing: bool,
    /// The attempt this row may cancel; `None` when nothing is pending.
    pub attempt: Option<u64>,
    /// Safe German feedback for this client. Never a secret, a path or a raw error.
    pub status: Option<String>,
    /// True when a sign-in may start from this client.
    pub ready: bool,
}

/// One scoped request for exactly one desktop client.
///
/// The reducer queues these in [`EditBuffers::client_commands`]. The session drains them with
/// [`State::take_client_commands`] before it reads the legacy [`Effect`]s, so a scoped request is
/// always routed by its captured target and never by a global flag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientCommand {
    /// Start one sign-in on this client. `account` is the expected account of a reconnect.
    Connect {
        client: String,
        instance: u64,
        attempt: u64,
        account: Option<String>,
    },
    /// Cancel the captured attempt of this client.
    Cancel {
        client: String,
        instance: u64,
        attempt: u64,
    },
    /// Remove one account binding of this client, after the person confirmed it.
    Remove {
        client: String,
        instance: u64,
        account: String,
    },
    /// Ask for the desktop OAuth JSON picker. `target` names the client to refresh, if any.
    Import { target: Option<(String, u64)> },
}

impl ClientCommand {
    /// The client this request is about; `None` for a global import.
    pub fn client(&self) -> Option<&str> {
        match self {
            Self::Connect { client, .. }
            | Self::Cancel { client, .. }
            | Self::Remove { client, .. } => Some(client),
            Self::Import { target } => target.as_ref().map(|(client, _)| client.as_str()),
        }
    }
}

/// Everything the Settings surface edits.
#[derive(Clone, Debug)]
pub struct Settings {
    pub default_lead: i64,
    pub default_snooze: i64,
    pub visibility: VisibilityWindow,
    pub show_event_titles: bool,
    pub sound_enabled: bool,
    pub urgent_repeat_sound: bool,
    pub sound_pulse: bool,
    pub sound_repeat_seconds: Option<u32>,
    pub ask_on_browser_failure: bool,
    pub presentation_default: bool,
    pub launch_at_login: bool,
    pub wake_grace: bool,
    pub browser: BrowserSelection,
    pub profiles: Vec<BrowserProfile>,
    /// The original single client ID. Kept for compatibility with the legacy surface and the
    /// legacy import path; it is not the owner of any account once clients are listed.
    pub google_client_id: String,
    /// Every saved desktop client ID, in the order the surface shows them.
    pub google_client_ids: Vec<String>,
    /// Public IDs whose previous Keychain item must be deleted before reuse.
    pub pending_secret_deletions: Vec<String>,
    /// Until registration commits, a crash must turn a new item into a cleanup request.
    pub(crate) staged_secret_imports: Vec<String>,
    /// Account to client bindings, as `(account_id, client_id)`. One account has one owner.
    pub google_account_clients: Vec<(String, String)>,
    /// The client that owns the original unscoped credential store.
    ///
    /// Only this client may use that namespace. It is never cleared by a client removal, so a
    /// later addition can never inherit the original credentials.
    pub legacy_google_client: Option<String>,
    /// True once the original single ID and its accounts were moved into the list above.
    pub google_clients_migrated: bool,
    /// True when a usable Google OAuth client configuration exists.
    pub has_client_configuration: bool,
    /// Account nicknames, keyed by account id.
    pub account_nicknames: Vec<(String, String)>,
    /// Calendar aliases, keyed by calendar id.
    pub calendar_aliases: Vec<(String, String)>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_lead: DEFAULT_LEAD_SECONDS,
            default_snooze: DEFAULT_SNOOZE_SECONDS,
            visibility: VisibilityWindow::default(),
            show_event_titles: true,
            sound_enabled: false,
            urgent_repeat_sound: false,
            sound_pulse: false,
            sound_repeat_seconds: None,
            ask_on_browser_failure: true,
            presentation_default: false,
            launch_at_login: false,
            wake_grace: true,
            browser: BrowserSelection::default(),
            profiles: Vec::new(),
            google_client_id: String::new(),
            google_client_ids: Vec::new(),
            pending_secret_deletions: Vec::new(),
            staged_secret_imports: Vec::new(),
            google_account_clients: Vec::new(),
            legacy_google_client: None,
            google_clients_migrated: false,
            has_client_configuration: false,
            account_nicknames: Vec::new(),
            calendar_aliases: Vec::new(),
        }
    }
}

impl Settings {
    pub fn account_nickname(&self, account_id: &str) -> Option<&str> {
        self.account_nicknames
            .iter()
            .find(|(id, value)| id == account_id && !value.trim().is_empty())
            .map(|(_, value)| value.as_str())
    }

    pub fn calendar_alias(&self, calendar_id: &str) -> Option<&str> {
        self.calendar_aliases
            .iter()
            .find(|(id, value)| id == calendar_id && !value.trim().is_empty())
            .map(|(_, value)| value.as_str())
    }

    /// A duration as "2 minutes" / "90 seconds".
    pub fn duration_label(seconds: i64) -> String {
        if seconds < 60 {
            format!("{seconds} seconds")
        } else if seconds % 60 == 0 {
            let minutes = seconds / 60;
            if minutes == 1 {
                "1 minute".to_string()
            } else {
                format!("{minutes} minutes")
            }
        } else {
            let minutes = seconds / 60;
            let rest = seconds % 60;
            format!("{minutes} min {rest} s")
        }
    }

    pub fn lead_label(&self) -> String {
        Self::duration_label(self.default_lead)
    }

    pub fn snooze_label(&self) -> String {
        Self::duration_label(self.default_snooze)
    }

    /// The profile matching the current selection, when both still exist.
    pub fn selected_profile(&self) -> Option<&BrowserProfile> {
        let id = self.browser.profile.as_deref()?;
        self.profiles
            .iter()
            .find(|p| p.id == id && p.browser == self.browser.browser)
    }
}

/// The month grid in the agenda popover.
#[derive(Clone, Debug)]
pub struct MonthView {
    pub expanded: bool,
    /// The month being shown, as its first day.
    pub month: NaiveDate,
    /// The day highlighted as today.
    pub today: NaiveDate,
}

impl Default for MonthView {
    fn default() -> Self {
        let today = Local::now().date_naive();
        Self {
            expanded: false,
            month: first_of_month(today),
            today,
        }
    }
}

impl MonthView {
    /// "September 2026".
    pub fn title(&self) -> String {
        self.month.format("%B %Y").to_string()
    }

    /// Monday-first weekday initials.
    pub const WEEKDAYS: [&'static str; 7] = ["M", "T", "W", "T", "F", "S", "S"];

    /// Leading blanks, then the month's days.
    pub fn cells(&self) -> Vec<Option<u32>> {
        let first = self.month;
        let leading = monday_first_index(first);
        let days = days_in_month(first);
        let mut cells = vec![None; leading];
        cells.extend((1..=days).map(Some));
        cells
    }

    /// Moves the shown month by `delta` months.
    pub fn shift(&mut self, delta: i32) {
        let mut year = self.month.year();
        let mut month0 = self.month.month0() as i32 + delta;
        while month0 < 0 {
            month0 += 12;
            year -= 1;
        }
        while month0 > 11 {
            month0 -= 12;
            year += 1;
        }
        if let Some(date) = NaiveDate::from_ymd_opt(year, month0 as u32 + 1, 1) {
            self.month = date;
        }
    }
}

/// Editable text the Settings surface binds, one buffer per field.
///
/// A view renders `text_input(&state.edit.<field>, ..)` and reads the value with
/// `.text()`; the shell commits it with an action.
#[derive(Clone, Debug, Default)]
pub struct EditBuffers {
    /// Session-only feedback from the anonymous report save dialog.
    pub diagnostic_export_status: Option<String>,
    pub account_nickname: TextEdit,
    pub calendar_alias: TextEdit,
    pub google_client_id: TextEdit,
    /// The saved client id the buffer was last seeded from; `None` until seeded.
    ///
    /// Settings can arrive after construction, when the store is read. Remembering the value
    /// the buffer came from lets it follow the saved id while the field holds no unsaved edit.
    pub google_client_id_seeded: Option<String>,
    /// The account the nickname buffer edits.
    pub nickname_target: Option<String>,
    /// The calendar the alias buffer edits, as its account scope.
    pub alias_target: Option<String>,
    /// Bumped whenever the saved Google client id changes, cleared included.
    ///
    /// Volatile UI state: a pending desktop JSON import snapshots it, so a manual edit that
    /// lands while the picker is open invalidates that import even if the id returns to the
    /// value the import was validated against. A client addition, removal or replacement bumps
    /// it as well, for the same reason.
    pub client_revision: u64,
    /// The rendered desktop clients. Ephemeral: [`State::sync_google_clients`] keeps one row per
    /// saved client and copies the saved order.
    pub google_clients: Vec<GoogleClient>,
    /// True while the reset of every preference waits for its confirmation.
    pub pending_defaults: bool,
    /// True while the add panel is disclosed.
    pub manual_client_open: bool,
    /// Scoped requests the session has not carried out yet, in dispatch order.
    pub client_commands: Vec<ClientCommand>,
    /// True when the session that owns this state declared exactly one provider.
    ///
    /// Ephemeral: the session declares its own capability at launch and nothing persists it.
    /// The default is the strict route, so a state no session has claimed never reaches a
    /// provider without a validated client request. A session that owns a single provider sets
    /// this and keeps its unscoped legacy actions working even though the restored settings are
    /// already the migrated shape. Every client id, binding and scoped command is validated
    /// exactly as before; only which route an *unscoped* legacy action takes depends on this.
    pub single_provider: bool,
    /// The client awaiting removal confirmation, as `(client_id, instance)`.
    pub pending_client_removal: Option<(String, u64)>,
    /// The client that owns the account removal awaiting confirmation.
    ///
    /// `None` means the legacy single-client path captured no target, so the session reads the
    /// legacy effect exactly as before.
    pub pending_removal_client: Option<(String, u64)>,
    /// Opaque key source for [`GoogleClient::instance`].
    client_sequence: u64,
    /// Opaque key source for [`GoogleClient::attempt`].
    client_attempt_sequence: u64,
}

/// A browser launch can acknowledge only the occurrence captured by an alert or a retry.
#[derive(Clone, Debug, PartialEq)]
pub enum LaunchIntent {
    /// Legacy unbound requests are never authorized to open a meeting.
    Agenda,
    AgendaAt(Box<Event>),
    Join(Box<Event>),
    Reopen(Box<Event>),
}

impl LaunchIntent {
    /// Used before browser access and by both result consumers. Future agenda
    /// meetings need not be due, but every launch must still name a live version.
    pub(crate) fn is_current(&self, state: &State, event_id: &str) -> bool {
        let captured = match self {
            Self::Agenda => return false,
            Self::AgendaAt(event) | Self::Join(event) | Self::Reopen(event) => event,
        };
        captured.end > state.now
            && state
                .event(event_id)
                .is_some_and(|event| event.same_version(captured))
    }
}

/// A choice for a single failed launch. Retrying never changes global preferences.
#[derive(Clone, Debug)]
pub struct BrowserFailure {
    pub(crate) instance: u64,
    pub event_id: String,
    pub title: String,
    pub message: String,
    event: Event,
    intent: LaunchIntent,
    launch: BrowserSelection,
}

/// Work the shell or native layer must carry out after a dispatch.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Persist the settings snapshot.
    SaveSettings,
    /// Persist reminder state.
    SaveReminders,
    /// Turn launch at login on or off with the OS.
    SetLaunchAtLogin(bool),
    OpenNotificationSettings,
    /// Play the alert sound; `urgent` repeats it near the start.
    PlayAlertSound {
        urgent: bool,
    },
    /// Open a URL in the configured browser.
    OpenUrl {
        url: String,
        browser: BrowserKind,
        profile: Option<String>,
    },
    /// Open one meeting's link. Carries the meeting and the urgency the action decided.
    OpenMeeting {
        intent: LaunchIntent,
        event_id: String,
        url: Option<String>,
        browser: BrowserKind,
        profile: Option<String>,
        urgent: bool,
    },
    /// Open the calendar event page instead of a meeting link.
    OpenEventPage {
        event_id: String,
    },
    /// Put text on the clipboard.
    CopyToClipboard(String),
    /// Show a surface.
    Show(Surface),
    /// Close a surface.
    Close(Surface),
    /// Re-read the calendar window.
    Refresh,
    /// Start one Google sign-in attempt for a new account.
    ///
    /// The session carries it out and owns its outcome: it publishes a new inventory with
    /// [`State::publish_accounts`] on success and ends the matching attempt with
    /// [`State::connect_finished`].
    Reconnect,
    /// Re-enter the Google sign-in flow for one known account.
    ReconnectAccount(String),
    /// Cancel the sign-in attempt that is in progress.
    CancelConnect,
    /// Ask the session for the native picker of a Google desktop OAuth JSON file.
    ///
    /// The session owns the dialog, reads the file and saves only the public client id.
    /// Nothing about the file — its bytes, path or secret — enters [`State`].
    ImportDesktopJson,
    /// Remove one account, after the user confirmed it.
    ///
    /// The account, its calendars and its meetings stay until the session publishes the
    /// provider's inventory.
    RemoveAccount(String),
    /// Ask the engine to schedule this occurrence for `seconds` from now.
    Schedule {
        event_id: String,
        seconds: i64,
    },
    /// Ask the engine to drop the occurrence's reminder.
    Cancel {
        event_id: String,
    },
    /// Mute this occurrence until it ends.
    Mute {
        event_id: String,
    },
    /// One diagnostic line. Never carries a title, link or address.
    Log(&'static str),
}

/// Which preview is open, if any.
///
/// A preview renders a synthetic surface. While one is open [`State::dispatch`] applies nothing
/// except [`Action::ClosePreview`] and queues no work, so inspecting a preview can never snooze,
/// dismiss, mute or launch a real meeting, and cannot leave an effect to run after it closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preview {
    Off,
    Alert,
}

impl Preview {
    /// True while the alert preview owns the alert surface.
    pub fn is_alert(self) -> bool {
        matches!(self, Self::Alert)
    }
}

/// One user intent. Views construct these; only [`State::dispatch`] applies them.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    // Agenda surface.
    OpenSettings,
    OpenNewEvent,
    ToggleMonth,
    SelectAgendaDay(NaiveDate),
    ShowToday,
    ShowPreviousMonth,
    ShowNextMonth,
    ToggleHealth,
    PerformHealth(HealthAction),
    CopyHealthSummary,
    TogglePresentation(bool),
    AlertAgain(String),
    OpenEvent(String),
    Tick,

    // Alert surface.
    SelectAlert(usize),
    SelectNext(String),
    ToggleCompact,
    ToggleSnoozes,
    Join,
    Snooze(Option<SnoozeChoice>),
    RequestDismiss,
    ConfirmDismiss,
    CancelDismiss,
    Mute,
    SnoozeAll,

    // Fallback surface. The unit variant acts on the topmost strip; the `At` variants act on
    // one strip of an overlap stack. An out-of-range index is ignored.
    FallbackOpenAgain,
    FallbackDismiss,
    FallbackClose,
    FallbackOpenAgainAt(usize),
    FallbackDismissAt(usize),
    FallbackCloseAt(usize),

    // Settings surface.
    SelectPane(SettingsPane),
    SetLead(i64),
    SetSnooze(i64),
    SetVisibilityKind(VisibilityKind),
    SetVisibilityHours(i32),
    SetVisibilityDays(i32),
    SetShowEventTitles(bool),
    SetSound(bool),
    SetUrgentRepeatSound(bool),
    SetSoundPulse(bool),
    SetSoundRepeatSeconds(Option<u32>),
    OpenNotificationSettings,
    SetAskOnBrowserFailure(bool),
    RetryBrowser,
    UseSystemBrowser,
    CancelBrowserRetry,
    RetryBrowserAt(u64),
    UseSystemBrowserAt(u64),
    CancelBrowserRetryAt(u64),
    SetPresentationDefault(bool),
    SetLaunchAtLogin(bool),
    SetWakeGrace(bool),
    SetBrowser(BrowserKind),
    SetBrowserProfile(Option<String>),
    SetGoogleClientId(String),
    /// Add one desktop client from the manual, add-only entry.
    AddGoogleClient(String),
    /// Ask for the desktop OAuth JSON picker without naming a client.
    ImportGoogleClientJson,
    /// Ask for the desktop OAuth JSON picker to refresh exactly this client.
    ReimportGoogleClientJson {
        client: String,
        instance: u64,
    },
    /// Start one sign-in on this client, expecting no particular account.
    AddAccountForClient {
        client: String,
        instance: u64,
    },
    /// Re-enter the Google sign-in flow for one account of this client.
    ReconnectClientAccount {
        client: String,
        instance: u64,
        account: String,
    },
    /// Cancel the captured attempt of exactly this client.
    CancelClientConnect {
        client: String,
        instance: u64,
        attempt: u64,
    },
    /// Ask to remove one account of this client, which needs the confirmation dialog.
    RemoveClientAccount {
        client: String,
        instance: u64,
        account: String,
    },
    /// Ask to remove one empty client, which needs the confirmation dialog.
    RemoveGoogleClient {
        client: String,
        instance: u64,
    },
    /// Remove the captured client after the person confirmed it.
    ConfirmRemoveGoogleClient {
        client: String,
        instance: u64,
    },
    /// Put the client removal dialog away.
    CancelRemoveGoogleClient,
    SetCalendarSelected {
        calendar: String,
        selected: bool,
    },
    SetCalendarDisplay {
        calendar: String,
        mode: DisplayMode,
    },
    SetCalendarLeadOverride {
        calendar: String,
        seconds: Option<i64>,
    },
    SetCalendarIncludeAllDay {
        calendar: String,
        include: bool,
    },
    SetCalendarEventType {
        calendar: String,
        kind: EventType,
        included: bool,
    },
    SetCalendarRsvp {
        calendar: String,
        rsvp: Rsvp,
        included: bool,
    },
    SetCalendarBusy {
        calendar: String,
        busy: Busy,
        included: bool,
    },
    SetAccountEnabled {
        account: String,
        enabled: bool,
    },
    BeginAccountNickname(String),
    BeginCalendarAlias(String),
    CommitNickname(String),
    CommitCalendarAlias(String),
    ClearNickname,
    ClearCalendarAlias,
    /// Add an account: the generic Google sign-in, with no account expected.
    AddAccount,
    /// Re-enter the Google sign-in flow for one known account.
    ReconnectAccount(String),
    /// Cancel the sign-in attempt that is in progress.
    CancelConnect,
    /// Ask the session for the native picker of a Google desktop OAuth JSON file.
    ImportDesktopJson,
    /// Session spelling of [`Action::AddAccount`], retained for existing wiring.
    ReconnectGoogle,
    RemoveAccount(String),
    ConfirmRemoveAccount,
    CancelRemoveAccount,
    RestoreDefaults,
    RetryPersistence,
    PreviewAlert,
    ClosePreview,
    CloseSettings,
}

#[derive(Clone, Debug, Default)]
pub struct NotificationRoute {
    pub alternate: Option<String>,
    pub request: Option<String>,
    pub selected: Option<String>,
    pub open_agenda: bool,
}

/// The app's whole view-facing state.
#[derive(Clone, Debug)]
pub struct State {
    /// Which surface this state renders.
    pub surface: Surface,
    /// The current local time. The shell advances it; views never read the clock.
    pub now: DateTime<Local>,
    /// Dark appearance. The shell sets it from the OS.
    pub dark: bool,

    pub settings: Settings,
    pub accounts: Vec<Account>,
    pub calendars: Vec<Calendar>,
    /// The occurrences the shell fetched. Filtering and scheduling are the engine's.
    pub events: Vec<Event>,
    /// The engine seam. Views never touch it.
    pub engine: crate::engine_adapter::EngineAdapter,
    /// What the engine derived for this state. Rebuilt by [`State::refresh`].
    pub derived: crate::engine_adapter::Derived,
    pub month: MonthView,
    /// The day the agenda lists, when the person moved it off today.
    ///
    /// `None` follows [`MonthView::today`], which is the day the agenda showed before a day
    /// could be picked, so the default needs no writer.
    pub agenda_day: Option<NaiveDate>,
    /// Volatile agenda disclosure. Only one occurrence can show its source at a time.
    pub agenda_details: Option<String>,
    pub next_focus: Option<String>,
    pub health: Health,
    pub diagnostics: crate::diagnostics::Diagnostics,
    pub warnings: Warnings,
    pub notification: NotificationRoute,
    pub presentation_mode: bool,
    pub health_expanded: bool,

    pub alert: AlertState,
    /// Join-fallback strips on screen, oldest first. Each owns its timeout.
    ///
    /// This stack is the only record of join results; the surface reads it directly.
    pub fallbacks: Vec<FallbackAlert>,
    pub(crate) strip_sequence: u64,

    pub pane: SettingsPane,
    /// The open preview, if any. See [`Preview`].
    pub preview: Preview,
    /// The last migration report, when one has been run.
    pub migration: Option<crate::migration::MigrationReport>,
    /// Account awaiting removal confirmation.
    pub pending_removal: Option<String>,
    pub edit: EditBuffers,

    /// Pending effects in dispatch order, drained by the host poll.
    pub effects: Vec<Effect>,
    pub(crate) last_action: Option<Action>,
}

impl State {
    /// A disconnected state. Only explicit demo entrypoints load fixtures.
    pub fn new() -> Self {
        Self::default()
    }

    /// The first meeting that has not started, inside the visibility window.
    ///
    /// The engine chooses it ([`crate::engine_adapter`]), so the menu bar text and the
    /// agenda headline agree with the reminder pipeline.
    pub fn next_event(&self) -> Option<&Event> {
        self.derived.next.as_deref().and_then(|id| self.event(id))
    }

    /// Meetings the engine places in the agenda window, ordered.
    pub fn agenda(&self) -> Vec<&Event> {
        self.derived
            .agenda
            .iter()
            .filter_map(|id| self.event(id))
            .collect()
    }

    /// Every meeting the alert surface is showing: the engine's due list plus re-armed ids,
    /// earliest first.
    pub fn alerting(&self) -> Vec<&Event> {
        self.alert
            .reminders
            .iter()
            .map(|reminder| &reminder.event)
            .collect()
    }

    /// Meetings whose reminder is due now, earliest first.
    pub fn due(&self) -> Vec<&Event> {
        self.derived
            .due
            .iter()
            .filter_map(|id| self.event(id))
            .collect()
    }

    /// Due meetings grouped into clusters that overlap in time.
    pub fn overlaps(&self) -> Vec<Vec<&Event>> {
        self.derived
            .overlaps
            .iter()
            .map(|cluster| cluster.iter().filter_map(|id| self.event(id)).collect())
            .collect()
    }

    pub fn agenda_coverage(&self) -> AgendaCoverage {
        if self.warnings.agenda_coverage == AgendaCoverage::Complete
            && (self
                .warnings
                .fetch_window
                .is_some_and(|w| self.now.timestamp() < w.start || self.now.timestamp() >= w.end)
                || self.warnings.fetched_at.is_some_and(|at| {
                    !(0..shield_engine::sync::timing::REFRESH_STALE_SECONDS)
                        .contains(&self.now.timestamp().saturating_sub(at))
                }))
        {
            return AgendaCoverage::Partial;
        }
        self.warnings.agenda_coverage
    }

    pub fn agenda_coverage_end(&self) -> DateTime<Local> {
        let end = self.settings.visibility.end(self.now);
        self.warnings.fetch_window.map_or(end, |window| {
            end.min(crate::engine_adapter::local_time(window.end))
        })
    }

    /// Full-day sidebar, independent of reminder eligibility and menu visibility.
    pub fn day_events(&self, day: NaiveDate) -> Vec<&Event> {
        let Some(window) = shield_engine::sync::timing::local_day(day, &Local) else {
            return Vec::new();
        };
        let mut events: Vec<_> = self
            .events
            .iter()
            .filter(|e| {
                e.start.timestamp() < window.end
                    && e.end.timestamp() > window.start
                    && self.account(&e.account_id).is_some_and(|a| a.enabled)
                    && self
                        .event_calendar(e)
                        .is_some_and(|c| c.selected && c.access != CalendarAccess::None)
            })
            .collect();
        events.sort_by_key(|e| (e.start, &e.title, &e.id));
        events
    }

    pub fn day_coverage(&self, day: NaiveDate) -> AgendaCoverage {
        let status = self.agenda_coverage();
        if status != AgendaCoverage::Complete {
            return status;
        }
        let Some(day) = shield_engine::sync::timing::local_day(day, &Local) else {
            return AgendaCoverage::Unknown;
        };
        match self.warnings.fetch_window {
            Some(w) if w.start <= day.start && day.end <= w.end => AgendaCoverage::Complete,
            Some(_) => AgendaCoverage::Partial,
            None => AgendaCoverage::Unknown,
        }
    }

    pub fn browser_failure(&self) -> Option<&BrowserFailure> {
        let failure = self.warnings.browser_failure.as_ref()?;
        (self.settings.ask_on_browser_failure
            && failure.event.end > self.now
            && self
                .event(&failure.event_id)
                .is_some_and(|e| e.same_version(&failure.event))
            && (!matches!(failure.intent, LaunchIntent::Join(_))
                || self.derived.due.contains(&failure.event_id)))
        .then_some(failure)
    }

    pub(crate) fn browser_result(&mut self, effect: &Effect, strip: &FallbackState) {
        let Effect::OpenMeeting {
            intent,
            event_id,
            browser,
            profile,
            url: Some(url),
            ..
        } = effect
        else {
            return;
        };
        let Some(event) = self.event(event_id).cloned() else {
            return;
        };
        if event.link().is_none_or(|link| link.url != *url) || !intent.is_current(self, event_id) {
            return;
        }
        let launch = BrowserSelection {
            browser: *browser,
            profile: profile.clone(),
        };
        if let Some(message) = &strip.error {
            if self.settings.ask_on_browser_failure {
                self.strip_sequence = self.strip_sequence.wrapping_add(1);
                self.warnings.browser_failure = Some(BrowserFailure {
                    instance: self.strip_sequence,
                    event_id: event_id.clone(),
                    title: if self.settings.show_event_titles {
                        event.title.clone()
                    } else {
                        "Privater Termin".into()
                    },
                    message: message.clone(),
                    event,
                    intent: intent.clone(),
                    launch,
                });
            }
        } else {
            if self
                .warnings
                .browser_failure
                .as_ref()
                .is_some_and(|f| f.event_id == *event_id)
            {
                self.clear_browser_failure();
            }
            if let Some(alert) = self
                .fallbacks
                .iter_mut()
                .rev()
                .find(|a| a.state.event_id.as_ref() == Some(event_id))
            {
                alert.launch = launch;
            }
        }
    }

    fn clear_browser_failure(&mut self) {
        if let Some(failure) = self.warnings.browser_failure.take()
            && self.warnings.status.as_ref() == Some(&failure.message)
        {
            self.warnings.status = None;
        }
    }

    pub fn calendar(&self, id: &str) -> Option<&Calendar> {
        self.calendars.iter().find(|c| c.id == id)
    }

    pub fn calendar_mut(&mut self, id: &str) -> Option<&mut Calendar> {
        self.calendars.iter_mut().find(|c| c.id == id)
    }

    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    /// The account-qualified identity of a calendar: `account::calendar`.
    ///
    /// The engine, reminder persistence and the calendar settings already key calendars by this
    /// string, so an alias or a control keyed by it can never reach another account's calendar.
    pub fn calendar_scope(&self, calendar: &Calendar) -> String {
        crate::engine_adapter::scoped_id(&calendar.account_id, &calendar.id)
    }

    /// True when more than one account reports a calendar with this raw id.
    pub fn calendar_id_is_shared(&self, id: &str) -> bool {
        self.calendars
            .iter()
            .filter(|calendar| calendar.id == id)
            .count()
            > 1
    }

    /// What a control passes to identify this calendar.
    ///
    /// Even a unique raw id can belong to another account by the time a click arrives.
    pub fn calendar_selector(&self, calendar: &Calendar) -> String {
        self.calendar_scope(calendar)
    }

    /// Resolves what a control identified to one calendar, or `None` when it is ambiguous.
    ///
    /// An exact account scope wins. A raw id resolves only while exactly one account reports
    /// it: a shared raw id is ambiguous and must do nothing rather than reach the first match.
    pub fn calendar_by_selector(&self, selector: &str) -> Option<&Calendar> {
        self.calendar_index(selector)
            .and_then(|index| self.calendars.get(index))
    }

    fn calendar_index(&self, selector: &str) -> Option<usize> {
        // A missing scope must never fall back to another row's raw id.
        // Legacy unqualified inputs are accepted only while unambiguous.
        let scoped = selector.contains("::");
        let mut matching = self.calendars.iter().enumerate().filter(|(_, calendar)| {
            if scoped {
                self.calendar_scope(calendar) == selector
            } else {
                calendar.id == selector
            }
        });
        match (matching.next(), matching.next()) {
            (Some((index, _)), None) => Some(index),
            _ => None,
        }
    }

    fn calendar_mut_for(&mut self, selector: &str) -> Option<&mut Calendar> {
        let index = self.calendar_index(selector)?;
        self.calendars.get_mut(index)
    }

    /// The alias stored for this calendar, scoped to its account.
    ///
    /// An alias saved before keys were account-scoped stays readable while its raw id belongs
    /// to one account only. A shared raw id resolves to nothing, never to the wrong account.
    pub fn calendar_alias_for(&self, calendar: &Calendar) -> Option<&str> {
        if let Some(alias) = self.settings.calendar_alias(&self.calendar_scope(calendar)) {
            return Some(alias);
        }
        if calendar.id.contains("::") || self.calendar_id_is_shared(&calendar.id) {
            return None;
        }
        self.settings.calendar_alias(&calendar.id)
    }

    /// The name to show for a calendar: its alias, else the name the provider reports.
    pub fn calendar_display_name(&self, calendar: &Calendar) -> String {
        self.calendar_alias_for(calendar)
            .unwrap_or(&calendar.display_name)
            .to_string()
    }

    pub fn event(&self, id: &str) -> Option<&Event> {
        self.events.iter().find(|e| e.id == id)
    }

    /// The calendar name to show: its alias, else the account nickname for a primary
    /// calendar, else the calendar name.
    pub fn calendar_name(&self, event: &Event) -> String {
        let Some(calendar) = self.event_calendar(event) else {
            return event.calendar_id.clone();
        };
        if self.calendar_alias_for(calendar).is_some() {
            return self.calendar_display_name(calendar);
        }
        if calendar.primary
            && let Some(nickname) = self.settings.account_nickname(&event.account_id)
        {
            return nickname.to_string();
        }
        calendar.display_name.clone()
    }

    pub(crate) fn event_calendar(&self, event: &Event) -> Option<&Calendar> {
        self.calendars
            .iter()
            .find(|c| c.account_id == event.account_id && c.id == event.calendar_id)
    }

    /// The account name to show: nickname, else the account's own name.
    pub fn account_name(&self, account_id: &str) -> String {
        self.account(account_id)
            .map(|a| a.shown_name(&self.settings).to_owned())
            .unwrap_or_else(|| "Google-Konto".into())
    }

    /// The saved desktop clients, in their saved order.
    ///
    /// Reads the persisted list directly, so a view sees every saved client even before
    /// [`Self::sync_google_clients`] has built the rows. A client without a row yet is shown
    /// as not ready: no sign-in can start from a row the session has not prepared.
    pub fn google_clients(&self) -> Vec<GoogleClient> {
        let mut rows: Vec<GoogleClient> = Vec::new();
        for (index, id) in self.settings.google_client_ids.iter().enumerate() {
            if rows.iter().any(|row| &row.id == id) {
                continue;
            }
            let mut row = match self.edit.google_clients.iter().find(|row| &row.id == id) {
                Some(row) => row.clone(),
                None => GoogleClient {
                    id: id.clone(),
                    label: String::new(),
                    instance: 0,
                    connecting: false,
                    importing: false,
                    attempt: None,
                    status: None,
                    ready: false,
                },
            };
            row.label = client_label(index);
            rows.push(row);
        }
        rows
    }

    /// One saved client's row, by its public ID.
    ///
    /// The session uses this to publish a recovery result on the row it belongs to.
    pub fn google_client_mut(&mut self, id: &str) -> Option<&mut GoogleClient> {
        self.sync_google_clients();
        self.edit.google_clients.iter_mut().find(|row| row.id == id)
    }

    /// Replaces one saved client's row, with a new instance key.
    ///
    /// A same-ID reimport keeps the public ID and invalidates every control that was built from
    /// the previous configuration. The row is not ready until the session verified it again.
    pub fn replace_google_client(&mut self, id: &str) -> Option<u64> {
        if !self.client_id_saved(id) {
            return None;
        }
        let instance = self.next_client_instance();
        match self.edit.google_clients.iter_mut().find(|row| row.id == id) {
            Some(row) => {
                row.instance = instance;
                row.connecting = false;
                row.importing = false;
                row.attempt = None;
                row.status = None;
                row.ready = false;
            }
            None => self.edit.google_clients.push(GoogleClient {
                id: id.to_string(),
                label: String::new(),
                instance,
                connecting: false,
                importing: false,
                attempt: None,
                status: None,
                ready: false,
            }),
        }
        self.edit
            .client_commands
            .retain(|command| command.client() != Some(id));
        self.edit.client_revision = self.edit.client_revision.wrapping_add(1);
        self.save();
        Some(instance)
    }

    /// Ensures one rendered row per saved client, in the order the rows were created.
    ///
    /// The rows are ephemeral, so a load has to rebuild them. A client that is no longer saved
    /// loses its row, and with it every queued request that named it.
    pub fn sync_google_clients(&mut self) {
        let saved = self.settings.google_client_ids.clone();
        self.edit
            .google_clients
            .retain(|row| saved.iter().any(|id| id == &row.id));
        self.edit.client_commands.retain(|command| {
            command
                .client()
                .is_none_or(|id| saved.iter().any(|saved| saved == id))
        });
        if let Some((client, _)) = &self.edit.pending_client_removal
            && !saved.iter().any(|id| id == client)
        {
            self.edit.pending_client_removal = None;
        }
        for id in saved {
            if self.edit.google_clients.iter().any(|row| row.id == id) {
                continue;
            }
            let instance = self.next_client_instance();
            self.edit.google_clients.push(GoogleClient {
                id,
                label: String::new(),
                instance,
                connecting: false,
                importing: false,
                attempt: None,
                status: None,
                ready: false,
            });
        }
    }

    /// The client that owns this account, when the saved settings bind one.
    ///
    /// A binding that names a client which is no longer saved is returned as it stands: it is
    /// evidence of ownership, so the surface shows the account separately instead of guessing.
    pub fn account_client_id(&self, account_id: &str) -> Option<&str> {
        self.settings
            .google_account_clients
            .iter()
            .find(|(account, client)| account == account_id && !client.trim().is_empty())
            .map(|(_, client)| client.as_str())
    }

    /// Asks before every preference and calendar filter is overwritten.
    pub(crate) fn ask_to_restore_defaults(&mut self) {
        self.close_confirmations();
        self.edit.pending_defaults = true;
    }

    /// One question at a time: a new one replaces whatever was still being asked.
    fn close_confirmations(&mut self) {
        self.edit.pending_defaults = false;
        self.edit.pending_client_removal = None;
        self.edit.pending_removal_client = None;
        self.pending_removal = None;
    }

    /// The client whose removal the person is confirming.
    pub fn pending_client_removal(&self) -> Option<&str> {
        self.edit
            .pending_client_removal
            .as_ref()
            .map(|(client, _)| client.as_str())
    }

    /// Binds one account to one client, unless another client already owns it.
    ///
    /// Returns false when the account or the client is unknown, or when the account already
    /// belongs to a different client: one Google identity has one owner, and a later sign-in
    /// never transfers it.
    pub fn bind_account_client(&mut self, account: &str, client: &str) -> bool {
        if self.account(account).is_none() || !self.client_id_saved(client) {
            return false;
        }
        match self.account_client_id(account) {
            Some(bound) if bound == client => true,
            Some(_) => false,
            None => {
                self.settings
                    .google_account_clients
                    .push((account.to_string(), client.to_string()));
                self.save();
                true
            }
        }
    }

    /// Takes the scoped requests queued since the last drain.
    ///
    /// The session drains this before it reads [`State::effects`], so a request that names a
    /// client is never carried out through another client's provider.
    pub fn take_client_commands(&mut self) -> Vec<ClientCommand> {
        std::mem::take(&mut self.edit.client_commands)
    }

    /// Seeds the multi-client surface with synthetic clients. Test fixtures only.
    #[cfg(test)]
    pub fn seed_google_clients_for_test(&mut self, clients: &[&str], bindings: &[(&str, &str)]) {
        self.seed_google_clients(clients, bindings);
    }

    /// Seeds the multi-client surface with synthetic clients. Demo fixtures only.
    ///
    /// The demo is the fixture the design review reads, so it needs the same ready rows a
    /// verified client has, without a credential, a session or a network call.
    pub(crate) fn seed_google_clients_for_demo(
        &mut self,
        clients: &[&str],
        bindings: &[(&str, &str)],
    ) {
        self.seed_google_clients(clients, bindings);
    }

    fn seed_google_clients(&mut self, clients: &[&str], bindings: &[(&str, &str)]) {
        let mut ids: Vec<String> = Vec::new();
        for id in clients {
            let id = id.trim();
            if !id.is_empty() && !ids.iter().any(|saved| saved == id) {
                ids.push(id.to_string());
            }
        }
        let mut pairs: Vec<(String, String)> = Vec::new();
        for (account, client) in bindings {
            let (account, client) = (account.trim(), client.trim());
            if account.is_empty()
                || client.is_empty()
                || !ids.iter().any(|saved| saved == client)
                || pairs.iter().any(|(saved, _)| saved == account)
            {
                continue;
            }
            pairs.push((account.to_string(), client.to_string()));
        }
        self.settings.google_client_ids = ids;
        self.settings.google_account_clients = pairs;
        self.settings.google_clients_migrated = true;
        self.settings.legacy_google_client = None;
        self.settings.has_client_configuration = !self.settings.google_client_ids.is_empty();
        self.edit.google_clients.clear();
        self.edit.client_commands.clear();
        self.edit.pending_client_removal = None;
        self.edit.pending_removal_client = None;
        self.sync_google_clients();
        for row in &mut self.edit.google_clients {
            row.ready = true;
        }
        self.edit.google_client_id = TextEdit::default();
        self.edit.google_client_id_seeded = Some(String::new());
    }

    /// The client a legacy provider action may act on, when exactly one owner is evident.
    fn legacy_owner_target(&self) -> Option<(String, u64)> {
        let id = self.settings.legacy_google_client.as_deref()?;
        let row = self.client_row(id, self.client_row_instance(id)?)?;
        (!row.connecting).then(|| (row.id.clone(), row.instance))
    }

    fn client_id_saved(&self, id: &str) -> bool {
        self.settings
            .google_client_ids
            .iter()
            .any(|saved| saved == id)
    }

    fn client_row(&self, id: &str, instance: u64) -> Option<&GoogleClient> {
        if !self.client_id_saved(id) {
            return None;
        }
        self.edit
            .google_clients
            .iter()
            .find(|row| row.id == id && row.instance == instance)
    }

    fn client_row_mut(&mut self, id: &str, instance: u64) -> Option<&mut GoogleClient> {
        if !self.client_id_saved(id) {
            return None;
        }
        self.edit
            .google_clients
            .iter_mut()
            .find(|row| row.id == id && row.instance == instance)
    }

    fn client_row_instance(&self, id: &str) -> Option<u64> {
        self.edit
            .google_clients
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.instance)
    }

    /// True when this exact row may start a sign-in now.
    fn client_accepts_work(&self, id: &str, instance: u64) -> bool {
        self.client_row(id, instance)
            .is_some_and(|row| row.ready && !row.connecting && row.attempt.is_none())
    }

    /// True when this exact row may be removed: empty and idle.
    fn client_accepts_removal(&self, id: &str, instance: u64) -> bool {
        self.client_row(id, instance).is_some_and(|row| {
            !row.connecting
                && row.attempt.is_none()
                && !self
                    .settings
                    .google_account_clients
                    .iter()
                    .any(|(account, client)| client == id && self.account(account).is_some())
        })
    }

    fn next_client_instance(&mut self) -> u64 {
        loop {
            self.edit.client_sequence = self.edit.client_sequence.wrapping_add(1);
            if self.edit.client_sequence == 0 {
                continue;
            }
            let instance = self.edit.client_sequence;
            if !self
                .edit
                .google_clients
                .iter()
                .any(|row| row.instance == instance)
            {
                return instance;
            }
        }
    }

    fn next_client_attempt(&mut self) -> u64 {
        self.edit.client_attempt_sequence = self.edit.client_attempt_sequence.wrapping_add(1);
        if self.edit.client_attempt_sequence == 0 {
            self.edit.client_attempt_sequence = 1;
        }
        self.edit.client_attempt_sequence
    }

    /// Records one scoped sign-in start on its own row and queues the request.
    fn begin_client_connect(&mut self, client: &str, instance: u64, account: Option<String>) {
        if !self.client_accepts_work(client, instance) {
            return;
        }
        let attempt = self.next_client_attempt();
        if let Some(row) = self.client_row_mut(client, instance) {
            row.connecting = true;
            row.attempt = Some(attempt);
            row.status = None;
        }
        self.edit.client_commands.push(ClientCommand::Connect {
            client: client.to_string(),
            instance,
            attempt,
            account,
        });
    }

    /// True when an unscoped legacy action must address one client instead of one provider.
    ///
    /// The decision is the session's declared capability, never the persisted migration
    /// marker: a single-provider session restores migrated settings and still owns exactly one
    /// provider, while a live session owns a validated client per request.
    fn scoped_routes(&self) -> bool {
        !self.edit.single_provider && self.settings.google_clients_migrated
    }

    /// Keeps the configuration flag in step with whichever source owns it.
    fn recompute_client_configuration(&mut self) {
        self.settings.has_client_configuration = !self.settings.google_client_id.trim().is_empty()
            || !self.settings.google_client_ids.is_empty();
    }

    /// Moves the original single saved ID and its accounts into the saved list, once.
    ///
    /// The original ID keeps its credential namespace through
    /// [`Settings::legacy_google_client`], and every existing account keeps its ID, its calendar
    /// choices and its aliases: only the owner becomes explicit.
    fn migrate_legacy_client(&mut self) -> bool {
        if self.settings.google_clients_migrated {
            return false;
        }
        let legacy = self.settings.google_client_id.trim().to_string();
        if !legacy.is_empty() {
            if !self
                .settings
                .google_client_ids
                .iter()
                .any(|id| id == &legacy)
            {
                self.settings.google_client_ids.insert(0, legacy.clone());
            }
            if self.settings.legacy_google_client.is_none() {
                self.settings.legacy_google_client = Some(legacy.clone());
            }
            for account in &self.accounts {
                if self.account_client_id(&account.id).is_none() {
                    self.settings
                        .google_account_clients
                        .push((account.id.clone(), legacy.clone()));
                }
            }
            if !self.edit.google_clients.iter().any(|row| row.id == legacy) {
                let instance = self.next_client_instance();
                self.edit.google_clients.push(GoogleClient {
                    id: legacy,
                    label: String::new(),
                    instance,
                    // The saved single client is configured already; it needs no recovery.
                    ready: self.settings.has_client_configuration,
                    connecting: false,
                    importing: false,
                    attempt: None,
                    status: None,
                });
            }
        }
        self.settings.google_clients_migrated = true;
        self.recompute_client_configuration();
        true
    }

    /// Starts one Google sign-in attempt for a new account.
    ///
    /// The reducer records the intent only. The provider call, its cancellation and its
    /// outcome belong to the session, which ends the attempt with [`Self::connect_finished`]
    /// and publishes confirmed changes with [`Self::publish_accounts`].
    fn begin_connect(&mut self) {
        if self.warnings.connecting || !self.settings.has_client_configuration {
            return;
        }
        self.warnings.connecting = true;
        self.effect(Effect::Reconnect);
    }

    /// Only the session knows which result ends the active sign-in.
    pub fn connect_finished(&mut self) {
        self.warnings.connecting = false;
    }

    /// Publishes the account inventory the provider confirmed.
    ///
    /// Call this only after a successful provider call. An account that is gone takes its
    /// calendars, meetings, nickname and calendar aliases with it, so no local name or
    /// meeting outlives the access behind it. Inventory reads may overlap a sign-in.
    pub fn publish_accounts(&mut self, accounts: Vec<Account>) {
        self.diagnostics.retain_accounts(&accounts);
        let changed = self.accounts != accounts;
        if changed {
            self.warnings.agenda_coverage = AgendaCoverage::Unknown;
        }
        let kept: Vec<String> = accounts.iter().map(|account| account.id.clone()).collect();
        let purged = self.engine.retain_accounts(&kept);
        let removed = |id: &String| {
            self.events
                .iter()
                .any(|e| e.id == *id && !kept.contains(&e.account_id))
        };
        self.fallbacks
            .retain(|strip| !strip.state.event_id.as_ref().is_some_and(removed));
        for target in [
            &mut self.notification.selected,
            &mut self.notification.request,
            &mut self.notification.alternate,
        ] {
            if target.as_ref().is_some_and(removed) {
                *target = None;
            }
        }
        self.close_fallback_surface(false);
        let kept_calendars: Vec<String> = self
            .calendars
            .iter()
            .filter(|calendar| kept.contains(&calendar.account_id))
            .map(|calendar| self.calendar_scope(calendar))
            .collect();
        // A name saved before calendar keys were account-scoped sits under the raw id.
        // [`State::calendar_alias_for`] still reads it while that id names one calendar, so
        // the name has to survive an inventory publish in exactly that case. A raw id another
        // account also reports, or one whose calendar is leaving, cannot be attributed: it
        // must go rather than attach itself to a copy.
        let legacy_aliases: Vec<String> = self
            .calendars
            .iter()
            .filter(|calendar| !calendar.id.contains("::"))
            .filter(|calendar| kept.contains(&calendar.account_id))
            .filter(|calendar| {
                self.calendars
                    .iter()
                    .filter(|other| other.id == calendar.id)
                    .count()
                    == 1
            })
            .map(|calendar| calendar.id.clone())
            .collect();
        self.accounts = accounts;
        self.calendars
            .retain(|calendar| kept.contains(&calendar.account_id));
        self.events.retain(|event| kept.contains(&event.account_id));
        self.settings
            .account_nicknames
            .retain(|(id, _)| kept.contains(id));
        // A binding outlives no account: the owner of a gone account cannot be inferred later.
        self.settings
            .google_account_clients
            .retain(|(account, _)| kept.contains(account));
        self.settings
            .calendar_aliases
            .retain(|(id, _)| kept_calendars.contains(id) || legacy_aliases.contains(id));
        // An editor opened for a removed account or calendar must not write afterwards.
        if self
            .edit
            .nickname_target
            .as_ref()
            .is_some_and(|account| !kept.contains(account))
        {
            self.edit.nickname_target = None;
        }
        if self
            .edit
            .alias_target
            .as_ref()
            .is_some_and(|target| !kept_calendars.contains(target))
        {
            self.edit.alias_target = None;
        }
        if self
            .pending_removal
            .as_ref()
            .is_some_and(|pending| !kept.contains(pending))
        {
            self.pending_removal = None;
            self.edit.pending_removal_client = None;
        }
        self.refresh();
        if changed {
            self.effect(Effect::SaveSettings);
        } else if purged {
            // A previous run may have saved settings but missed reminders.
            self.effect(Effect::SaveReminders);
        }
        if changed {
            self.effect(Effect::Refresh);
        }
    }

    /// True when the event's calendar still allows an alerts.
    pub fn alerts_enabled_for(&self, event: &Event) -> bool {
        self.event_calendar(event)
            .is_some_and(|c| c.selected && c.alert_enabled && c.access != CalendarAccess::None)
    }

    /// The lead time the engine applies to an event, in seconds.
    pub fn lead_for(&self, event: &Event) -> i64 {
        self.engine.lead_time(self, event)
    }

    /// True when an upcoming meeting can be alerted again.
    pub fn can_alert_again(&self, event: &Event) -> bool {
        event.end > self.now
            && self.alerts_enabled_for(event)
            && self.engine.is_acknowledged(event, self.now.timestamp())
    }

    /// Called only after the browser accepted a launch. A stale completion must not
    /// suppress a changed occurrence, a snoozed meeting, or a later selection.
    pub fn accept_launch(&mut self, intent: &LaunchIntent) -> bool {
        let captured = match intent {
            LaunchIntent::Agenda | LaunchIntent::AgendaAt(_) => return false,
            LaunchIntent::Join(event) | LaunchIntent::Reopen(event) => event.as_ref(),
        };
        if self.preview.is_alert()
            || captured.end <= self.now
            || !captured.has_link()
            || !self.derived.due.contains(&captured.id)
        {
            return false;
        }
        let Some(current) = self.events.iter().find(|e| e.same_version(captured)) else {
            return false;
        };
        self.engine.acknowledge(current);
        self.refresh();
        self.effect(Effect::SaveReminders);
        true
    }

    /// True when snoozing the selected meeting is safe.
    pub fn can_snooze(&self, reminder: &Reminder) -> bool {
        self.snooze_delay(reminder, self.settings.default_snooze)
            .is_some()
    }

    pub(crate) fn snooze_delay(&self, reminder: &Reminder, requested: i64) -> Option<i64> {
        let seconds = requested.min(Self::safe_seconds(&reminder.event, self.now));
        (seconds > 0).then_some(seconds)
    }

    fn close_expired_choices(&mut self) {
        if !self
            .alert
            .selected_reminder()
            .is_some_and(|r| self.can_snooze(r))
        {
            self.alert.show_snoozes = false;
        }
    }

    /// Rebuilds everything the engine derives, then keeps the alert list in step.
    ///
    /// Call after any change to events, calendars, settings or the clock. [`State::dispatch`]
    /// and [`State::tick`] call it; views do not.
    pub fn refresh(&mut self) {
        self.sync_google_clients();
        self.month.month = first_of_month(self.agenda_day.unwrap_or(self.month.today));
        self.seed_client_id_buffer();
        let prefs = self.engine.preferences(self);
        let window_end = self.settings.visibility.end(self.now).timestamp();
        let derived = self
            .engine
            .reconcile(&prefs, &self.events, self.now.timestamp(), window_end);
        self.derived = derived;
        if self
            .agenda_details
            .as_ref()
            .is_some_and(|id| !self.derived.agenda.contains(id))
        {
            self.agenda_details = None;
        }
        if self.warnings.browser_failure.is_some() && self.browser_failure().is_none() {
            self.clear_browser_failure();
        }
        if !self.fallbacks.is_empty() {
            self.fallbacks.retain(|strip| {
                strip
                    .target
                    .as_ref()
                    .is_none_or(|target| self.events.iter().any(|e| e.same_version(target)))
            });
            self.close_fallback_surface(true);
        }
        if let Some(id) = &self.next_focus
            && (!self.derived.agenda.contains(id)
                || !matches!((self.event(id), self.next_event()), (Some(a), Some(b)) if a.start == b.start))
        {
            self.next_focus = None;
        }
        self.rebuild_alert();
    }

    /// Keeps the client id field in step with the saved value until the person edits it.
    ///
    /// The store is read after construction, so the buffer cannot be filled when the state is
    /// made. It follows the saved id until it holds an unsaved edit: reopening the pane shows
    /// the saved id, and applying an untouched field cannot clear it.
    ///
    /// Once the client list is saved, the field is an add-only entry and reopens empty: it can
    /// add a client but never edit or clear one.
    fn seed_client_id_buffer(&mut self) {
        if self.scoped_routes() {
            if self.edit.google_client_id_seeded.as_deref() != Some("") {
                self.edit.google_client_id = TextEdit::default();
                self.edit.google_client_id_seeded = Some(String::new());
            }
            return;
        }
        if self.edit.google_client_id_seeded.as_deref()
            == Some(self.settings.google_client_id.as_str())
        {
            return;
        }
        self.edit.google_client_id = TextEdit::new(self.settings.google_client_id.clone());
        self.edit.google_client_id_seeded = Some(self.settings.google_client_id.clone());
    }

    /// Re-derives the alert list from the engine's due meetings plus re-armed ids.
    fn rebuild_alert(&mut self) {
        let selected = self.alert.selected_reminder().map(|r| r.event.id.clone());
        let ids = self.derived.due.clone();
        let now = self.now;
        let reminders: Vec<Reminder> = ids
            .iter()
            .filter_map(|id| {
                let event = self.event(id)?.clone();
                if event.end <= now {
                    return None;
                }
                let snoozes = Self::snoozes_for(&event, now);
                Some(Reminder { event, snoozes })
            })
            .collect();
        let index = selected
            .and_then(|id| reminders.iter().position(|r| r.event.id == id))
            .unwrap_or(0);
        // Compact is consent for this set only. A replacement can arrive in
        // the very turn that removes the old meeting, without an empty frame.
        let same_set = self.alert.count() == reminders.len()
            && reminders.iter().all(|new| {
                self.alert
                    .reminders
                    .iter()
                    .any(|old| new.event.same_version(&old.event))
            });
        if !same_set || reminders.is_empty() {
            self.alert.expand();
        }
        let same_selection = match (self.alert.selected_reminder(), reminders.get(index)) {
            (Some(old), Some(new)) => old.event.same_version(&new.event),
            (None, None) => true,
            _ => false,
        };
        if !same_selection {
            self.alert.invalidate_selection();
        } else if !same_set
            || self
                .alert
                .reminders
                .iter()
                .zip(&reminders)
                .any(|(a, b)| a.event.id != b.event.id)
        {
            self.alert.interaction_revision = self.alert.interaction_revision.wrapping_add(1);
        }
        self.alert.reminders = reminders;
        self.alert.selected = index;
        self.close_expired_choices();
        if self.alert.is_empty() && self.surface == Surface::Alert && !self.preview.is_alert() {
            self.surface = Surface::Agenda;
            self.effect(Effect::Close(Surface::Alert));
        }
    }

    /// Adds a join-fallback strip, restarting every timer only for the new one.
    pub fn show_fallback(&mut self, fallback: FallbackState) {
        let mut strip = FallbackAlert::new(fallback, self.now);
        self.strip_sequence = self.strip_sequence.wrapping_add(1);
        strip.instance = self.strip_sequence;
        strip.launch = self.settings.browser.clone();
        strip.target = strip
            .state
            .event_id
            .as_deref()
            .and_then(|id| self.event(id))
            .cloned();
        self.fallbacks.push(strip);
        self.surface = Surface::Fallback;
        self.effect(Effect::Show(Surface::Fallback));
    }

    /// Closes every strip whose timeout has passed. Returns how many closed.
    ///
    /// Called from [`State::advance`]; a closed strip never dismisses a meeting, so an alert
    /// that is still to come is preserved.
    pub fn expire_fallbacks(&mut self) -> usize {
        let now = self.now;
        let before = self.fallbacks.len();
        self.fallbacks.retain(|strip| !strip.expired(now));
        let closed = before - self.fallbacks.len();
        if closed > 0 {
            // A timeout puts the strip away; it says nothing about the meeting behind it.
            self.close_fallback_surface(false);
        }
        closed
    }

    /// Puts away the strip of a meeting that has now opened cleanly. Other strips stay.
    pub(crate) fn clear_fallback(&mut self, event_id: &str) {
        self.fallbacks
            .retain(|strip| strip.state.event_id.as_deref() != Some(event_id));
        self.close_fallback_surface(true);
    }

    fn close_fallback_surface(&mut self, back_to_alert: bool) {
        if self.fallbacks.is_empty() && self.surface == Surface::Fallback {
            // A deliberate close or dismissal returns to a meeting that is still due; a
            // timeout only puts the strip away.
            self.surface = if back_to_alert && !self.alert.is_empty() {
                Surface::Alert
            } else {
                Surface::Agenda
            };
            self.effect(Effect::Close(Surface::Fallback));
        }
    }

    /// The strip nearest the top of the stack, for a one-strip surface.
    pub fn fallback(&self) -> Option<&FallbackState> {
        self.fallbacks.last().map(|strip| &strip.state)
    }

    /// Shows the alert surface when a meeting needs attention.
    pub fn present_alert(&mut self) {
        self.refresh();
        if !self.alert.is_empty() {
            self.surface = Surface::Alert;
            self.effect(Effect::Show(Surface::Alert));
            self.effect(Effect::PlayAlertSound {
                urgent: self.settings.urgent_repeat_sound,
            });
        }
    }

    /// The action applied by the last dispatch.
    pub fn last_action(&self) -> Option<&Action> {
        self.last_action.as_ref()
    }

    /// Applies one intent, re-derives everything the engine owns, and returns the effects.
    pub fn dispatch(&mut self, action: Action) -> Vec<Effect> {
        // A held press belongs to one prompt, even when the next failure
        // names the same meeting, browser, profile and error.
        if let Action::RetryBrowserAt(instance)
        | Action::UseSystemBrowserAt(instance)
        | Action::CancelBrowserRetryAt(instance) = &action
            && self
                .browser_failure()
                .is_none_or(|f| f.instance != *instance)
        {
            return Vec::new();
        }
        if self.preview.is_alert() && !matches!(action, Action::ClosePreview) {
            return Vec::new();
        }
        if matches!(action, Action::PreviewAlert) {
            // Opening and closing between two polls must never replay a pending launch.
            self.effects.clear();
        }
        let start = self.effects.len();
        self.reduce(action.clone());
        self.refresh();
        self.last_action = Some(action);
        self.effects[start..].to_vec()
    }

    /// Drains all effects queued since the last poll.
    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    /// Sets the displayed clock, re-deriving when the minute changes.
    ///
    /// Returns true when anything a view paints changed.
    pub fn advance(&mut self, now: DateTime<Local>) -> bool {
        let minute_changed = now.minute() != self.now.minute()
            || now.hour() != self.now.hour()
            || now.date_naive() != self.now.date_naive();
        let second_changed = now.timestamp() != self.now.timestamp();
        let expanded = self.alert.compact_until.is_some_and(|at| now >= at);
        if expanded {
            self.alert.expand();
        }
        // A strip's lifetime ends at an exact wall-clock instant, which can fall inside a second.
        // The clock therefore moves and every strip's expiry is checked before the cheap
        // "nothing a view paints changed" exit; otherwise a timeout one millisecond away is only
        // seen on the next whole second, and a strip outlives its ten seconds.
        let countdown_changed = self
            .fallbacks
            .iter()
            .any(|strip| strip.seconds_left(self.now) != strip.seconds_left(now));
        let wake = self.derived.next_action_at;
        // A reminder fires at its scheduler wake, which can fall between minute boundaries.
        let wake_passed = wake.is_some_and(|wake| now.timestamp() >= wake);
        self.now = now;
        self.month.today = now.date_naive();
        let closed = self.expire_fallbacks();
        // The last choice counts down to the safety cutoff, even between minute ticks.
        let mut choices_changed = false;
        for reminder in &mut self.alert.reminders {
            let remaining = Self::safe_seconds(&reminder.event, now);
            if reminder.snoozes.last().map_or(0, |choice| choice.seconds) != remaining {
                reminder.snoozes = Self::snoozes_for(&reminder.event, now);
                choices_changed = true;
            }
        }
        if choices_changed {
            self.close_expired_choices();
        }
        if !second_changed
            && !minute_changed
            && closed == 0
            && !countdown_changed
            && !expanded
            && !choices_changed
        {
            return false;
        }
        if minute_changed || wake_passed {
            self.refresh();
        }
        // Strips expire on their own ten-second clock, independent of the alert pipeline.
        minute_changed
            || choices_changed
            || expanded
            || closed > 0
            || countdown_changed
            || self.surface == Surface::Fallback
            || (second_changed && self.orbit_active())
    }

    pub fn orbit_active(&self) -> bool {
        self.surface == Surface::Alert
            || !self.alert.is_empty()
            || (self.surface == Surface::Agenda && self.next_event().is_some())
    }

    /// Advances the clock to `now`. Returns true when the engine's view changed.
    pub fn tick(&mut self, now: DateTime<Local>) -> bool {
        if now == self.now {
            return false;
        }
        let before = self.derived.clone();
        let day_changed = self.month.today != now.date_naive();
        self.now = now;
        self.month.today = now.date_naive();
        self.refresh();
        day_changed
            || before.due != self.derived.due
            || before.agenda != self.derived.agenda
            || before.next != self.derived.next
    }

    fn effect(&mut self, effect: Effect) {
        if !self.effects.contains(&effect) || !matches!(effect, Effect::Log(_)) {
            self.effects.push(effect);
        }
    }

    fn save(&mut self) {
        self.effect(Effect::SaveSettings);
    }

    fn reduce(&mut self, action: Action) {
        match action {
            Action::Tick => {
                self.expire_fallbacks();
            }

            // ---- Agenda ----
            Action::OpenSettings => {
                self.surface = Surface::Settings;
                self.effect(Effect::Show(Surface::Settings));
            }
            Action::CloseSettings => {
                self.surface = Surface::Agenda;
                self.effect(Effect::Close(Surface::Settings));
            }
            Action::OpenNewEvent => {
                self.effect(Effect::OpenUrl {
                    url: "https://calendar.google.com/calendar/render?action=TEMPLATE".to_string(),
                    browser: self.settings.browser.browser,
                    profile: self.settings.browser.profile.clone(),
                });
            }
            Action::ToggleMonth => {
                self.month.expanded = !self.month.expanded;
            }
            Action::SelectAgendaDay(date) => {
                self.agenda_details = None;
                self.agenda_day = (date != self.month.today).then_some(date);
            }
            Action::ShowToday => {
                self.agenda_details = None;
                self.agenda_day = None;
            }
            Action::ShowPreviousMonth | Action::ShowNextMonth => {
                self.agenda_details = None;
                self.month.month = first_of_month(self.agenda_day.unwrap_or(self.month.today));
                self.month
                    .shift(if matches!(action, Action::ShowNextMonth) {
                        1
                    } else {
                        -1
                    });
                self.agenda_day =
                    (self.month.month != self.month.today).then_some(self.month.month);
            }
            Action::ToggleHealth => {
                self.health_expanded = !self.health_expanded;
            }
            Action::PerformHealth(action) => match action {
                HealthAction::Refresh => self.effect(Effect::Refresh),
                HealthAction::Reconnect => self.begin_connect(),
                HealthAction::OpenSettings => {
                    self.pane = SettingsPane::Calendars;
                    self.surface = Surface::Settings;
                    self.effect(Effect::Show(Surface::Settings));
                }
            },
            Action::CopyHealthSummary => {
                let summary = crate::diagnostics::report(self);
                self.effect(Effect::CopyToClipboard(summary));
            }
            Action::TogglePresentation(on) => {
                self.presentation_mode = on;
                self.effect(Effect::Log("presentationMode"));
            }
            Action::AlertAgain(event_id) => {
                let Some(event) = self.event(&event_id).cloned() else {
                    return;
                };
                if !self.can_alert_again(&event) {
                    return;
                }
                self.engine.clear_acknowledgement(&event);
                self.effect(Effect::SaveReminders);
                self.surface = Surface::Alert;
                self.effect(Effect::Show(Surface::Alert));
                self.effect(Effect::PlayAlertSound {
                    urgent: self.settings.urgent_repeat_sound,
                });
                self.effect(Effect::Schedule {
                    event_id: event.id,
                    seconds: 0,
                });
            }
            Action::OpenEvent(event_id) => {
                let Some(event) = self.event(&event_id).cloned() else {
                    return;
                };
                self.effect(Effect::OpenMeeting {
                    url: event.link().map(|link| link.url.clone()),
                    event_id: event.id.clone(),
                    intent: LaunchIntent::AgendaAt(Box::new(event)),
                    browser: self.settings.browser.browser,
                    profile: self.settings.browser.profile.clone(),
                    urgent: false,
                });
            }

            // ---- Alert ----
            Action::SelectNext(id) => self.next_focus = Some(id),
            Action::ToggleCompact => {
                if !self.alert.is_empty() && !self.alert.confirming_dismiss {
                    self.alert.compact = !self.alert.compact;
                    self.alert.compact_until =
                        self.alert.compact.then(|| self.now + Duration::seconds(90));
                }
            }
            Action::SelectAlert(index) => self.alert.select(index),
            Action::ToggleSnoozes => {
                let can = self
                    .alert
                    .selected_reminder()
                    .is_some_and(|r| self.can_snooze(r));
                if can {
                    self.alert.show_snoozes = !self.alert.show_snoozes;
                }
            }
            Action::Join => {
                let Some(reminder) = self.alert.selected_reminder().cloned() else {
                    return;
                };
                let browser = self.settings.browser.browser;
                let profile = self.settings.browser.profile.clone();
                self.effect(Effect::OpenMeeting {
                    intent: LaunchIntent::Join(Box::new(reminder.event.clone())),
                    url: reminder.event.link().map(|link| link.url.clone()),
                    event_id: reminder.event.id.clone(),
                    browser,
                    profile,
                    urgent: true,
                });
            }
            Action::Snooze(choice) => {
                let Some(reminder) = self.alert.selected_reminder().cloned() else {
                    return;
                };
                let requested = choice
                    .map(|c| c.seconds)
                    .unwrap_or(self.settings.default_snooze);
                let Some(seconds) = self.snooze_delay(&reminder, requested) else {
                    return;
                };
                let until = (self.now + Duration::seconds(seconds)).timestamp();
                self.engine.snooze(&reminder.event, until);
                self.alert.show_snoozes = false;
                self.effect(Effect::Schedule {
                    event_id: reminder.event.id.clone(),
                    seconds,
                });
                self.effect(Effect::SaveReminders);
            }
            Action::RequestDismiss => {
                if let Some(reminder) = self.alert.selected_reminder() {
                    self.alert.dismissal_target = Some(reminder.event.clone());
                    self.alert.confirming_dismiss = true;
                }
            }
            Action::CancelDismiss => {
                self.alert.confirming_dismiss = false;
                self.alert.dismissal_target = None;
            }
            Action::ConfirmDismiss => {
                let target = self.alert.dismissal_target.take();
                if !std::mem::take(&mut self.alert.confirming_dismiss) {
                    return;
                }
                let Some(reminder) = self.alert.selected_reminder().cloned() else {
                    return;
                };
                if !target.is_some_and(|captured| {
                    reminder.event.same_version(&captured)
                        && self
                            .events
                            .iter()
                            .any(|event| event.same_version(&captured))
                }) {
                    return;
                }
                self.engine.dismiss(&reminder.event);
                self.effect(Effect::Cancel {
                    event_id: reminder.event.id,
                });
                self.effect(Effect::SaveReminders);
            }
            Action::Mute => {
                let Some(reminder) = self.alert.selected_reminder().cloned() else {
                    return;
                };
                self.engine.mute(&reminder.event);
                self.effect(Effect::Mute {
                    event_id: reminder.event.id,
                });
                self.effect(Effect::SaveReminders);
            }
            Action::SnoozeAll => {
                // Reconciliation compares against this exact pre-action set.
                let visible = self.alert.reminders.clone();
                let default = self.settings.default_snooze;
                let mut snoozed = false;
                for reminder in visible {
                    let Some(seconds) = self.snooze_delay(&reminder, default) else {
                        continue;
                    };
                    let until = (self.now + Duration::seconds(seconds)).timestamp();
                    self.engine.snooze(&reminder.event, until);
                    self.effect(Effect::Schedule {
                        event_id: reminder.event.id,
                        seconds,
                    });
                    snoozed = true;
                }
                if snoozed {
                    self.effect(Effect::SaveReminders);
                }
                self.alert.show_snoozes = false;
            }

            // ---- Fallback ----
            // Every strip closes on its own: the alert list of a later meeting is untouched.
            Action::FallbackOpenAgain => {
                self.reduce(Action::FallbackOpenAgainAt(
                    self.fallbacks.len().saturating_sub(1),
                ));
            }
            Action::FallbackDismiss => {
                self.reduce(Action::FallbackDismissAt(
                    self.fallbacks.len().saturating_sub(1),
                ));
            }
            Action::FallbackClose => {
                self.reduce(Action::FallbackCloseAt(
                    self.fallbacks.len().saturating_sub(1),
                ));
            }
            Action::FallbackOpenAgainAt(index) => {
                let Some(strip) = self.fallbacks.get_mut(index) else {
                    return;
                };
                // Reopening restarts this strip's ten seconds.
                strip.reopen(self.now);
                let event_id = strip.state.event_id.clone();
                // The same browser that opened the meeting, not the setting as it is now.
                let launch = strip.launch.clone();
                let url = event_id
                    .as_deref()
                    .and_then(|id| self.event(id))
                    .and_then(|event| event.link().map(|link| link.url.clone()));
                if let Some(event_id) = event_id
                    && let Some(event) = self.event(&event_id).cloned()
                {
                    self.effect(Effect::OpenMeeting {
                        intent: LaunchIntent::Reopen(Box::new(event)),
                        url,
                        event_id,
                        browser: launch.browser,
                        profile: launch.profile,
                        urgent: true,
                    });
                }
            }
            Action::FallbackDismissAt(index) => {
                if index >= self.fallbacks.len() {
                    return;
                }
                let strip = self.fallbacks.remove(index);
                if let Some(event_id) = strip.state.event_id {
                    if let Some(event) = self.event(&event_id).cloned() {
                        // Dismiss this meeting only; other meetings keep their alerts.
                        self.engine.dismiss(&event);
                    }
                    self.effect(Effect::Cancel { event_id });
                    self.effect(Effect::SaveReminders);
                }
                self.close_fallback_surface(true);
            }
            Action::FallbackCloseAt(index) => {
                if index >= self.fallbacks.len() {
                    return;
                }
                self.fallbacks.remove(index);
                self.close_fallback_surface(true);
            }

            // ---- Settings ----
            Action::SelectPane(pane) => self.pane = pane,
            Action::SetLead(seconds) => {
                self.settings.default_lead = normalize_duration(seconds, LEAD_RANGE);
                self.save();
            }
            Action::SetSnooze(seconds) => {
                self.settings.default_snooze = normalize_duration(seconds, SNOOZE_RANGE);
                self.save();
            }
            Action::SetVisibilityKind(kind) => {
                self.warnings.agenda_coverage = AgendaCoverage::Unknown;
                self.settings.visibility.kind = kind;
                self.save();
                self.effect(Effect::Refresh);
            }
            Action::SetVisibilityHours(hours) => {
                self.warnings.agenda_coverage = AgendaCoverage::Unknown;
                self.settings.visibility.hours = hours.clamp(1, 12);
                self.save();
            }
            Action::SetVisibilityDays(days) => {
                self.warnings.agenda_coverage = AgendaCoverage::Unknown;
                self.settings.visibility.days = days.clamp(1, 7);
                self.save();
            }
            Action::SetShowEventTitles(on) => {
                self.settings.show_event_titles = on;
                if !on && let Some(failure) = &mut self.warnings.browser_failure {
                    failure.title = "Privater Termin".into();
                }
                self.save();
            }
            Action::SetSound(on) => {
                self.settings.sound_enabled = on;
                if on {
                    self.settings.sound_pulse = false;
                }
                if !on {
                    self.settings.urgent_repeat_sound = false;
                }
                self.save();
            }
            Action::SetUrgentRepeatSound(on) => {
                self.settings.urgent_repeat_sound = on && self.settings.sound_enabled;
                self.settings.sound_repeat_seconds = None;
                self.save();
            }
            Action::SetSoundPulse(pulse) => {
                self.settings.sound_enabled = true;
                self.settings.sound_pulse = pulse;
                self.save();
            }
            Action::SetSoundRepeatSeconds(seconds) => {
                if !self.settings.sound_enabled || !matches!(seconds, None | Some(15 | 30)) {
                    return;
                }
                self.settings.sound_repeat_seconds = seconds;
                self.settings.urgent_repeat_sound = true;
                self.save();
            }
            Action::OpenNotificationSettings => self.effect(Effect::OpenNotificationSettings),
            Action::SetAskOnBrowserFailure(ask) => {
                self.settings.ask_on_browser_failure = ask;
                self.save();
            }
            Action::CancelBrowserRetry | Action::CancelBrowserRetryAt(_) => {
                self.clear_browser_failure()
            }
            Action::RetryBrowser
            | Action::UseSystemBrowser
            | Action::RetryBrowserAt(_)
            | Action::UseSystemBrowserAt(_) => {
                let Some(failure) = self.browser_failure().cloned() else {
                    return;
                };
                let launch = if matches!(
                    action,
                    Action::UseSystemBrowser | Action::UseSystemBrowserAt(_)
                ) {
                    BrowserSelection::default()
                } else {
                    failure.launch
                };
                self.clear_browser_failure();
                self.effect(Effect::OpenMeeting {
                    intent: failure.intent,
                    event_id: failure.event_id,
                    url: failure.event.link().map(|link| link.url.clone()),
                    browser: launch.browser,
                    profile: launch.profile,
                    urgent: false,
                });
            }
            Action::SetPresentationDefault(on) => {
                self.settings.presentation_default = on;
                self.save();
            }
            Action::SetLaunchAtLogin(on) => {
                self.settings.launch_at_login = on;
                self.effect(Effect::SetLaunchAtLogin(on));
                self.save();
            }
            Action::SetWakeGrace(on) => {
                self.settings.wake_grace = on;
                self.save();
            }
            Action::SetBrowser(browser) => {
                self.settings.browser.browser = browser;
                if !browser.supports_profiles() {
                    self.settings.browser.profile = None;
                }
                self.save();
            }
            Action::SetBrowserProfile(profile) => {
                self.settings.browser.profile = profile;
                self.save();
            }
            Action::SetGoogleClientId(id) => {
                let next = id.trim().to_string();
                if self.scoped_routes() {
                    // The saved list owns the configuration. This field is an add-only entry,
                    // so it can add a client but never edit or clear one.
                    if next.is_empty() {
                        return;
                    }
                    let known = self
                        .settings
                        .google_client_ids
                        .iter()
                        .any(|saved| saved == &next);
                    if !known {
                        self.settings.google_client_ids.push(next.clone());
                        self.recompute_client_configuration();
                        self.edit.client_revision = self.edit.client_revision.wrapping_add(1);
                    }
                    if self.settings.google_client_id != next {
                        // Compatibility signal for the legacy single-client plumbing: it names
                        // the client the session is configuring, and it never creates one.
                        self.settings.google_client_id = next;
                        self.warnings.oauth_import = None;
                    }
                    self.save();
                    return;
                }
                if self.settings.google_client_id != next {
                    self.warnings.agenda_coverage = AgendaCoverage::Unknown;
                    // Every real change, clearing included, invalidates a pending import and
                    // the feedback that described the previous id. Wrapping keeps the counter
                    // total, so a snapshot can never match a later value.
                    self.edit.client_revision = self.edit.client_revision.wrapping_add(1);
                    self.warnings.oauth_import = None;
                }
                self.settings.google_client_id = next;
                // No client configuration is bundled: the id is the only source of one.
                self.settings.has_client_configuration = !self.settings.google_client_id.is_empty();
                // The field holds exactly what was applied, so the next refresh leaves it be.
                self.edit.google_client_id = TextEdit::new(self.settings.google_client_id.clone());
                self.edit.google_client_id_seeded = Some(self.settings.google_client_id.clone());
                self.save();
            }
            Action::AddGoogleClient(value) => {
                let next = value.trim().to_string();
                if next.is_empty() {
                    // A blank field is inert: it adds nothing and saves nothing.
                    return;
                }
                let migrated = self.migrate_legacy_client();
                if self
                    .settings
                    .google_client_ids
                    .iter()
                    .any(|saved| saved == &next)
                {
                    // A duplicate keeps the existing client and its session configuration.
                    if migrated {
                        self.save();
                    }
                    return;
                }
                self.settings.google_client_ids.push(next);
                self.recompute_client_configuration();
                self.edit.client_revision = self.edit.client_revision.wrapping_add(1);
                self.warnings.oauth_import = None;
                self.save();
            }
            Action::ImportGoogleClientJson => {
                // The picker is a session dialog; the reducer only asks for it.
                self.effect(Effect::ImportDesktopJson);
                self.edit
                    .client_commands
                    .push(ClientCommand::Import { target: None });
            }
            Action::ReimportGoogleClientJson { client, instance } => {
                let Some(row) = self.client_row(&client, instance) else {
                    return;
                };
                if row.connecting || row.importing {
                    return;
                }
                self.edit.client_commands.push(ClientCommand::Import {
                    target: Some((client, instance)),
                });
            }
            Action::AddAccountForClient { client, instance } => {
                self.begin_client_connect(&client, instance, None);
            }
            Action::ReconnectClientAccount {
                client,
                instance,
                account,
            } => {
                // A reconnect names its expected account, and only its own client may answer.
                if self.account(&account).is_none()
                    || self.account_client_id(&account) != Some(client.as_str())
                {
                    return;
                }
                self.begin_client_connect(&client, instance, Some(account));
            }
            Action::CancelClientConnect {
                client,
                instance,
                attempt,
            } => {
                let pending = self
                    .client_row(&client, instance)
                    .is_some_and(|row| row.connecting && row.attempt == Some(attempt));
                if !pending {
                    return;
                }
                // The cancel is an intent, not an outcome: the row keeps its connecting state
                // until the session reports that the attempt ended, and its key is spent so a
                // held press cannot cancel a later attempt.
                if let Some(row) = self.client_row_mut(&client, instance) {
                    row.attempt = None;
                }
                self.edit.client_commands.push(ClientCommand::Cancel {
                    client,
                    instance,
                    attempt,
                });
            }
            Action::RemoveClientAccount {
                client,
                instance,
                account,
            } => {
                if self.account(&account).is_none()
                    || self.client_row(&client, instance).is_none()
                    || self.account_client_id(&account) != Some(client.as_str())
                {
                    return;
                }
                // The confirmation captures this exact owner; the commit rechecks it.
                self.close_confirmations();
                self.pending_removal = Some(account);
                self.edit.pending_removal_client = Some((client, instance));
            }
            Action::RemoveGoogleClient { client, instance } => {
                if !self.client_accepts_removal(&client, instance) {
                    return;
                }
                self.close_confirmations();
                self.edit.pending_client_removal = Some((client, instance));
            }
            Action::ConfirmRemoveGoogleClient { client, instance } => {
                let pending = self.edit.pending_client_removal.clone();
                if pending.as_ref() != Some(&(client.clone(), instance)) {
                    // A held confirmation never moves to another client.
                    return;
                }
                self.edit.pending_client_removal = None;
                if !self.client_accepts_removal(&client, instance) {
                    return;
                }
                self.settings
                    .google_client_ids
                    .retain(|saved| saved != &client);
                if !self.settings.pending_secret_deletions.contains(&client) {
                    self.settings.pending_secret_deletions.push(client.clone());
                }
                self.edit.google_clients.retain(|row| row.id != client);
                self.edit
                    .client_commands
                    .retain(|command| command.client() != Some(client.as_str()));
                if self.settings.google_client_id.trim() == client {
                    self.settings.google_client_id.clear();
                }
                // The original owner keeps its namespace: a later client never inherits it.
                self.recompute_client_configuration();
                self.edit.client_revision = self.edit.client_revision.wrapping_add(1);
                self.save();
            }
            Action::CancelRemoveGoogleClient => {
                self.edit.pending_client_removal = None;
            }
            Action::SetCalendarSelected { calendar, selected } => {
                let Some(entry) = self.calendar_mut_for(&calendar) else {
                    return;
                };
                entry.selected = selected;
                self.warnings.agenda_coverage = AgendaCoverage::Unknown;
                self.save();
                self.effect(Effect::Refresh);
            }
            Action::SetCalendarDisplay { calendar, mode } => {
                let Some(entry) = self.calendar_mut_for(&calendar) else {
                    return;
                };
                entry.selected = mode != DisplayMode::Off;
                if mode != DisplayMode::Off {
                    entry.alert_enabled = mode == DisplayMode::AlertsAndAgenda;
                }
                self.warnings.agenda_coverage = AgendaCoverage::Unknown;
                self.save();
                self.effect(Effect::Refresh);
            }
            Action::SetCalendarLeadOverride { calendar, seconds } => {
                let Some(entry) = self.calendar_mut_for(&calendar) else {
                    return;
                };
                entry.lead_override = seconds.map(|s| normalize_duration(s, LEAD_RANGE));
                self.save();
            }
            Action::SetCalendarIncludeAllDay { calendar, include } => {
                let Some(entry) = self.calendar_mut_for(&calendar) else {
                    return;
                };
                entry.options.include_all_day = include;
                self.save();
                self.effect(Effect::Refresh);
            }
            Action::SetCalendarEventType {
                calendar,
                kind,
                included,
            } => {
                let Some(entry) = self.calendar_mut_for(&calendar) else {
                    return;
                };
                toggle(&mut entry.options.event_types, kind, included);
                self.save();
                self.effect(Effect::Refresh);
            }
            Action::SetCalendarRsvp {
                calendar,
                rsvp,
                included,
            } => {
                let Some(entry) = self.calendar_mut_for(&calendar) else {
                    return;
                };
                toggle(&mut entry.options.rsvp, rsvp, included);
                self.save();
                self.effect(Effect::Refresh);
            }
            Action::SetCalendarBusy {
                calendar,
                busy,
                included,
            } => {
                let Some(entry) = self.calendar_mut_for(&calendar) else {
                    return;
                };
                toggle(&mut entry.options.busy, busy, included);
                self.save();
                self.effect(Effect::Refresh);
            }
            Action::SetAccountEnabled { account, enabled } => {
                if let Some(entry) = self.accounts.iter_mut().find(|a| a.id == account) {
                    entry.enabled = enabled;
                    self.diagnostics.retain_accounts(&self.accounts);
                    self.warnings.agenda_coverage = AgendaCoverage::Unknown;
                }
                self.save();
                self.effect(Effect::Refresh);
            }
            Action::BeginAccountNickname(account) => {
                let current = self
                    .settings
                    .account_nickname(&account)
                    .unwrap_or_default()
                    .to_string();
                self.edit.account_nickname = TextEdit::new(current);
                self.edit.nickname_target = Some(account);
            }
            Action::BeginCalendarAlias(selector) => {
                let Some(calendar) = self.calendar_by_selector(&selector) else {
                    return;
                };
                // The editor targets the account scope, so the alias lands on exactly the
                // calendar the row belongs to, even when another account shares its raw id.
                let scope = self.calendar_scope(calendar);
                let current = self
                    .calendar_alias_for(calendar)
                    .unwrap_or_default()
                    .to_string();
                self.edit.calendar_alias = TextEdit::new(current);
                self.edit.alias_target = Some(scope);
            }
            Action::CommitNickname(value) => {
                if let Some(account) = self.edit.nickname_target.clone() {
                    set_pair(&mut self.settings.account_nicknames, &account, &value);
                    self.save();
                }
            }
            Action::CommitCalendarAlias(value) => {
                // The target is an account scope, never a raw id: a copy of the same calendar
                // in another account keeps its own name.
                if let Some(calendar) = self.edit.alias_target.clone() {
                    set_pair(&mut self.settings.calendar_aliases, &calendar, &value);
                    self.save();
                }
            }
            Action::ClearNickname => {
                if let Some(account) = self.edit.nickname_target.clone() {
                    set_pair(&mut self.settings.account_nicknames, &account, "");
                    self.edit.account_nickname = TextEdit::default();
                    self.save();
                }
            }
            Action::ClearCalendarAlias => {
                if let Some(calendar) = self.edit.alias_target.clone() {
                    set_pair(&mut self.settings.calendar_aliases, &calendar, "");
                    self.edit.calendar_alias = TextEdit::default();
                    self.save();
                }
            }
            Action::AddAccount | Action::ReconnectGoogle => {
                // A migrated state has no global attempt: the legacy control may only start a
                // sign-in on the original owner, when that owner is evident.
                if self.scoped_routes() {
                    if let Some((client, instance)) = self.legacy_owner_target() {
                        self.begin_client_connect(&client, instance, None);
                    }
                    return;
                }
                self.begin_connect()
            }
            Action::ReconnectAccount(account) => {
                if self.scoped_routes() {
                    // Only an explicitly bound account has a target after migration.
                    let Some(client) = self.account_client_id(&account).map(str::to_string) else {
                        return;
                    };
                    let Some(instance) = self.client_row_instance(&client) else {
                        return;
                    };
                    self.begin_client_connect(&client, instance, Some(account));
                    return;
                }
                if self.warnings.connecting || self.account(&account).is_none() {
                    return;
                }
                self.warnings.connecting = true;
                self.effect(Effect::ReconnectAccount(account));
            }
            Action::CancelConnect => {
                // A cancel is an intent, not an outcome: the flag stays until the session
                // reports that the attempt ended, so the control never claims success.
                if !self.scoped_routes() && self.warnings.connecting {
                    self.effect(Effect::CancelConnect);
                }
            }
            Action::ImportDesktopJson => {
                if self.scoped_routes() {
                    // A migrated session has no global picker: the request names the original
                    // owner, or no client at all as the way to configure the first one.
                    let target = self.legacy_owner_target();
                    self.edit
                        .client_commands
                        .push(ClientCommand::Import { target });
                    return;
                }
                self.effect(Effect::ImportDesktopJson);
            }
            Action::RemoveAccount(account) => {
                if self.account(&account).is_none() {
                    return;
                }
                if let Some(client) = self.account_client_id(&account).map(str::to_string) {
                    // An explicit binding is the only ownership evidence a legacy action may
                    // use. Without it a migrated state has no target at all.
                    let Some(instance) = self.client_row_instance(&client) else {
                        return;
                    };
                    if self.client_row(&client, instance).is_none() {
                        return;
                    }
                    self.close_confirmations();
                    self.pending_removal = Some(account);
                    self.edit.pending_removal_client = Some((client, instance));
                } else if !self.scoped_routes() {
                    self.close_confirmations();
                    self.pending_removal = Some(account);
                }
            }
            Action::CancelRemoveAccount => {
                self.pending_removal = None;
                self.edit.pending_removal_client = None;
            }
            Action::ConfirmRemoveAccount => {
                let Some(account) = self.pending_removal.take() else {
                    return;
                };
                let captured = self.edit.pending_removal_client.take();
                if self.account(&account).is_none() {
                    return;
                }
                if let Some((client, instance)) = captured {
                    // Recheck the captured owner: a replaced row or a moved binding voids the
                    // confirmation instead of removing through another client.
                    if self.client_row(&client, instance).is_none()
                        || self.account_client_id(&account) != Some(client.as_str())
                    {
                        return;
                    }
                    self.edit.client_commands.push(ClientCommand::Remove {
                        client,
                        instance,
                        account: account.clone(),
                    });
                }
                // Confirmation sends the request. Nothing is removed here: the session owns
                // the provider call and publishes the inventory only after success.
                self.effect(Effect::RemoveAccount(account));
            }
            Action::RestoreDefaults => {
                let accounts = self.accounts.clone();
                let calendars = self.calendars.clone();
                let profiles = self.settings.profiles.clone();
                let google_client_id = self.settings.google_client_id.clone();
                let google_client_ids = self.settings.google_client_ids.clone();
                self.settings = Settings {
                    profiles,
                    // The client ids are the only source of a configuration: defaults keep
                    // them, and the flag can never outlive the ids it describes.
                    has_client_configuration: !google_client_id.trim().is_empty()
                        || !google_client_ids.is_empty(),
                    google_client_id,
                    google_client_ids,
                    google_account_clients: self.settings.google_account_clients.clone(),
                    legacy_google_client: self.settings.legacy_google_client.clone(),
                    google_clients_migrated: self.settings.google_clients_migrated,
                    // Secrets still waiting to leave the Keychain are work, not a preference.
                    pending_secret_deletions: self.settings.pending_secret_deletions.clone(),
                    staged_secret_imports: self.settings.staged_secret_imports.clone(),
                    ..Settings::default()
                };
                self.accounts = accounts;
                for calendar in &mut self.calendars {
                    calendar.selected = true;
                    calendar.alert_enabled = true;
                    calendar.lead_override = None;
                    calendar.options = CalendarOptions::default();
                }
                let _ = calendars;
                self.save();
                self.effect(Effect::Refresh);
            }
            Action::RetryPersistence => {
                self.warnings.persistence = false;
                self.effect(Effect::SaveSettings);
            }
            Action::PreviewAlert => {
                // Swift shows the preview as a sheet inside Settings; the window stays put.
                self.preview = Preview::Alert;
                self.effect(Effect::Log("alertPreview"));
            }
            Action::ClosePreview => {
                self.preview = Preview::Off;
            }
        }
    }

    fn safe_seconds(event: &Event, now: DateTime<Local>) -> i64 {
        ((event.start - now).num_seconds() - 10).max(0)
    }

    fn snoozes_for(event: &Event, now: DateTime<Local>) -> Vec<SnoozeChoice> {
        let remaining = Self::safe_seconds(event, now);
        if remaining == 0 {
            return Vec::new();
        }
        let mut choices: Vec<SnoozeChoice> = [30_i64, 60, 120, 300]
            .into_iter()
            // The final "until" choice already owns the exact cutoff and its button key.
            .filter(|seconds| *seconds < remaining)
            .map(|seconds| SnoozeChoice {
                label: short_label(seconds),
                seconds,
            })
            .collect();
        choices.push(SnoozeChoice {
            label: "Until 10s before".to_string(),
            seconds: remaining,
        });
        choices
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            surface: Surface::Agenda,
            now: Local::now(),
            dark: true,
            settings: Settings::default(),
            accounts: Vec::new(),
            calendars: Vec::new(),
            events: Vec::new(),
            engine: crate::engine_adapter::EngineAdapter::new(),
            derived: crate::engine_adapter::Derived::default(),
            month: MonthView::default(),
            agenda_day: None,
            agenda_details: None,
            next_focus: None,
            health: Health::default(),
            diagnostics: Default::default(),
            warnings: Warnings::default(),
            notification: NotificationRoute::default(),
            presentation_mode: false,
            health_expanded: false,
            alert: AlertState::default(),
            fallbacks: Vec::new(),
            strip_sequence: 0,
            pane: SettingsPane::Calendars,
            preview: Preview::Off,
            migration: None,
            pending_removal: None,
            edit: EditBuffers::default(),
            effects: Vec::new(),
            last_action: None,
        }
    }
}

/// "Google-Client 1": the saved order names the rows, so a removal renumbers without a gap.
fn client_label(index: usize) -> String {
    format!("Google-Client {}", index + 1)
}

/// "30s", "1m", "2m", "5m": the short labels Swift uses for snooze choices.
fn short_label(seconds: i64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds % 60 == 0 {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

fn toggle<T: PartialEq>(list: &mut Vec<T>, item: T, included: bool) {
    if included {
        if !list.contains(&item) {
            list.push(item);
        }
    } else {
        list.retain(|entry| *entry != item);
    }
}

fn set_pair(pairs: &mut Vec<(String, String)>, key: &str, value: &str) {
    let value = value.trim().to_string();
    match pairs.iter_mut().find(|(id, _)| id == key) {
        Some(entry) => entry.1 = value,
        None => pairs.push((key.to_string(), value)),
    }
    pairs.retain(|(_, value)| !value.is_empty());
}

fn normalize_duration(seconds: i64, range: (i64, i64)) -> i64 {
    let clamped = seconds.clamp(range.0, range.1);
    (clamped as f64 / DURATION_STEP as f64).round() as i64 * DURATION_STEP
}

#[cfg(test)]
fn start_of_day(date: NaiveDate) -> DateTime<Local> {
    date.and_hms_opt(0, 0, 0)
        .and_then(|naive| naive.and_local_timezone(Local).single())
        .unwrap_or_else(Local::now)
}

fn first_of_month(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date)
}

fn days_in_month(first: NaiveDate) -> u32 {
    let next = if first.month() == 12 {
        NaiveDate::from_ymd_opt(first.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(first.year(), first.month() + 1, 1)
    };
    next.map(|next| next.signed_duration_since(first).num_days() as u32)
        .unwrap_or(30)
}

fn monday_first_index(first: NaiveDate) -> usize {
    first.weekday().num_days_from_monday() as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        crate::demo::state()
    }

    #[test]
    fn a_cached_launch_survives_refresh_only_for_unchanged_material() {
        for retry in [false, true] {
            for change in ["none", "room", "link", "start", "end", "title", "origin"] {
                let mut s = state();
                let mut captured = s.alert.selected_reminder().unwrap().event.clone();
                captured.from_cache = true;
                let live = s.events.iter_mut().find(|e| e.id == captured.id).unwrap();
                live.from_cache = false;
                match change {
                    "room" => live.room = Some("Another room".into()),
                    "link" => live.links[0].url = "https://meet.google.com/zzz-yyyy-xxx".into(),
                    "start" => live.start -= Duration::seconds(1),
                    "end" => live.end += Duration::minutes(3),
                    "title" => live.title.push_str(" revised"),
                    "origin" => live.original_start = Some(0),
                    _ => {}
                }
                s.refresh();
                let id = captured.id.clone();
                let intent = if retry {
                    LaunchIntent::Reopen(Box::new(captured))
                } else {
                    LaunchIntent::Join(Box::new(captured))
                };
                assert_eq!(s.accept_launch(&intent), change == "none", "{change}");
                assert_eq!(s.derived.due.contains(&id), change != "none", "{change}");
            }
        }
    }

    #[test]
    fn a_late_browser_result_cannot_acknowledge_a_replacement_or_an_overlap() {
        for retry in [false, true] {
            let mut s = state();
            let selected = s.alert.selected_reminder().unwrap().event.clone();
            let intent = if retry {
                LaunchIntent::Reopen(Box::new(selected.clone()))
            } else {
                LaunchIntent::Join(Box::new(selected.clone()))
            };
            let mut changed = s.clone();
            changed
                .events
                .iter_mut()
                .find(|e| e.id == selected.id)
                .unwrap()
                .title
                .push_str(" changed");
            changed.refresh();
            changed.take_effects();
            let before = changed.derived.due.clone();
            assert!(!changed.accept_launch(&intent));
            assert_eq!(changed.derived.due, before);
            assert!(changed.take_effects().is_empty());

            s.dispatch(Action::SelectAlert(1));
            s.take_effects();
            let mut expected = s.derived.due.clone();
            expected.retain(|id| id != &selected.id);
            assert!(!expected.is_empty());
            assert!(s.accept_launch(&intent));
            assert!(!s.accept_launch(&intent));
            assert_eq!(s.derived.due, expected);
            assert_eq!(s.take_effects(), vec![Effect::SaveReminders]);
        }
    }

    #[test]
    fn a_launch_request_never_acknowledges_or_persists_before_acceptance() {
        for missing_link in [false, true] {
            for entry in ["alert", "agenda", "reopen", "indexed-reopen"] {
                let mut s = state();
                let target = s.alert.selected_reminder().unwrap().event.id.clone();
                if missing_link {
                    s.events
                        .iter_mut()
                        .find(|e| e.id == target)
                        .unwrap()
                        .links
                        .clear();
                    s.refresh();
                }
                let action = match entry {
                    "alert" => Action::Join,
                    "agenda" => Action::OpenEvent(target.clone()),
                    _ => {
                        s.show_fallback(FallbackState {
                            event_id: Some(target.clone()),
                            opened_in: "Synthetic browser".into(),
                            warning: None,
                            error: None,
                        });
                        if entry == "reopen" {
                            Action::FallbackOpenAgain
                        } else {
                            Action::FallbackOpenAgainAt(0)
                        }
                    }
                };
                s.take_effects();
                let before = s.derived.due.clone();
                assert!(before.len() >= 2 && before.contains(&target));
                let effects = s.dispatch(action);
                assert!(
                    !effects.iter().any(|e| matches!(
                        e,
                        Effect::SaveReminders | Effect::Cancel { .. } | Effect::Mute { .. }
                    )),
                    "{entry}: pending launch must not write reminder decisions: {effects:?}"
                );
                if !missing_link {
                    assert!(effects.iter().any(
                        |e| matches!(e, Effect::OpenMeeting { event_id, .. } if event_id == &target)
                    ));
                }
                s.refresh();
                assert_eq!(
                    s.derived.due, before,
                    "{entry}: pending launch changed alerts"
                );
                assert!(s.fallbacks.len() <= 1);
            }
        }
    }

    #[test]
    fn only_a_mute_survives_retitle_after_a_deliberate_action() {
        for action in [
            Action::Mute,
            Action::ConfirmDismiss,
            Action::FallbackDismiss,
        ] {
            let mut s = state();
            let target = s.alert.selected_reminder().unwrap().event.id.clone();
            let before = s.derived.due.clone();
            match action {
                Action::ConfirmDismiss => {
                    s.dispatch(Action::RequestDismiss);
                }
                Action::FallbackDismiss => s.show_fallback(FallbackState {
                    event_id: Some(target.clone()),
                    opened_in: "Synthetic browser".into(),
                    warning: None,
                    error: None,
                }),
                _ => {}
            }
            s.dispatch(action.clone());
            assert!(!s.derived.due.contains(&target));
            s.events
                .iter_mut()
                .find(|e| e.id == target)
                .unwrap()
                .title
                .push_str(" updated");
            s.refresh();
            assert_eq!(
                s.derived.due.contains(&target),
                action != Action::Mute,
                "{action:?}"
            );
            for other in before.iter().filter(|id| **id != target) {
                assert!(
                    s.derived.due.contains(other),
                    "{action:?} suppressed an overlap"
                );
            }
        }
    }

    #[test]
    fn new_state_starts_disconnected_without_fixtures() {
        let s = State::new();
        assert!(s.accounts.is_empty() && s.calendars.is_empty() && s.events.is_empty());
        assert!(s.alert.is_empty() && s.effects.is_empty());
        assert_eq!(s.health.level, HealthLevel::Unavailable);
        assert!(s.health.actions.contains(&HealthAction::OpenSettings));
    }

    #[test]
    fn copying_diagnostics_never_forwards_free_form_health_text() {
        let mut state = State::default();
        state.health.title = "private@example.invalid".into();
        state.health.coverage = "https://example.invalid/private".into();
        state.health.schedule = "private meeting".into();
        let effects = state.dispatch(Action::CopyHealthSummary);
        assert!(effects.iter().any(|effect| matches!(effect,
            Effect::CopyToClipboard(text) if !text.contains("private") && !text.is_empty()
        )));
    }

    #[test]
    fn dispatch_preserves_pending_work_until_the_next_poll() {
        let mut s = state();
        let first = s.dispatch(Action::SetLaunchAtLogin(true));
        let second = s.dispatch(Action::OpenSettings);
        assert!(first.contains(&Effect::SaveSettings));
        assert_eq!(second, vec![Effect::Show(Surface::Settings)]);
        assert_eq!(s.take_effects(), [first, second].concat());
        assert!(s.take_effects().is_empty());
    }

    #[test]
    fn preview_accepts_only_exit_and_cannot_queue_work_for_after_close() {
        let mut s = state();
        s.dispatch(Action::PreviewAlert);
        s.take_effects();
        let original = s.settings.launch_at_login;
        for action in [
            Action::SetLaunchAtLogin(!original),
            Action::ReconnectGoogle,
            Action::RetryPersistence,
            Action::CopyHealthSummary,
            Action::OpenNewEvent,
            Action::RestoreDefaults,
            Action::Join,
        ] {
            assert!(s.dispatch(action.clone()).is_empty(), "{action:?}");
        }
        s.dispatch(Action::ClosePreview);
        assert_eq!(s.settings.launch_at_login, original);
        assert!(s.take_effects().is_empty());
    }

    #[test]
    fn opening_settings_shows_the_settings_surface() {
        let mut s = state();
        let effects = s.dispatch(Action::OpenSettings);
        assert_eq!(s.surface, Surface::Settings);
        assert_eq!(effects, vec![Effect::Show(Surface::Settings)]);
    }

    #[test]
    fn snoozing_removes_one_meeting_and_schedules_it() {
        let mut s = state();
        let count = s.alert.count();
        assert!(count > 0, "the demo opens with an alert");
        assert!(s.can_snooze(s.alert.selected_reminder().unwrap()));
        let effects = s.dispatch(Action::Snooze(None));
        assert_eq!(s.alert.count(), count - 1);
        assert!(effects.iter().any(|e| matches!(e, Effect::Schedule { seconds, .. } if *seconds == s.settings.default_snooze)));
    }

    #[test]
    fn dismissing_the_last_meeting_closes_the_alert() {
        let mut s = state();
        while s.alert.count() > 1 {
            s.dispatch(Action::RequestDismiss);
            s.dispatch(Action::ConfirmDismiss);
        }
        s.dispatch(Action::RequestDismiss);
        let effects = s.dispatch(Action::ConfirmDismiss);
        assert!(s.alert.is_empty());
        assert!(effects.contains(&Effect::Close(Surface::Alert)));
        assert_eq!(s.surface, Surface::Agenda);
    }

    #[test]
    fn lead_time_normalizes_to_the_step_and_range() {
        let mut s = state();
        s.dispatch(Action::SetLead(7));
        assert_eq!(s.settings.default_lead, 30);
        s.dispatch(Action::SetLead(5000));
        assert_eq!(s.settings.default_lead, 900);
        s.dispatch(Action::SetLead(74));
        assert_eq!(s.settings.default_lead, 60);
    }

    #[test]
    fn a_profile_is_dropped_when_the_browser_cannot_use_one() {
        let mut s = state();
        s.dispatch(Action::SetBrowser(BrowserKind::Chrome));
        s.dispatch(Action::SetBrowserProfile(Some("p1".to_string())));
        assert_eq!(s.settings.browser.profile.as_deref(), Some("p1"));
        s.dispatch(Action::SetBrowser(BrowserKind::Safari));
        assert_eq!(s.settings.browser.profile, None);
    }

    #[test]
    fn urgent_sound_needs_the_sound_switch() {
        let mut s = state();
        s.dispatch(Action::SetUrgentRepeatSound(true));
        assert!(!s.settings.urgent_repeat_sound);
        s.dispatch(Action::SetSound(true));
        s.dispatch(Action::SetUrgentRepeatSound(true));
        assert!(s.settings.urgent_repeat_sound);
        s.dispatch(Action::SetSound(false));
        assert!(!s.settings.urgent_repeat_sound);
    }

    #[test]
    fn agenda_hides_a_calendar_that_is_switched_off() {
        let mut s = state();
        let calendar = s.calendars[0].id.clone();
        let before = s.agenda().len();
        s.dispatch(Action::SetCalendarSelected {
            calendar,
            selected: false,
        });
        assert!(s.agenda().len() < before);
    }

    #[test]
    fn an_alias_renames_the_calendar_in_the_agenda() {
        let mut s = state();
        let event = s.agenda()[0].clone();
        let calendar = event.calendar_id.clone();
        s.dispatch(Action::BeginCalendarAlias(calendar));
        s.dispatch(Action::CommitCalendarAlias("Focus".to_string()));
        assert_eq!(s.calendar_name(&event), "Focus");
    }

    #[test]
    fn removing_an_account_removes_its_calendars_and_events() {
        let mut s = state();
        let account = s.accounts[0].id.clone();
        s.dispatch(Action::RemoveAccount(account.clone()));
        let effects = s.dispatch(Action::ConfirmRemoveAccount);
        assert_eq!(effects, vec![Effect::RemoveAccount(account.clone())]);
        assert!(
            s.pending_removal.is_none(),
            "the dialog closes when the request is sent"
        );
        assert!(s.account(&account).is_some(), "no optimistic removal");
        assert!(s.calendars.iter().any(|c| c.account_id == account));
        assert!(s.events.iter().any(|e| e.account_id == account));

        // The session publishes the provider's inventory only after a confirmed success.
        let keep: Vec<Account> = s
            .accounts
            .iter()
            .filter(|candidate| candidate.id != account)
            .cloned()
            .collect();
        s.publish_accounts(keep);
        assert!(s.account(&account).is_none());
        assert!(s.calendars.iter().all(|c| c.account_id != account));
        assert!(s.events.iter().all(|e| e.account_id != account));
        let published = s.take_effects();
        assert!(published.contains(&Effect::SaveSettings));
        assert!(published.contains(&Effect::Refresh));
    }

    #[test]
    fn one_connect_attempt_at_a_time_and_cancel_is_only_an_intent() {
        let mut s = State::default();
        s.settings.has_client_configuration = true;
        s.take_effects();
        assert_eq!(
            s.dispatch(Action::AddAccount),
            vec![Effect::Reconnect],
            "adding an account is the generic connect"
        );
        assert!(s.warnings.connecting, "progress is visible while it runs");
        assert!(
            s.dispatch(Action::AddAccount).is_empty(),
            "one attempt at a time"
        );
        assert!(
            s.dispatch(Action::ReconnectAccount("a".to_string()))
                .is_empty(),
            "one attempt at a time"
        );
        assert_eq!(
            s.dispatch(Action::CancelConnect),
            vec![Effect::CancelConnect]
        );
        assert!(
            s.warnings.connecting,
            "a cancel is an intent; the session reports the outcome"
        );
        s.connect_finished();
        assert!(!s.warnings.connecting);
        assert!(
            s.dispatch(Action::CancelConnect).is_empty(),
            "nothing in flight, nothing to cancel"
        );
    }

    #[test]
    fn a_per_account_reconnect_names_its_account_and_ignores_unknown_ones() {
        // The legacy single-client surface: the global attempt carries the account.
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.settings.google_client_id = "original".into();
        s.settings.has_client_configuration = true;
        s.take_effects();
        assert!(
            s.dispatch(Action::ReconnectAccount("missing".to_string()))
                .is_empty()
        );
        assert!(!s.warnings.connecting);
        assert_eq!(
            s.dispatch(Action::ReconnectAccount("a".to_string())),
            vec![Effect::ReconnectAccount("a".to_string())]
        );
        assert!(s.warnings.connecting);
    }

    #[test]
    fn a_connect_without_configuration_never_starts() {
        let mut s = State::default();
        assert!(s.dispatch(Action::AddAccount).is_empty());
        assert!(!s.warnings.connecting);
        assert!(
            s.dispatch(Action::PerformHealth(HealthAction::Reconnect))
                .is_empty()
        );
        assert!(!s.warnings.connecting);
    }

    #[test]
    fn account_removal_retires_only_its_fallback_and_notification_targets() {
        let mut s = state();
        let gone = s.events[0].clone();
        let kept = s
            .events
            .iter()
            .find(|e| e.account_id != gone.account_id)
            .unwrap()
            .clone();
        for id in [&kept.id, &gone.id] {
            s.show_fallback(FallbackState {
                event_id: Some(id.clone()),
                ..Default::default()
            });
        }
        s.notification.selected = Some(gone.id.clone());
        s.notification.request = Some(gone.id.clone());
        s.notification.alternate = Some(kept.id.clone());
        s.publish_accounts(
            s.accounts
                .iter()
                .filter(|a| a.id != gone.account_id)
                .cloned()
                .collect(),
        );
        assert_eq!(s.fallbacks.len(), 1);
        assert_eq!(s.fallback().unwrap().event_id.as_ref(), Some(&kept.id));
        assert!(s.notification.selected.is_none() && s.notification.request.is_none());
        assert_eq!(s.notification.alternate, Some(kept.id));
    }

    #[test]
    fn a_published_inventory_does_not_end_an_independent_attempt() {
        let mut s = state();
        let client = s.google_clients().remove(0);
        s.dispatch(Action::AddAccountForClient {
            client: client.id.clone(),
            instance: client.instance,
        });
        assert!(s.google_clients()[0].connecting);
        let accounts = s.accounts.clone();
        s.take_effects();
        s.publish_accounts(accounts);
        assert!(
            s.google_clients()[0].connecting,
            "an inventory publish ends no sign-in"
        );
        let effects = s.take_effects();
        assert!(
            !effects.contains(&Effect::SaveSettings),
            "an unchanged inventory writes no settings"
        );
        assert!(
            !effects.contains(&Effect::Refresh),
            "an unchanged inventory is not a finished attempt"
        );
    }

    #[test]
    fn restoring_defaults_keeps_the_client_id_and_the_flag_it_derives() {
        let mut s = State::default();
        s.dispatch(Action::SetGoogleClientId("synthetic-client".into()));
        s.dispatch(Action::RestoreDefaults);
        assert_eq!(s.settings.google_client_id, "synthetic-client");
        assert!(s.settings.has_client_configuration);
        s.dispatch(Action::SetGoogleClientId(String::new()));
        s.dispatch(Action::RestoreDefaults);
        assert!(!s.settings.has_client_configuration);
    }

    fn account(id: &str) -> Account {
        Account {
            id: id.to_string(),
            display_name: id.to_string(),
            email: format!("{id}@example.test"),
            enabled: true,
        }
    }

    fn calendar(id: &str, account_id: &str) -> Calendar {
        Calendar {
            id: id.to_string(),
            account_id: account_id.to_string(),
            display_name: id.to_string(),
            primary: false,
            selected: true,
            alert_enabled: true,
            lead_override: None,
            color: None,
            access: CalendarAccess::Full,
            options: CalendarOptions::default(),
        }
    }

    /// Two accounts that both report a calendar with the raw id `primary`.
    fn shared_calendar_id() -> State {
        State {
            accounts: vec![account("work"), account("personal")],
            calendars: vec![calendar("primary", "work"), calendar("primary", "personal")],
            ..State::default()
        }
    }

    fn own<'a>(s: &'a State, account_id: &str) -> &'a Calendar {
        s.calendars
            .iter()
            .find(|calendar| calendar.account_id == account_id)
            .expect("the account keeps a calendar")
    }

    #[test]
    fn a_raw_calendar_id_shared_by_two_accounts_changes_neither() {
        let mut s = shared_calendar_id();
        assert_inert_calendar_actions(&mut s, "primary");
    }

    fn assert_inert_calendar_actions(s: &mut State, selector: &str) {
        let before = s.calendars.clone();
        for action in [
            Action::SetCalendarDisplay {
                calendar: selector.into(),
                mode: DisplayMode::Off,
            },
            Action::SetCalendarLeadOverride {
                calendar: selector.into(),
                seconds: Some(300),
            },
            Action::SetCalendarIncludeAllDay {
                calendar: selector.into(),
                include: true,
            },
            Action::SetCalendarEventType {
                calendar: selector.into(),
                kind: EventType::Birthday,
                included: true,
            },
            Action::SetCalendarRsvp {
                calendar: selector.into(),
                rsvp: Rsvp::Declined,
                included: true,
            },
            Action::SetCalendarBusy {
                calendar: selector.into(),
                busy: Busy::Free,
                included: true,
            },
            Action::SetCalendarSelected {
                calendar: selector.into(),
                selected: false,
            },
        ] {
            assert!(s.dispatch(action.clone()).is_empty(), "{action:?}");
            assert_eq!(s.calendars, before, "{action:?} reached another account");
        }
        s.dispatch(Action::BeginCalendarAlias(selector.into()));
        assert!(
            s.edit.alias_target.is_none(),
            "an ambiguous raw id opens no editor"
        );
    }

    #[test]
    fn a_scoped_selector_reaches_only_its_own_account() {
        let mut s = shared_calendar_id();
        let personal = own(&s, "personal").clone();
        assert_eq!(s.calendar_scope(&personal), "personal::primary");
        assert_eq!(
            s.calendar_selector(&personal),
            "personal::primary",
            "a shared raw id needs its account"
        );
        let work_selector = {
            let work = own(&s, "work").clone();
            s.calendar_selector(&work)
        };
        s.dispatch(Action::SetCalendarDisplay {
            calendar: work_selector.clone(),
            mode: DisplayMode::AgendaOnly,
        });
        assert!(own(&s, "work").selected && !own(&s, "work").alert_enabled);
        assert_eq!(
            own(&s, "personal").display_mode(),
            DisplayMode::AlertsAndAgenda
        );

        // A unique row emits a stable scope; legacy raw input still resolves.
        let mut unique = State {
            accounts: vec![account("work")],
            calendars: vec![calendar("primary", "work")],
            ..State::default()
        };
        let only = unique.calendars[0].clone();
        assert_eq!(unique.calendar_selector(&only), "work::primary");
        unique.dispatch(Action::SetCalendarLeadOverride {
            calendar: "primary".to_string(),
            seconds: Some(60),
        });
        assert_eq!(unique.calendars[0].lead_override, Some(60));
    }

    #[test]
    fn an_alias_belongs_to_one_account_and_survives_a_copy_appearing() {
        let mut s = State {
            accounts: vec![account("work")],
            calendars: vec![calendar("primary", "work")],
            ..State::default()
        };
        let selector = {
            let work = s.calendars[0].clone();
            s.calendar_selector(&work)
        };
        s.dispatch(Action::BeginCalendarAlias(selector));
        s.dispatch(Action::CommitCalendarAlias("Deep work".to_string()));
        assert_eq!(s.calendar_display_name(&s.calendars[0]), "Deep work");

        // The other account reports the same raw id. The scope is a pure function of the
        // calendar, so the alias keeps meaning the work calendar.
        s.accounts.push(account("personal"));
        s.calendars.push(calendar("primary", "personal"));
        assert_eq!(
            s.calendar_selector(&s.calendars[0]),
            "work::primary",
            "the scoped alias is stable across the copy appearing"
        );
        assert_eq!(s.calendar_display_name(&s.calendars[0]), "Deep work");
        assert_eq!(
            s.calendar_display_name(&s.calendars[1]),
            "primary",
            "the copy is not renamed"
        );

        // A second alias reaches only its own account.
        let personal_selector = {
            let personal = s.calendars[1].clone();
            s.calendar_selector(&personal)
        };
        s.dispatch(Action::BeginCalendarAlias(personal_selector));
        s.dispatch(Action::CommitCalendarAlias("Life".to_string()));
        assert_eq!(s.calendar_display_name(&s.calendars[0]), "Deep work");
        assert_eq!(s.calendar_display_name(&s.calendars[1]), "Life");
    }

    #[test]
    fn the_engine_receives_each_alias_under_its_own_account_scope() {
        let mut s = shared_calendar_id();
        let work_selector = {
            let work = own(&s, "work").clone();
            s.calendar_selector(&work)
        };
        s.dispatch(Action::BeginCalendarAlias(work_selector));
        s.dispatch(Action::CommitCalendarAlias("Deep work".to_string()));
        let prefs = s.engine.preferences(&s);
        assert_eq!(prefs.calendar_alias("work::primary"), Some("Deep work"));
        assert_eq!(
            prefs.calendar_alias("personal::primary"),
            None,
            "the copy keeps its own name"
        );
    }

    /// One account with one calendar: the smallest state that can publish an inventory or
    /// hold a calendar name.
    fn one_calendar() -> State {
        State {
            accounts: vec![account("work")],
            calendars: vec![calendar("team", "work")],
            ..State::default()
        }
    }

    #[test]
    fn a_legacy_alias_for_a_kept_calendar_survives_an_inventory_publish() {
        // A name saved before keys were account-scoped sits under the raw id. The first
        // inventory publish after the app opens must not drop it: nothing about the
        // calendar changed, and `calendar_alias_for` still reads exactly this form.
        let mut s = one_calendar();
        s.settings.calendar_aliases = vec![("team".to_string(), "Studio-Team".to_string())];
        s.publish_accounts(vec![account("work")]);
        assert_eq!(
            s.calendar_display_name(&s.calendars[0]),
            "Studio-Team",
            "the confirmed inventory still holds the calendar the name belongs to"
        );
        assert!(
            s.settings
                .calendar_aliases
                .iter()
                .any(|(id, alias)| id == "team" && alias == "Studio-Team"),
            "and the name is still stored"
        );
    }

    #[test]
    fn a_legacy_alias_is_dropped_once_a_copy_makes_its_raw_id_ambiguous() {
        let mut s = one_calendar();
        s.settings.calendar_aliases = vec![("team".to_string(), "Studio-Team".to_string())];
        s.accounts.push(account("personal"));
        s.calendars.push(calendar("team", "personal"));
        s.publish_accounts(vec![account("work"), account("personal")]);
        for row in &s.calendars {
            assert_eq!(
                s.calendar_display_name(row),
                "team",
                "a raw id two accounts report names neither calendar"
            );
        }
        assert!(
            s.settings.calendar_aliases.is_empty(),
            "and no copy can inherit the name later"
        );
    }

    #[test]
    fn a_legacy_alias_never_moves_to_the_copy_when_its_account_is_removed() {
        let mut s = State {
            accounts: vec![account("work"), account("personal")],
            calendars: vec![calendar("team", "work"), calendar("team", "personal")],
            ..State::default()
        };
        s.settings.calendar_aliases = vec![("team".to_string(), "Studio-Team".to_string())];
        s.publish_accounts(vec![account("personal")]);
        assert_eq!(
            s.calendar_display_name(&s.calendars[0]),
            "team",
            "the surviving copy never wears the removed account's name"
        );
        assert!(s.settings.calendar_aliases.is_empty());
    }

    #[test]
    fn removing_an_account_closes_the_editors_it_opened() {
        let mut s = shared_calendar_id();
        s.dispatch(Action::BeginCalendarAlias("work::primary".to_string()));
        s.dispatch(Action::BeginAccountNickname("work".to_string()));
        assert!(s.edit.alias_target.is_some() && s.edit.nickname_target.is_some());

        s.publish_accounts(vec![account("personal")]);
        s.dispatch(Action::CommitCalendarAlias("Leak".to_string()));
        s.dispatch(Action::CommitNickname("Leak".to_string()));
        assert!(
            s.settings.calendar_aliases.is_empty(),
            "a name for a removed calendar is never written"
        );
        assert!(
            s.settings.account_nicknames.is_empty(),
            "and neither is one for a removed account"
        );
    }

    #[test]
    fn restored_opaque_provider_names_are_safe_on_both_surfaces() {
        let mut s = one_calendar();
        let a = &mut s.accounts[0];
        a.id = "opaque-0001".into();
        a.email.clear();
        a.display_name = format!("Calendar ({})", a.id);
        assert!(!a.display_identity().contains(&a.id));
        assert_eq!(a.shown_name(&s.settings), "Google-Konto");
        assert_eq!(s.account_name("opaque-0001"), "Google-Konto");
    }

    #[test]
    fn stale_controls_cannot_rebind_after_unique_account_replacement() {
        let mut s = one_calendar();
        let selector = s.calendar_selector(&s.calendars[0]);
        s.publish_accounts(vec![account("personal")]);
        s.calendars.push(calendar("team", "personal"));
        s.take_effects();
        assert_inert_calendar_actions(&mut s, &selector);
    }

    #[test]
    fn a_stale_scope_is_never_reinterpreted_as_a_raw_calendar_id() {
        let mut s = one_calendar();
        s.calendars[0].id = "personal::team".into();
        assert!(s.calendar_by_selector("personal::team").is_none());
        assert_inert_calendar_actions(&mut s, "personal::team");
    }

    #[test]
    fn migrated_calendar_controls_always_emit_account_scope() {
        let s = crate::migration::preview_state(Local::now());
        assert!(!s.calendars.is_empty());
        for row in &s.calendars {
            let selector = s.calendar_selector(row);
            assert_eq!(selector, format!("{}::{}", row.account_id, row.id));
            assert_eq!(s.calendar_by_selector(&selector), Some(row));
        }
    }

    #[test]
    fn a_selector_scoped_to_a_removed_account_reaches_nothing() {
        let mut s = shared_calendar_id();
        s.publish_accounts(vec![account("personal")]);
        let survivor = s.calendars.clone();
        assert!(s.calendar_by_selector("work::primary").is_none());
        s.dispatch(Action::SetCalendarDisplay {
            calendar: "work::primary".to_string(),
            mode: DisplayMode::Off,
        });
        assert_eq!(
            s.calendars, survivor,
            "a stale scope never reaches the account that is still connected"
        );
    }

    #[test]
    fn reopening_a_strip_repeats_the_browser_it_opened_in() {
        let mut s = state();
        let event = s.events[0].clone();
        s.show_fallback(FallbackState {
            event_id: Some(event.id.clone()),
            opened_in: "Google Chrome".to_string(),
            warning: None,
            error: None,
        });
        // The default changes before the person reopens a strip that already names Chrome.
        s.dispatch(Action::SetBrowser(BrowserKind::Safari));
        let effects = s.dispatch(Action::FallbackOpenAgain);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::OpenMeeting {
                    browser: BrowserKind::Chrome,
                    profile: Some(profile),
                    urgent: true,
                    ..
                } if profile == "profile-work"
            )),
            "the strip reopens where it says it opened: {effects:?}"
        );
    }

    #[test]
    fn clearing_the_client_id_clears_the_configuration_flag() {
        let mut s = State::default();
        s.dispatch(Action::SetGoogleClientId("synthetic-client".into()));
        assert!(s.settings.has_client_configuration);
        s.dispatch(Action::SetGoogleClientId("   ".into()));
        assert!(s.settings.google_client_id.is_empty());
        assert!(
            !s.settings.has_client_configuration,
            "no client configuration is bundled, so clearing the id clears the flag"
        );
    }

    #[test]
    fn snooze_choices_expire_between_minute_ticks_without_blocking_compact() {
        for count in [1, 2] {
            let mut s = state();
            s.events.truncate(count);
            for event in &mut s.events {
                event.start = s.now + Duration::seconds(25);
            }
            s.refresh();
            assert_eq!(s.alert.count(), count);
            s.dispatch(Action::ToggleSnoozes);
            assert!(s.alert.show_snoozes);
            assert!(s.advance(s.now + Duration::milliseconds(14_001)));
            assert!(!s.alert.show_snoozes);
            assert!(!s.alert.any_snoozable());
            for action in [Action::Snooze(None), Action::SnoozeAll] {
                assert!(
                    !s.dispatch(action)
                        .iter()
                        .any(|e| matches!(e, Effect::Schedule { .. }))
                );
            }
            s.dispatch(Action::ToggleCompact);
            assert!(crate::alerts::shows_compact(&s));
        }
    }

    #[test]
    fn countdown_never_duplicates_a_fixed_snooze_button() {
        let s = state();
        let mut event = s.events[0].clone();
        for seconds in [30, 60, 120, 300] {
            event.start = s.now + Duration::seconds(seconds + 10);
            let choices = State::snoozes_for(&event, s.now);
            assert_eq!(choices.iter().filter(|c| c.seconds == seconds).count(), 1);
        }
    }

    #[test]
    fn snooze_effects_use_the_remaining_safe_delay() {
        for action in [Action::Snooze(None), Action::SnoozeAll] {
            let mut s = state();
            s.events.truncate(1);
            s.events[0].start = s.now + Duration::seconds(25);
            s.refresh();
            s.advance(s.now + Duration::seconds(12));
            let effects = s.dispatch(action);
            assert!(
                effects
                    .iter()
                    .any(|e| matches!(e, Effect::Schedule { seconds: 3, .. })),
                "{effects:?}"
            );
        }
    }

    #[test]
    fn a_meeting_at_the_danger_point_offers_no_snooze() {
        let mut s = state();
        let event = s
            .events
            .iter_mut()
            .find(|e| e.id == "standup-2026-09-14")
            .unwrap();
        // The engine's danger point is ten seconds before the start.
        event.start = s.now + Duration::seconds(10);
        event.end = s.now + Duration::hours(1);
        s.refresh();
        let reminder = s
            .alert
            .reminders
            .iter()
            .find(|reminder| reminder.event.id == "standup-2026-09-14")
            .expect("the standup is still due while it has not ended");
        assert!(!s.can_snooze(reminder), "no snooze at the danger point");
        let index = s
            .alert
            .reminders
            .iter()
            .position(|candidate| candidate.event.id == "standup-2026-09-14")
            .unwrap();
        s.dispatch(Action::SelectAlert(index));
        let before = s.alert.count();
        s.dispatch(Action::Snooze(None));
        assert_eq!(s.alert.count(), before, "an unsafe snooze changes nothing");
    }

    #[test]
    fn calendar_days_match_the_fetch_window_across_both_dst_transitions() {
        use chrono::TimeZone;
        let mut s = State::default();
        s.settings.visibility.kind = VisibilityKind::NextDays;
        s.settings.visibility.days = 2;
        for (month, day) in [(3, 28), (10, 24)] {
            let now = Local
                .with_ymd_and_hms(2026, month, day, 23, 30, 0)
                .earliest()
                .unwrap();
            let prefs = s.engine.preferences(&s);
            let fetch = shield_engine::sync::timing::protective_window(
                now.timestamp(),
                &prefs.visibility_window,
            )
            .unwrap();
            assert_eq!(s.settings.visibility.end(now).timestamp(), fetch.end);
        }
    }

    #[test]
    fn identical_browser_failures_reject_every_stale_recovery_choice() {
        let mut s = state();
        let launch = s
            .dispatch(Action::Join)
            .into_iter()
            .find(|e| matches!(e, Effect::OpenMeeting { .. }))
            .unwrap();
        s.take_effects();
        let refusal = FallbackState {
            error: Some("refused".into()),
            ..Default::default()
        };
        s.browser_result(&launch, &refusal);
        let old = s.browser_failure().unwrap().instance;
        s.browser_result(&launch, &refusal);
        let current = s.browser_failure().unwrap().instance;
        assert_ne!(old, current);
        let due = s.derived.due.clone();
        for action in [
            Action::RetryBrowserAt(old),
            Action::UseSystemBrowserAt(old),
            Action::CancelBrowserRetryAt(old),
        ] {
            assert!(s.dispatch(action).is_empty());
            assert_eq!(s.browser_failure().unwrap().instance, current);
            assert_eq!(s.derived.due, due);
        }
        assert!(matches!(
            s.dispatch(Action::UseSystemBrowserAt(current)).as_slice(),
            [Effect::OpenMeeting {
                browser: BrowserKind::SystemDefault,
                profile: None,
                ..
            }]
        ));
        assert!(s.browser_failure().is_none());
        assert!(s.dispatch(Action::RetryBrowserAt(current)).is_empty());
    }

    #[test]
    fn orbit_settings_gate_sound_and_route_notification_settings_once() {
        let mut s = State::default();
        assert!(
            s.dispatch(Action::SetSoundRepeatSeconds(Some(15)))
                .is_empty()
        );
        s.dispatch(Action::SetSoundPulse(true));
        s.dispatch(Action::SetSoundRepeatSeconds(Some(30)));
        assert!(
            s.dispatch(Action::SetSoundRepeatSeconds(Some(1)))
                .is_empty()
        );
        assert_eq!(s.settings.sound_repeat_seconds, Some(30));
        s.dispatch(Action::SetSoundRepeatSeconds(None));
        assert!(s.settings.urgent_repeat_sound);
        assert_eq!(s.settings.sound_repeat_seconds, None);
        s.dispatch(Action::SetSound(false));
        assert!(!s.settings.urgent_repeat_sound);
        s.take_effects();
        s.dispatch(Action::OpenNotificationSettings);
        assert_eq!(s.take_effects(), [Effect::OpenNotificationSettings]);
        assert!(s.take_effects().is_empty());
    }

    #[test]
    fn fresh_orbit_snooze_is_one_minute_without_changing_lead() {
        let state = State::default();
        assert_eq!(state.settings.default_snooze, 60);
        assert_eq!(state.settings.default_lead, 120);
    }

    #[test]
    fn orbit_window_sizes_match_the_native_host() {
        assert_eq!(Surface::Agenda.size(), (340.0, 480.0));
        assert_eq!(Surface::Settings.size(), (800.0, 560.0));
        assert_eq!(Surface::Migration.size(), (800.0, 560.0));
        assert_eq!(Surface::Alert.size(), (900.0, 720.0));
        assert_eq!(Surface::Fallback.size(), (548.0, 86.0));
        assert_eq!(size::COMPACT, (470.0, 304.0));
    }

    #[test]
    fn month_navigation_selects_the_first_day_across_years() {
        let mut state = State::default();
        state.month.today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        state.month.month = first_of_month(state.month.today);
        assert!(state.dispatch(Action::ShowNextMonth).is_empty());
        assert_eq!(state.agenda_day, NaiveDate::from_ymd_opt(2027, 1, 1));
        state.dispatch(Action::ShowPreviousMonth);
        assert_eq!(state.agenda_day, NaiveDate::from_ymd_opt(2026, 12, 1));
    }

    #[test]
    fn agenda_selection_is_local_and_today_follows_midnight() {
        let mut state = State::default();
        let leap = NaiveDate::from_ymd_opt(2028, 2, 29).unwrap();
        let march = leap.succ_opt().unwrap();
        state.tick(start_of_day(leap));
        assert!(state.dispatch(Action::SelectAgendaDay(march)).is_empty());
        assert_eq!(state.month.month, march);
        assert_eq!(state.agenda_day, Some(march));
        state.advance(start_of_day(march.succ_opt().unwrap()));
        assert_eq!(state.agenda_day, Some(march));
        assert!(state.dispatch(Action::ShowToday).is_empty());
        assert_eq!(state.agenda_day, None);
        assert!(state.tick(start_of_day(leap)));
        assert_eq!(state.month.month, first_of_month(leap));
        state.dispatch(Action::SelectAgendaDay(leap));
        assert_eq!(state.agenda_day, None);
        state.advance(start_of_day(march));
        assert_eq!(state.month.month, march);
        assert!(state.take_effects().is_empty());
    }

    #[test]
    fn month_grid_starts_on_a_monday_and_has_every_day() {
        let month = MonthView {
            expanded: true,
            month: NaiveDate::from_ymd_opt(2026, 9, 1).unwrap(),
            today: NaiveDate::from_ymd_opt(2026, 9, 12).unwrap(),
        };
        let cells = month.cells();
        // September 2026 starts on a Tuesday, so exactly one leading blank.
        let first_day = cells.iter().position(Option::is_some).unwrap();
        assert_eq!(first_day, 1, "one blank Monday before the 1st");
        assert_eq!(cells[first_day], Some(1));
        assert_eq!(cells.len(), first_day + 30, "every day of September");
        assert_eq!(cells.iter().flatten().count(), 30);
        assert_eq!(month.title(), "September 2026");
    }

    #[test]
    fn asking_for_the_desktop_json_queues_one_payload_free_request() {
        let mut s = State::default();
        assert_eq!(s.edit.client_revision, 0);
        assert!(s.warnings.oauth_import.is_none(), "feedback starts empty");
        assert_eq!(
            s.dispatch(Action::ImportDesktopJson),
            vec![Effect::ImportDesktopJson]
        );
        assert!(
            s.accounts.is_empty() && s.settings.google_client_id.is_empty(),
            "the request carries no bytes, path or secret into state"
        );
        assert_eq!(s.edit.client_revision, 0, "asking is not a client change");
        assert!(s.warnings.oauth_import.is_none());
    }

    #[test]
    fn a_changed_client_id_bumps_the_revision_and_clears_import_feedback() {
        let mut s = State::default();
        s.warnings.oauth_import = Some("Client ID imported.".into());
        s.dispatch(Action::SetGoogleClientId("  client-a  ".into()));
        assert_eq!(s.settings.google_client_id, "client-a");
        assert_eq!(s.edit.client_revision, 1, "one change, one revision");
        assert!(
            s.warnings.oauth_import.is_none(),
            "feedback never outlives the id it describes"
        );
    }

    #[test]
    fn reapplying_the_same_client_id_keeps_feedback_and_the_revision() {
        let mut s = State::default();
        s.dispatch(Action::SetGoogleClientId("client-a".into()));
        s.warnings.oauth_import = Some("Client ID imported.".into());
        let revision = s.edit.client_revision;
        s.dispatch(Action::SetGoogleClientId(" client-a ".into()));
        assert_eq!(
            s.edit.client_revision, revision,
            "an untouched apply is no change"
        );
        assert_eq!(
            s.warnings.oauth_import.as_deref(),
            Some("Client ID imported."),
            "an untouched apply keeps the import result"
        );
    }

    #[test]
    fn clearing_the_client_id_is_a_change_that_bumps_and_clears() {
        let mut s = State::default();
        s.dispatch(Action::SetGoogleClientId("client-a".into()));
        s.warnings.oauth_import = Some("Client ID imported.".into());
        let revision = s.edit.client_revision;
        s.dispatch(Action::SetGoogleClientId(String::new()));
        assert_eq!(
            s.edit.client_revision,
            revision.wrapping_add(1),
            "clearing changes the saved id"
        );
        assert!(s.warnings.oauth_import.is_none());
        assert!(!s.settings.has_client_configuration);
    }

    #[test]
    fn a_round_trip_change_never_reuses_a_revision() {
        let mut s = State::default();
        s.dispatch(Action::SetGoogleClientId("client-a".into()));
        s.warnings.oauth_import = Some("Client ID imported.".into());
        let first = s.edit.client_revision;
        s.dispatch(Action::SetGoogleClientId("client-b".into()));
        let second = s.edit.client_revision;
        s.dispatch(Action::SetGoogleClientId("client-a".into()));
        let third = s.edit.client_revision;
        assert!(
            first < second && second < third,
            "a pending import snapshot is invalidated by every change: {first}, {second}, {third}"
        );
        assert!(s.warnings.oauth_import.is_none());
        assert_eq!(s.settings.google_client_id, "client-a");
    }

    // ---- Multiple desktop clients ----

    #[test]
    fn adding_a_client_migrates_the_original_owner_and_its_accounts() {
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.settings.google_client_id = "original".into();
        s.settings.has_client_configuration = true;
        s.refresh();
        s.take_effects();
        s.dispatch(Action::AddGoogleClient("second".into()));
        assert_eq!(
            s.settings.google_client_ids,
            vec!["original".to_string(), "second".to_string()],
            "the original client keeps its place in the saved order"
        );
        assert_eq!(s.settings.legacy_google_client.as_deref(), Some("original"));
        assert!(s.settings.google_clients_migrated);
        assert_eq!(s.account_client_id("a"), Some("original"));
        let clients = s.google_clients();
        assert_eq!(clients.len(), 2);
        assert!(clients[0].ready, "the saved single client is configured");
        assert!(!clients[1].ready, "a new client waits for its recovery");
    }

    #[test]
    fn a_seeded_client_keeps_its_instance_and_a_duplicate_add_changes_nothing() {
        let mut s = State::default();
        s.seed_google_clients_for_test(&["first", "second"], &[]);
        let before = s.google_clients();
        assert!(
            before
                .iter()
                .all(|client| client.ready && !client.connecting),
            "a seeded client can start a sign-in"
        );
        for value in ["  ", " second ", "second"] {
            assert!(
                s.dispatch(Action::AddGoogleClient(value.into())).is_empty(),
                "adding {value:?} queues nothing"
            );
            assert_eq!(s.google_clients(), before);
        }
        assert_eq!(s.edit.client_revision, 0, "no client set changed");
    }

    #[test]
    fn a_scoped_sign_in_starts_only_its_own_row() {
        let mut s = State::default();
        s.seed_google_clients_for_test(&["first", "second"], &[]);
        let clients = s.google_clients();
        let effects = s.dispatch(Action::AddAccountForClient {
            client: "second".into(),
            instance: clients[1].instance,
        });
        assert!(
            effects.is_empty(),
            "a scoped request is no effect: {effects:?}"
        );
        let after = s.google_clients();
        assert!(!after[0].connecting, "the other client stays usable");
        assert!(after[1].connecting && after[1].attempt.is_some());
        let attempt = after[1].attempt.unwrap();
        assert_eq!(
            s.take_client_commands(),
            vec![ClientCommand::Connect {
                client: "second".into(),
                instance: clients[1].instance,
                attempt,
                account: None,
            }]
        );
    }

    #[test]
    fn a_reconnect_needs_the_account_bound_to_that_client() {
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.accounts.push(account("b"));
        s.seed_google_clients_for_test(&["first", "second"], &[("a", "first"), ("b", "second")]);
        let clients = s.google_clients();
        s.dispatch(Action::ReconnectClientAccount {
            client: "first".into(),
            instance: clients[0].instance,
            account: "b".into(),
        });
        assert!(
            s.take_client_commands().is_empty(),
            "another client's account is not this client's target"
        );
        assert!(s.google_clients().iter().all(|client| !client.connecting));
        s.dispatch(Action::ReconnectClientAccount {
            client: "second".into(),
            instance: clients[1].instance,
            account: "b".into(),
        });
        assert!(matches!(
            s.take_client_commands().as_slice(),
            [ClientCommand::Connect {
                client,
                account: Some(account),
                ..
            }] if client == "second" && account == "b"
        ));
    }

    #[test]
    fn a_wrong_or_replaced_instance_cannot_start_or_cancel_an_attempt() {
        let mut s = State::default();
        s.seed_google_clients_for_test(&["first"], &[]);
        let row = s.google_clients().remove(0);
        s.dispatch(Action::AddAccountForClient {
            client: "first".into(),
            instance: row.instance.wrapping_add(1),
        });
        assert!(s.take_client_commands().is_empty());
        assert!(s.google_clients().iter().all(|client| !client.connecting));
        s.dispatch(Action::AddAccountForClient {
            client: "first".into(),
            instance: row.instance,
        });
        let attempt = s.google_clients()[0].attempt.unwrap();
        s.take_client_commands();
        s.dispatch(Action::CancelClientConnect {
            client: "first".into(),
            instance: row.instance,
            attempt: attempt.wrapping_add(1),
        });
        assert!(
            s.take_client_commands().is_empty(),
            "a stale attempt cancels nothing"
        );
        assert_eq!(s.google_clients()[0].attempt, Some(attempt));
    }

    #[test]
    fn a_cancel_spends_its_key_and_leaves_the_end_to_the_session() {
        let mut s = State::default();
        s.seed_google_clients_for_test(&["first"], &[]);
        let row = s.google_clients().remove(0);
        s.dispatch(Action::AddAccountForClient {
            client: "first".into(),
            instance: row.instance,
        });
        let attempt = s.google_clients()[0].attempt.unwrap();
        s.take_client_commands();
        s.dispatch(Action::CancelClientConnect {
            client: "first".into(),
            instance: row.instance,
            attempt,
        });
        let after = s.google_clients().remove(0);
        assert!(after.attempt.is_none(), "the key is spent");
        assert!(after.connecting, "the outcome is still the session's");
        assert_eq!(
            s.take_client_commands(),
            vec![ClientCommand::Cancel {
                client: "first".into(),
                instance: row.instance,
                attempt,
            }]
        );
    }

    #[test]
    fn a_confirmed_account_removal_names_exactly_its_client() {
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.seed_google_clients_for_test(&["studio"], &[("a", "studio")]);
        let instance = s.google_clients()[0].instance;
        s.dispatch(Action::RemoveClientAccount {
            client: "studio".into(),
            instance,
            account: "a".into(),
        });
        assert_eq!(s.pending_removal.as_deref(), Some("a"));
        let effects = s.dispatch(Action::ConfirmRemoveAccount);
        assert_eq!(
            effects,
            vec![Effect::RemoveAccount("a".into())],
            "one confirmed removal request"
        );
        assert_eq!(
            s.take_client_commands(),
            vec![ClientCommand::Remove {
                client: "studio".into(),
                instance,
                account: "a".into(),
            }]
        );
        assert!(
            s.account("a").is_some(),
            "the session owns the provider call"
        );
        assert_eq!(s.account_client_id("a"), Some("studio"));
    }

    #[test]
    fn an_account_removal_rechecks_its_captured_client_at_commit() {
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.seed_google_clients_for_test(&["studio", "spare"], &[("a", "studio")]);
        let clients = s.google_clients();
        s.dispatch(Action::RemoveClientAccount {
            client: "studio".into(),
            instance: clients[0].instance,
            account: "a".into(),
        });
        // The binding moved before the person confirmed.
        s.settings.google_account_clients = vec![("a".into(), "spare".into())];
        let effects = s.dispatch(Action::ConfirmRemoveAccount);
        assert!(effects.is_empty(), "a moved binding voids the confirmation");
        assert!(s.take_client_commands().is_empty());
        assert!(s.pending_removal.is_none());
    }

    #[test]
    fn a_migrated_state_has_no_global_provider_action() {
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.seed_google_clients_for_test(&["studio"], &[]);
        s.dispatch(Action::RemoveAccount("a".into()));
        assert!(
            s.pending_removal.is_none(),
            "an unbound account has no target"
        );
        s.dispatch(Action::ReconnectAccount("a".into()));
        s.dispatch(Action::AddAccount);
        assert!(!s.warnings.connecting);
        assert!(
            s.take_client_commands().is_empty(),
            "no binding, no request: the client is never inferred"
        );
    }

    #[test]
    fn the_global_json_action_queues_one_picker_request_and_names_no_client() {
        let mut s = State::default();
        s.seed_google_clients_for_test(&["first"], &[]);
        assert_eq!(
            s.dispatch(Action::ImportGoogleClientJson),
            vec![Effect::ImportDesktopJson]
        );
        assert_eq!(
            s.take_client_commands(),
            vec![ClientCommand::Import { target: None }],
            "the legacy effect and the scoped request carry the same global intent"
        );
    }

    #[test]
    fn only_an_empty_client_is_removed_and_only_by_its_own_confirmation() {
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.seed_google_clients_for_test(&["studio", "spare"], &[("a", "studio")]);
        let clients = s.google_clients();
        s.dispatch(Action::RemoveGoogleClient {
            client: "studio".into(),
            instance: clients[0].instance,
        });
        assert!(
            s.pending_client_removal().is_none(),
            "a client with an account is not removable"
        );
        s.dispatch(Action::RemoveGoogleClient {
            client: "spare".into(),
            instance: clients[1].instance,
        });
        assert_eq!(s.pending_client_removal(), Some("spare"));
        s.dispatch(Action::ConfirmRemoveGoogleClient {
            client: "studio".into(),
            instance: clients[0].instance,
        });
        assert_eq!(
            s.pending_client_removal(),
            Some("spare"),
            "a held confirmation never moves to another client"
        );
        s.dispatch(Action::ConfirmRemoveGoogleClient {
            client: "spare".into(),
            instance: clients[1].instance,
        });
        assert_eq!(s.google_clients(), clients[..1]);
        assert_eq!(s.account_client_id("a"), Some("studio"));
        assert_eq!(s.edit.client_revision, 1, "one removal, one revision");
    }

    #[test]
    fn removing_a_client_keeps_the_original_owner_and_the_other_bindings() {
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.seed_google_clients_for_test(&["studio", "spare"], &[("a", "studio")]);
        s.settings.legacy_google_client = Some("studio".into());
        let clients = s.google_clients();
        s.dispatch(Action::RemoveGoogleClient {
            client: "spare".into(),
            instance: clients[1].instance,
        });
        s.dispatch(Action::ConfirmRemoveGoogleClient {
            client: "spare".into(),
            instance: clients[1].instance,
        });
        assert_eq!(
            s.settings.legacy_google_client.as_deref(),
            Some("studio"),
            "no later client inherits the original namespace"
        );
        assert_eq!(s.account_client_id("a"), Some("studio"));
        assert_eq!(s.settings.google_client_ids, vec!["studio".to_string()]);
    }

    #[test]
    fn restoring_defaults_keeps_the_client_inventory() {
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.seed_google_clients_for_test(&["first"], &[("a", "first")]);
        s.settings.legacy_google_client = Some("first".into());
        s.settings.pending_secret_deletions = vec!["removed".into()];
        s.settings.staged_secret_imports = vec!["staged".into()];
        s.dispatch(Action::RestoreDefaults);
        // Secrets that still have to leave the Keychain are work, not a preference.
        assert_eq!(s.settings.pending_secret_deletions, ["removed"]);
        assert_eq!(s.settings.staged_secret_imports, ["staged"]);
        assert_eq!(s.settings.google_client_ids, vec!["first".to_string()]);
        assert_eq!(
            s.settings.google_account_clients,
            vec![("a".to_string(), "first".to_string())]
        );
        assert_eq!(s.settings.legacy_google_client.as_deref(), Some("first"));
        assert!(s.settings.google_clients_migrated);
        assert!(s.settings.has_client_configuration);
        assert_eq!(s.google_clients().len(), 1);
    }

    #[test]
    fn an_empty_add_input_never_clears_a_saved_client() {
        let mut s = State::default();
        s.seed_google_clients_for_test(&["client-a"], &[]);
        s.dispatch(Action::SetGoogleClientId(String::new()));
        assert_eq!(s.settings.google_client_ids, vec!["client-a".to_string()]);
        assert!(s.settings.has_client_configuration);
        assert_eq!(s.edit.client_revision, 0);
        s.dispatch(Action::SetGoogleClientId("  client-b  ".into()));
        assert_eq!(
            s.settings.google_client_ids,
            vec!["client-a".to_string(), "client-b".to_string()],
            "the add-only field adds and never edits"
        );
        assert_eq!(
            s.settings.google_client_id, "client-b",
            "the compatibility field names the client the session is configuring"
        );
        assert_eq!(s.edit.client_revision, 1);
    }

    #[test]
    fn a_migrated_import_names_the_original_owner_or_no_client_at_all() {
        let mut s = State::default();
        s.seed_google_clients_for_test(&["first", "second"], &[]);
        assert!(
            s.dispatch(Action::ImportDesktopJson).is_empty(),
            "a scoped import is no legacy effect"
        );
        assert_eq!(
            s.take_client_commands(),
            vec![ClientCommand::Import { target: None }],
            "with no original owner the picker configures the first client"
        );
        s.settings.legacy_google_client = Some("first".into());
        s.dispatch(Action::ImportDesktopJson);
        let clients = s.google_clients();
        assert_eq!(
            s.take_client_commands(),
            vec![ClientCommand::Import {
                target: Some(("first".into(), clients[0].instance)),
            }],
            "the original owner is the only client a legacy reload may name"
        );
    }

    #[test]
    fn the_saved_list_is_readable_before_the_rows_are_built() {
        let mut s = State::default();
        s.settings.google_client_ids = vec!["saved".into()];
        s.settings.google_clients_migrated = true;
        let clients = s.google_clients();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].id, "saved");
        assert!(
            !clients[0].ready,
            "a client with no prepared row cannot start a sign-in"
        );
        s.refresh();
        let synced = s.google_clients().remove(0);
        assert_ne!(synced.instance, clients[0].instance, "the row was built");
    }

    #[test]
    fn an_unmigrated_fixture_keeps_the_legacy_actions() {
        let mut s = State::default();
        s.settings.google_client_id = "original".into();
        s.settings.has_client_configuration = true;
        assert_eq!(s.dispatch(Action::AddAccount), vec![Effect::Reconnect]);
        assert!(s.warnings.connecting);
        assert_eq!(
            s.dispatch(Action::CancelConnect),
            vec![Effect::CancelConnect]
        );
        assert_eq!(
            s.dispatch(Action::ImportDesktopJson),
            vec![Effect::ImportDesktopJson]
        );
        assert!(s.take_client_commands().is_empty());
    }

    #[test]
    fn one_account_keeps_one_owner() {
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.seed_google_clients_for_test(&["first", "second"], &[]);
        assert!(s.bind_account_client("a", "first"));
        assert!(!s.bind_account_client("a", "second"), "no silent transfer");
        assert_eq!(s.account_client_id("a"), Some("first"));
        assert!(
            !s.bind_account_client("a", "missing"),
            "an unknown client owns nothing"
        );
        assert!(!s.bind_account_client("gone", "first"));
    }

    #[test]
    fn a_reimport_names_only_its_own_client_and_never_signs_in() {
        let mut s = State::default();
        s.seed_google_clients_for_test(&["first", "second"], &[]);
        let clients = s.google_clients();
        assert!(
            s.dispatch(Action::ReimportGoogleClientJson {
                client: "second".into(),
                instance: clients[1].instance,
            })
            .is_empty()
        );
        assert_eq!(
            s.take_client_commands(),
            vec![ClientCommand::Import {
                target: Some(("second".into(), clients[1].instance)),
            }]
        );
        assert!(s.google_clients().iter().all(|client| !client.connecting));
        s.dispatch(Action::ReimportGoogleClientJson {
            client: "second".into(),
            instance: clients[0].instance,
        });
        assert!(
            s.take_client_commands().is_empty(),
            "a mismatched target leaves every client untouched"
        );
    }

    #[test]
    fn replacing_a_client_changes_only_its_own_row() {
        let mut s = State::default();
        s.seed_google_clients_for_test(&["first", "second"], &[]);
        let before = s.google_clients();
        let instance = s.replace_google_client("second").unwrap();
        let after = s.google_clients();
        assert_ne!(after[1].instance, before[1].instance);
        assert_eq!(after[1].instance, instance);
        assert_eq!(after[0], before[0], "the other client keeps its row");
        assert!(!after[1].ready, "the replaced client is not verified yet");
        assert_eq!(s.edit.client_revision, 1);
        assert!(s.replace_google_client("missing").is_none());
    }

    #[test]
    fn a_published_inventory_drops_only_the_bindings_of_gone_accounts() {
        let mut s = State::default();
        s.accounts.push(account("a"));
        s.accounts.push(account("b"));
        s.seed_google_clients_for_test(&["studio"], &[("a", "studio"), ("b", "studio")]);
        s.publish_accounts(vec![account("a")]);
        assert_eq!(s.account_client_id("a"), Some("studio"));
        assert_eq!(s.account_client_id("b"), None);
    }
}
