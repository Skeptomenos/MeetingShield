//! Google Calendar event normalisation and agenda filtering, ported from the
//! Swift `GoogleCalendarMapper`, `CalendarEventOccurrence` and `MenuEventFilter`.
//!
//! The engine's shared meeting type is [`crate::Meeting`]: a flat record with
//! Unix-second start and end, identified by an occurrence id scoped to the
//! account and calendar. This module turns Google's `events.list` and
//! `calendarList.list` payloads into those records and reproduces the Swift
//! menu window and ordering rules.
//!
//! # Public API
//!
//! | Item | Purpose |
//! | --- | --- |
//! | [`parse_events`] | Decode an `events.list` payload into [`NormalizedEvent`] values plus the next page token. |
//! | [`map_meetings`] | Decode an `events.list` payload straight into [`crate::Meeting`] values, dropping cancelled events. |
//! | [`parse_calendar_list`] | Decode a `calendarList.list` payload into account-scoped [`GoogleCalendarSummary`] values. |
//! | [`NormalizedEvent`] | One mapped event with every field the Swift model keeps. |
//! | [`visible_meetings`] | Filter and order the agenda for a time window. |
//! | [`next_meeting`] | The first future meeting in that window. |
//! | [`is_in_window`] | The single window predicate used by both. |
//! | [`occurrence_id`] | The stable identity used for [`crate::Meeting::id`]. |
//!
//! # Mapping rules (Swift parity)
//!
//! * An event needs a parseable `start` and `end`. A `dateTime` is RFC 3339; an
//!   offsetless `dateTime` is resolved through an explicit IANA `timeZone`, but
//!   only when that local time is unambiguous. A `date` is a strict
//!   `yyyy-MM-dd` read as UTC midnight and marks the event all-day.
//! * An offsetless time with no zone, an unknown zone, an invalid calendar
//!   date, an invalid clock value, or an ambiguous fall-back / nonexistent
//!   spring-forward local time is never guessed. No instant is invented.
//! * An event that cannot be mapped is skipped when its status is `cancelled`
//!   and fails the whole response with [`CalendarError::InvalidResponse`]
//!   otherwise, exactly as `mapEventList` does. The same applies to a blank
//!   event id.
//! * A missing or empty `summary` becomes `Untitled event`.
//! * Absent `status` is `confirmed`; absent `eventType` is `default`; absent
//!   `transparency` is busy; `transparent` is free.
//! * RSVP comes from the attendee with `self: true`; without one it is unknown.
//! * The first resource attendee with a non-blank display name, else a
//!   non-blank email, is the meeting room.
//! * Conference links come only from `conferenceData.entryPoints` whose type is
//!   `video` and whose URI classifies as a meeting link.
//! * `htmlLink` is kept only when it parses as an absolute URL with a host.
//! * Calendar list ids are scoped `<account>::<calendar>` and kept verbatim,
//!   including `#` and `@` in Google's holiday ids. A missing or blank
//!   `summary` shows the neutral label `Kalender`; the calendar id is never
//!   used as a display name. A blank calendar id is rejected. A calendar is
//!   selected when `selected` is absent or true, and never when `hidden`.
//! * `items` must be an explicit JSON array. A missing or null `items` is
//!   malformed, even when the Google `kind` is present.
//! * A fractional `originalStartTime` keeps the same scheduled id whether
//!   Google sent an offset or an IANA zone: both forms go through one parser,
//!   so the sub-second recurrence identity survives the first refresh.
//!
//! # Filtering rules (Swift parity)
//!
//! `MenuEventFilter` keeps events that have not ended (`end > now`), that start
//! inside the window (`start < window_end`), that the caller allows, and orders
//! them by start time, then by case-insensitive title. `next_meeting` skips
//! events that already started, so a running meeting never hides the next one.
//!
//! # Known gaps
//!
//! [`crate::Meeting`] carries only id, account, calendar, title, start, end and
//! join URL, so eligibility rules that need more data cannot be applied here:
//! all-day exclusion, RSVP/busy/event-type filters, rule suppression and
//! dismissal state. [`NormalizedEvent`] keeps those fields so callers can add
//! the missing predicates; `visible_meetings` and `next_meeting` take an
//! `allowed` closure for that purpose. Dismissal keys, material fingerprints and
//! the privacy-preserving cache copy belong to the reminder and cache modules.

use std::fmt;

use chrono::{DateTime, LocalResult, NaiveDate, NaiveDateTime, TimeZone};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::links::{self, MeetingLink};
use crate::Meeting;

/// Failure while reading a Google Calendar payload.
#[derive(Debug)]
pub enum CalendarError {
    /// The payload was not valid JSON for the expected shape.
    Decode(serde_json::Error),
    /// The payload was well-formed but did not describe a usable Google response.
    InvalidResponse,
}

impl fmt::Display for CalendarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CalendarError::Decode(error) => {
                write!(f, "Google Calendar response could not be decoded: {error}")
            }
            CalendarError::InvalidResponse => {
                f.write_str("Google Calendar response was well-formed but not usable")
            }
        }
    }
}

impl std::error::Error for CalendarError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CalendarError::Decode(error) => Some(error),
            CalendarError::InvalidResponse => None,
        }
    }
}

impl From<serde_json::Error> for CalendarError {
    fn from(error: serde_json::Error) -> Self {
        CalendarError::Decode(error)
    }
}

/// The Google event type, including the sentinel for values Google adds later.
///
/// The serialised names match the Swift `EventType` raw values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventType {
    /// A normal event, also the value used when `eventType` is absent.
    Default,
    /// Focus time.
    FocusTime,
    /// Out of office.
    OutOfOffice,
    /// Working location.
    WorkingLocation,
    /// Birthday.
    Birthday,
    /// An event created from Gmail.
    FromGmail,
    /// A type this build does not know.
    Unknown,
}

impl EventType {
    /// Map Google's `eventType` value. Absent means [`EventType::Default`];
    /// an unrecognised value means [`EventType::Unknown`].
    pub fn from_google(value: Option<&str>) -> Self {
        match value {
            None => EventType::Default,
            Some("default") => EventType::Default,
            Some("focusTime") => EventType::FocusTime,
            Some("outOfOffice") => EventType::OutOfOffice,
            Some("workingLocation") => EventType::WorkingLocation,
            Some("birthday") => EventType::Birthday,
            Some("fromGmail") => EventType::FromGmail,
            Some(_) => EventType::Unknown,
        }
    }

    /// The stable string form, matching the Swift raw value.
    pub fn as_str(self) -> &'static str {
        match self {
            EventType::Default => "default",
            EventType::FocusTime => "focusTime",
            EventType::OutOfOffice => "outOfOffice",
            EventType::WorkingLocation => "workingLocation",
            EventType::Birthday => "birthday",
            EventType::FromGmail => "fromGmail",
            EventType::Unknown => "unknown",
        }
    }
}

/// The event status. Absent status is `confirmed`; an unrecognised value is `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventStatus {
    /// Confirmed.
    Confirmed,
    /// Tentative.
    Tentative,
    /// Cancelled. The caller must not alert on these.
    Cancelled,
    /// A status this build does not know.
    Unknown,
}

impl EventStatus {
    /// Map Google's `status` value. Absent means [`EventStatus::Confirmed`].
    pub fn from_google(value: Option<&str>) -> Self {
        match value {
            None => EventStatus::Confirmed,
            Some("confirmed") => EventStatus::Confirmed,
            Some("tentative") => EventStatus::Tentative,
            Some("cancelled") => EventStatus::Cancelled,
            Some(_) => EventStatus::Unknown,
        }
    }

    /// The stable string form, matching the Swift raw value.
    pub fn as_str(self) -> &'static str {
        match self {
            EventStatus::Confirmed => "confirmed",
            EventStatus::Tentative => "tentative",
            EventStatus::Cancelled => "cancelled",
            EventStatus::Unknown => "unknown",
        }
    }
}

/// The signed-in user's RSVP for an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Rsvp {
    /// Accepted.
    Accepted,
    /// Tentative.
    Tentative,
    /// Google's `needsAction`.
    NeedsAction,
    /// Declined.
    Declined,
    /// No self attendee, or an unrecognised response.
    Unknown,
}

impl Rsvp {
    /// Map Google's `responseStatus` of the self attendee.
    pub fn from_google(value: Option<&str>) -> Self {
        match value {
            Some("accepted") => Rsvp::Accepted,
            Some("tentative") => Rsvp::Tentative,
            Some("needsAction") => Rsvp::NeedsAction,
            Some("declined") => Rsvp::Declined,
            _ => Rsvp::Unknown,
        }
    }

    /// The stable string form, matching the Swift raw value.
    pub fn as_str(self) -> &'static str {
        match self {
            Rsvp::Accepted => "accepted",
            Rsvp::Tentative => "tentative",
            Rsvp::NeedsAction => "needsAction",
            Rsvp::Declined => "declined",
            Rsvp::Unknown => "unknown",
        }
    }
}

/// Whether an event occupies the user's time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Busy {
    /// Busy. Also the value used when `transparency` is absent.
    Busy,
    /// Free, from `transparency: "transparent"`.
    Free,
    /// Not used by the Google mapper; kept for stored records.
    Unknown,
}

impl Busy {
    /// Map Google's `transparency` value.
    pub fn from_google(value: Option<&str>) -> Self {
        match value {
            Some("transparent") => Busy::Free,
            _ => Busy::Busy,
        }
    }

    /// The stable string form, matching the Swift raw value.
    pub fn as_str(self) -> &'static str {
        match self {
            Busy::Busy => "busy",
            Busy::Free => "free",
            Busy::Unknown => "unknown",
        }
    }
}

/// One mapped Google event, with every field the Swift model keeps.
///
/// Use [`NormalizedEvent::to_meeting`] for the flat shared record. The extra
/// fields exist so callers can apply eligibility rules that [`Meeting`] cannot
/// express.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedEvent {
    /// The Google event id.
    pub id: String,
    /// The account the calendar belongs to.
    pub account: String,
    /// The account-scoped calendar id (`<account>::<calendar>`).
    pub calendar: String,
    /// Event title, `Untitled event` when Google sends none.
    pub title: String,
    /// Start in Unix seconds.
    pub start: i64,
    /// End in Unix seconds.
    pub end: i64,
    /// The IANA time zone reported for the start, else the end.
    pub time_zone: Option<String>,
    /// True for a `date`-only event.
    pub is_all_day: bool,
    /// The Google event type.
    pub event_type: EventType,
    /// The Google status.
    pub status: EventStatus,
    /// The signed-in user's RSVP.
    pub rsvp: Rsvp,
    /// Busy state from `transparency`.
    pub busy: Busy,
    /// The recurring series id, when the event is an instance.
    pub recurring_event_id: Option<String>,
    /// The iCalendar UID.
    pub ical_uid: Option<String>,
    /// Start of the instance this one replaces, in Unix seconds.
    pub original_start: Option<i64>,
    /// The first resource attendee name.
    pub meeting_room: Option<String>,
    /// The raw location field.
    pub location: Option<String>,
    /// The raw description field.
    pub description: Option<String>,
    /// Links built from `conferenceData` entry points, in payload order.
    pub conference_links: Vec<MeetingLink>,
    /// The Google Calendar web link, when it parses.
    pub html_link: Option<String>,
    /// Last update time in Unix seconds.
    pub updated_at: Option<i64>,
    /// Domain of the organizer's email.
    pub organizer_domain: Option<String>,
    /// Domains of the attendee emails, in payload order.
    pub attendee_domains: Vec<String>,
}

impl NormalizedEvent {
    /// True when Google reports the event as cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.status == EventStatus::Cancelled
    }

    /// Every meeting link for the event: conference metadata, then location,
    /// then description, de-duplicated and ordered by source.
    pub fn links(&self) -> Vec<MeetingLink> {
        links::identify_links(
            &self.conference_links,
            self.location.as_deref(),
            self.description.as_deref(),
        )
    }

    /// The best join URL, or `None` when no source yields one.
    pub fn join_url(&self) -> Option<String> {
        links::join_url(&self.links()).map(str::to_string)
    }

    /// The scoped occurrence identity used for [`Meeting::id`].
    pub fn occurrence_id(&self) -> String {
        occurrence_id(&self.account, &self.calendar, &self.id, self.original_start)
    }

    /// Flatten to the shared [`Meeting`] record.
    pub fn to_meeting(&self) -> Meeting {
        Meeting {
            id: self.occurrence_id(),
            account: self.account.clone(),
            calendar: self.calendar.clone(),
            title: self.title.clone(),
            start: self.start,
            end: self.end,
            join_url: self.join_url(),
        }
    }
}

/// Build the stable identity for one event occurrence.
///
/// The identity is scoped to account and calendar so the same Google event id in
/// two accounts cannot collide (account isolation), and it includes the original
/// start time of a recurring instance so two instances of one series differ.
/// The Swift app hashes the same components into `occ-v2:` keys; this readable
/// form is used instead because the engine has no hash dependency.
pub fn occurrence_id(
    account: &str,
    calendar: &str,
    event_id: &str,
    original_start: Option<i64>,
) -> String {
    let original = original_start
        .map(|seconds| seconds.to_string())
        .unwrap_or_else(|| "0".to_string());
    format!("google::{account}::{calendar}::{event_id}::{original}")
}

/// A decoded `events.list` page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventPage {
    /// The events in payload order.
    pub events: Vec<NormalizedEvent>,
    /// The token for the next page, when Google has more.
    pub next_page_token: Option<String>,
}

/// Decode one `events.list` payload.
///
/// `account` and `calendar` label every event; pass the account-scoped calendar
/// id from [`parse_calendar_list`] so ids stay unique across accounts.
pub fn parse_events(json: &str, account: &str, calendar: &str) -> Result<EventPage, CalendarError> {
    let EventsResponse {
        items,
        next_page_token,
    } = serde_json::from_str(json)?;
    let mut events = Vec::with_capacity(items.len());
    for event in items {
        match normalize_event(&event, account, calendar) {
            Some(normalized) => events.push(normalized),
            None if event.status.as_deref() == Some("cancelled") => continue,
            None => return Err(CalendarError::InvalidResponse),
        }
    }
    Ok(EventPage {
        events,
        next_page_token,
    })
}

/// Decode one `events.list` payload into shared [`Meeting`] records.
///
/// Cancelled events are dropped because [`Meeting`] has no status field. Use
/// [`parse_events`] when the caller needs to see the cancellation.
pub fn map_meetings(
    json: &str,
    account: &str,
    calendar: &str,
) -> Result<Vec<Meeting>, CalendarError> {
    let page = parse_events(json, account, calendar)?;
    Ok(page
        .events
        .into_iter()
        .filter(|event| !event.is_cancelled())
        .map(|event| event.to_meeting())
        .collect())
}

/// One calendar from `calendarList.list`, with the id scoped to its account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleCalendarSummary {
    /// The account-scoped id, `<account>::<calendar>`.
    pub id: String,
    /// The calendar id Google reports.
    pub source_calendar_id: String,
    /// The account the calendar belongs to.
    pub account: String,
    /// The display name of the account the calendar belongs to.
    pub account_display_name: String,
    /// `summaryOverride` when present, else `summary`, else `Kalender`.
    pub display_name: String,
    /// Whether Google marks this as the primary calendar.
    pub is_primary: bool,
    /// Whether the user has the calendar switched on, and it is not hidden.
    pub is_selected: bool,
    /// The Google background colour, when present.
    pub color_hex: Option<String>,
    /// The Google access role, when present.
    pub access_role: Option<String>,
}

/// A decoded `calendarList.list` page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarPage {
    /// The calendars in payload order.
    pub calendars: Vec<GoogleCalendarSummary>,
    /// The token for the next page, when Google has more.
    pub next_page_token: Option<String>,
}

/// Decode one `calendarList.list` payload.
///
/// `account` and `display_name` override the identity Google implies. Without
/// them the primary calendar's id and summary are used, falling back to the
/// first calendar, then to `google` / `Google Calendar`. A calendar entry
/// without a usable summary is labelled `Kalender`, never by its id.
pub fn parse_calendar_list(
    json: &str,
    account: Option<&str>,
    display_name: Option<&str>,
) -> Result<CalendarPage, CalendarError> {
    let CalendarListResponse {
        items,
        next_page_token,
    } = serde_json::from_str(json)?;
    // A blank calendar id would make the scoped id collide with every other
    // blank id, so the whole page is rejected rather than silently merged.
    if items.iter().any(|item| item.id.trim().is_empty()) {
        return Err(CalendarError::InvalidResponse);
    }
    let identity = items
        .iter()
        .find(|item| item.primary == Some(true))
        .or_else(|| items.first());
    let account = account
        .map(str::to_string)
        .or_else(|| identity.map(|item| item.id.clone()))
        .unwrap_or_else(|| "google".to_string());
    let account_display_name = display_name
        .map(str::to_string)
        .or_else(|| {
            identity
                .and_then(|item| item.summary.as_deref())
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "Google Calendar".to_string());

    let calendars = items
        .into_iter()
        .map(|item| {
            let display_name = item
                .summary_override
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| {
                    item.summary
                        .as_deref()
                        .filter(|value| !value.trim().is_empty())
                })
                .unwrap_or(UNTITLED_CALENDAR)
                .to_string();
            GoogleCalendarSummary {
                id: format!("{account}::{}", item.id),
                source_calendar_id: item.id.clone(),
                account: account.clone(),
                account_display_name: account_display_name.clone(),
                display_name,
                is_primary: item.primary.unwrap_or(false),
                is_selected: item.selected.unwrap_or(true) && !item.hidden,
                color_hex: item.background_color,
                access_role: item.access_role,
            }
        })
        .collect();

    Ok(CalendarPage {
        calendars,
        next_page_token,
    })
}

/// Whether a meeting overlaps the menu window `[now, window_end)`.
///
/// The end test is `end > now`, so a meeting that already started stays visible
/// until it ends and the user can still rejoin it. The start test is
/// `start < window_end`, so a meeting exactly at the window end is excluded.
pub fn is_in_window(meeting: &Meeting, now: i64, window_end: i64) -> bool {
    meeting.end > now && meeting.start < window_end
}

/// Filter and order the agenda for a window.
///
/// `allowed` decides which meetings the caller permits. For the menu pass the
/// account and calendar selection; for reminders pass full eligibility. The
/// result is ordered by start time, then by case-insensitive title, and borrows
/// from `meetings`.
pub fn visible_meetings(
    meetings: &[Meeting],
    now: i64,
    window_end: i64,
    allowed: impl Fn(&Meeting) -> bool,
) -> Vec<&Meeting> {
    let mut visible: Vec<&Meeting> = meetings
        .iter()
        .filter(|meeting| is_in_window(meeting, now, window_end) && allowed(meeting))
        .collect();
    sort_agenda(&mut visible);
    visible
}

/// The first future meeting in the window, ordered by start time.
///
/// A meeting that already started is skipped, so a long-running event never
/// hides the next one. `allowed` carries the caller's eligibility rules.
pub fn next_meeting(
    meetings: &[Meeting],
    now: i64,
    window_end: i64,
    allowed: impl Fn(&Meeting) -> bool,
) -> Option<&Meeting> {
    visible_meetings(meetings, now, window_end, allowed)
        .into_iter()
        .find(|meeting| meeting.start > now)
}

/// Order meetings in place by start time, then by case-insensitive title.
pub fn sort_agenda(meetings: &mut [&Meeting]) {
    meetings.sort_by(|lhs, rhs| {
        lhs.start
            .cmp(&rhs.start)
            .then_with(|| lhs.title.to_lowercase().cmp(&rhs.title.to_lowercase()))
    });
}

// --- Google payload shapes -------------------------------------------------

#[derive(Debug, Deserialize)]
struct EventsResponse {
    // Required: an absent or null array is malformed, even on a Google list
    // response. Only an explicit `"items": []` reads as an empty page.
    items: Vec<GoogleEvent>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoogleEvent {
    id: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(rename = "htmlLink", default)]
    html_link: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(rename = "eventType", default)]
    event_type: Option<String>,
    #[serde(rename = "iCalUID", default)]
    ical_uid: Option<String>,
    #[serde(rename = "recurringEventId", default)]
    recurring_event_id: Option<String>,
    #[serde(default)]
    start: Option<GoogleDateTime>,
    #[serde(default)]
    end: Option<GoogleDateTime>,
    #[serde(rename = "originalStartTime", default)]
    original_start_time: Option<GoogleDateTime>,
    #[serde(default)]
    organizer: Option<GooglePerson>,
    #[serde(default)]
    attendees: Option<Vec<GooglePerson>>,
    #[serde(rename = "conferenceData", default)]
    conference_data: Option<GoogleConferenceData>,
    #[serde(default)]
    transparency: Option<String>,
    #[serde(default)]
    updated: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoogleDateTime {
    #[serde(default)]
    date: Option<String>,
    #[serde(rename = "dateTime", default)]
    date_time: Option<String>,
    #[serde(rename = "timeZone", default)]
    time_zone: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GooglePerson {
    #[serde(default)]
    email: Option<String>,
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(rename = "responseStatus", default)]
    response_status: Option<String>,
    #[serde(rename = "self", default)]
    is_self: Option<bool>,
    #[serde(default)]
    resource: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct GoogleConferenceData {
    #[serde(rename = "entryPoints", default)]
    entry_points: Option<Vec<GoogleConferenceEntryPoint>>,
}

#[derive(Debug, Deserialize)]
struct GoogleConferenceEntryPoint {
    #[serde(rename = "entryPointType", default)]
    entry_point_type: Option<String>,
    #[serde(default)]
    uri: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CalendarListResponse {
    // Required: see [`EventsResponse::items`]. No kind-based relaxation.
    items: Vec<GoogleCalendarListItem>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoogleCalendarListItem {
    id: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(rename = "summaryOverride", default)]
    summary_override: Option<String>,
    #[serde(default)]
    primary: Option<bool>,
    #[serde(default)]
    selected: Option<bool>,
    #[serde(default)]
    hidden: bool,
    #[serde(rename = "backgroundColor", default)]
    background_color: Option<String>,
    #[serde(rename = "accessRole", default)]
    access_role: Option<String>,
}

// --- Mapping ---------------------------------------------------------------

/// The Swift mapper's title used when Google sends no summary.
const UNTITLED_TITLE: &str = "Untitled event";

/// The neutral label used when Google sends no calendar summary.
///
/// The calendar id must never become a display name: holiday, group and
/// opaque provider ids can leak account detail into shared surfaces.
const UNTITLED_CALENDAR: &str = "Kalender";

fn normalize_event(event: &GoogleEvent, account: &str, calendar: &str) -> Option<NormalizedEvent> {
    // A blank id would make every such event share one occurrence identity.
    if event.id.trim().is_empty() {
        return None;
    }
    let start = parse_event_date_time(event.start.as_ref()?)?;
    let end = parse_event_date_time(event.end.as_ref()?)?;
    // Compare resolved instants before truncating to the scheduler's whole seconds.
    if (end.seconds, end.subsec_nanos) < (start.seconds, start.subsec_nanos) {
        return None;
    }
    // An unresolvable origin must never become the absent-origin occurrence key.
    let origin = match &event.original_start_time {
        Some(value) => Some(parse_event_date_time(value)?),
        None => None,
    };

    let conference_links: Vec<MeetingLink> = event
        .conference_data
        .as_ref()
        .and_then(|data| data.entry_points.as_ref())
        .map(|entry_points| {
            entry_points
                .iter()
                .filter(|entry| entry.entry_point_type.as_deref() == Some("video"))
                .filter_map(|entry| entry.uri.as_deref())
                .filter_map(links::conference_link)
                .collect()
        })
        .unwrap_or_default();

    let rsvp = event
        .attendees
        .as_ref()
        .and_then(|attendees| {
            attendees
                .iter()
                .find(|attendee| attendee.is_self == Some(true))
        })
        .and_then(|attendee| Rsvp::from_google_opt(attendee.response_status.as_deref()));

    let meeting_room = event
        .attendees
        .as_ref()
        .and_then(|attendees| attendees.iter().find_map(room_name));

    let title = match event.summary.as_deref() {
        Some(summary) if !summary.is_empty() => summary.to_string(),
        _ => UNTITLED_TITLE.to_string(),
    };

    let mut normalized = NormalizedEvent {
        id: event.id.clone(),
        account: account.to_string(),
        calendar: calendar.to_string(),
        title,
        start: start.seconds,
        end: end.seconds,
        time_zone: start.time_zone.clone().or_else(|| end.time_zone.clone()),
        is_all_day: start.is_all_day || end.is_all_day,
        event_type: EventType::from_google(event.event_type.as_deref()),
        status: EventStatus::from_google(event.status.as_deref()),
        rsvp: rsvp.unwrap_or(Rsvp::Unknown),
        busy: Busy::from_google(event.transparency.as_deref()),
        recurring_event_id: event.recurring_event_id.clone(),
        ical_uid: event.ical_uid.clone(),
        original_start: origin.as_ref().map(|parsed| parsed.seconds),
        meeting_room,
        location: event.location.clone(),
        description: event.description.clone(),
        conference_links,
        html_link: event
            .html_link
            .as_deref()
            .and_then(links::normalize_web_url),
        updated_at: event.updated.as_deref().and_then(parse_rfc3339),
        organizer_domain: domain_from_email(
            event
                .organizer
                .as_ref()
                .and_then(|person| person.email.as_deref()),
        ),
        attendee_domains: event
            .attendees
            .as_ref()
            .map(|attendees| {
                attendees
                    .iter()
                    .filter_map(|attendee| domain_from_email(attendee.email.as_deref()))
                    .collect()
            })
            .unwrap_or_default(),
    };
    // The compatibility timestamp is whole seconds. Keep fractional recurrence
    // origins distinct across a Swift cache import and the first Google refresh.
    if let Some(origin) = origin.filter(|origin| origin.subsec_nanos != 0) {
        let reference = (origin.seconds - crate::import::REFERENCE_DATE_UNIX_SECONDS) as f64
            + f64::from(origin.subsec_nanos) / 1_000_000_000.0;
        normalized.original_start = Some(crate::import::unix_seconds(reference));
        normalized = crate::migration::schedule_event(&normalized, Some(reference));
    }
    Some(normalized)
}

impl Rsvp {
    /// `None` only when the self attendee has no `responseStatus`; an
    /// unrecognised value still yields [`Rsvp::Unknown`]. This mirrors the
    /// Swift `flatMap` plus `?? .unknown` sequence.
    fn from_google_opt(value: Option<&str>) -> Option<Self> {
        value.map(|value| Rsvp::from_google(Some(value)))
    }
}

/// One parsed Google date-time, keeping the sub-second part for identity.
///
/// [`crate::Meeting`] carries whole seconds, but a Swift cache import keeps
/// fractional recurrence origins in the scheduled id. Every date-time path
/// feeds this one type so an explicit offset and an offsetless IANA zone can
/// never disagree about the same instant.
struct ParsedDateTime {
    /// Unix seconds, truncated toward the past like [`DateTime::timestamp`].
    seconds: i64,
    /// Sub-second part, `0..1_000_000_000`.
    subsec_nanos: u32,
    /// True for a `date`-only event.
    is_all_day: bool,
    /// The IANA zone Google reported for this value, when present.
    time_zone: Option<String>,
}

/// Parse one Google date-time object.
fn parse_event_date_time(value: &GoogleDateTime) -> Option<ParsedDateTime> {
    if let Some(date_time) = value.date_time.as_deref() {
        let (seconds, subsec_nanos) = parse_date_time_exact(date_time, value.time_zone.as_deref())?;
        return Some(ParsedDateTime {
            seconds,
            subsec_nanos,
            is_all_day: false,
            time_zone: value.time_zone.clone(),
        });
    }
    if let Some(date) = value.date.as_deref() {
        if let Some(seconds) = parse_all_day_date(date) {
            return Some(ParsedDateTime {
                seconds,
                subsec_nanos: 0,
                is_all_day: true,
                time_zone: value.time_zone.clone(),
            });
        }
    }
    None
}

/// `(unix seconds, sub-second nanos)` for a `dateTime`, shared by both forms.
///
/// An explicit offset wins. Otherwise Google's offset is optional when
/// `timeZone` names the zone, so the wall-clock time is resolved through it.
/// Only an unambiguous local time resolves: a fall-back time that happens
/// twice and a spring-forward time that never happens are rejected rather than
/// guessed, and an unknown zone or malformed value yields `None`.
fn parse_date_time_exact(date_time: &str, time_zone: Option<&str>) -> Option<(i64, u32)> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(date_time) {
        return Some((parsed.timestamp(), parsed.timestamp_subsec_nanos()));
    }
    let naive = parse_naive_date_time(date_time)?;
    let timezone: Tz = time_zone?.parse().ok()?;
    match timezone.from_local_datetime(&naive) {
        LocalResult::Single(local) => Some((local.timestamp(), local.timestamp_subsec_nanos())),
        LocalResult::Ambiguous(_, _) | LocalResult::None => None,
    }
}

/// A strict `yyyy-MM-ddTHH:MM:SS` with an optional fractional second.
///
/// The value must carry no offset or zone designator: `Z`, `+02:00` and a
/// trailing space are all rejected, so an offset is never silently dropped.
/// Calendar dates and clock values are range-checked by chrono.
fn parse_naive_date_time(value: &str) -> Option<NaiveDateTime> {
    // Chrono permits variable-width components and leap seconds. Preserve the
    // stricter wall-clock shape before delegating range and fraction parsing.
    let wall = value.get(..19)?;
    for (byte, pattern) in wall.bytes().zip(b"0000-00-00T00:00:00") {
        if !(*pattern == b'0' && byte.is_ascii_digit() || byte == *pattern) {
            return None;
        }
    }
    if wall.ends_with(":60") || value.ends_with('.') {
        return None;
    }
    NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f").ok()
}

fn parse_rfc3339(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp())
}

/// A strict `yyyy-MM-dd` read as UTC midnight.
fn parse_all_day_date(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let digits_are_ascii =
        |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    if !digits_are_ascii(0..4) || !digits_are_ascii(5..7) || !digits_are_ascii(8..10) {
        return None;
    }
    let year: i32 = value[0..4].parse().ok()?;
    let month: u32 = value[5..7].parse().ok()?;
    let day: u32 = value[8..10].parse().ok()?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp())
}

fn domain_from_email(email: Option<&str>) -> Option<String> {
    let email = email?;
    if email.is_empty() {
        return None;
    }
    match email.rsplit_once('@') {
        Some((_, domain)) => Some(domain.to_string()),
        // Swift's `split(separator: "@").last` keeps a string without `@`.
        None => Some(email.to_string()),
    }
}

fn room_name(attendee: &GooglePerson) -> Option<String> {
    if attendee.resource != Some(true) {
        return None;
    }
    if let Some(display_name) = attendee.display_name.as_deref().map(str::trim) {
        if !display_name.is_empty() {
            return Some(display_name.to_string());
        }
    }
    if let Some(email) = attendee.email.as_deref().map(str::trim) {
        if !email.is_empty() {
            return Some(email.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::{LinkKind, LinkSource};

    /// Mirrors `Tests/Fixtures/google-events.json` in the Swift package.
    const EVENTS_FIXTURE: &str = r#"{
      "items": [
        {
          "id": "event-1",
          "status": "confirmed",
          "htmlLink": "https://calendar.google.com/event?eid=1",
          "summary": "Recurring Meet",
          "description": "body",
          "eventType": "default",
          "iCalUID": "ical-1",
          "recurringEventId": "series-1",
          "start": {"dateTime": "2026-05-22T10:00:00Z", "timeZone": "UTC"},
          "end": {"dateTime": "2026-05-22T10:30:00Z", "timeZone": "UTC"},
          "originalStartTime": {"dateTime": "2026-05-22T10:00:00Z", "timeZone": "UTC"},
          "organizer": {"email": "host@example.com"},
          "attendees": [
            {"email": "me@example.com", "responseStatus": "accepted", "self": true},
            {"email": "ber-room@example.com", "displayName": "BER - R99 - Boardroom", "resource": true}
          ],
          "conferenceData": {"entryPoints": [{"entryPointType": "video", "uri": "https://meet.google.com/abc-defg-hij"}]},
          "updated": "2026-05-21T09:00:00Z"
        },
        {
          "id": "event-2",
          "status": "confirmed",
          "summary": "Focus",
          "eventType": "focusTime",
          "transparency": "transparent",
          "start": {"date": "2026-05-23"},
          "end": {"date": "2026-05-24"}
        },
        {
          "id": "event-3",
          "status": "cancelled",
          "summary": "Cancelled",
          "eventType": "default",
          "start": {"dateTime": "2026-05-22T12:00:00Z"},
          "end": {"dateTime": "2026-05-22T12:30:00Z"}
        }
      ]
    }"#;

    fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
        NaiveDate::from_ymd_opt(year, month, day)
            .expect("valid date")
            .and_hms_opt(hour, minute, 0)
            .expect("valid time")
            .and_utc()
            .timestamp()
    }

    fn meeting(id: &str, calendar: &str, title: &str, start: i64, end: i64) -> Meeting {
        Meeting {
            id: id.to_string(),
            account: "acct".to_string(),
            calendar: calendar.to_string(),
            title: title.to_string(),
            start,
            end,
            join_url: None,
        }
    }

    #[test]
    fn maps_event_types_rsvp_all_day_free_conference_and_recurrence() {
        let page = parse_events(EVENTS_FIXTURE, "acct", "acct::primary").expect("mapped page");

        assert_eq!(page.next_page_token, None);
        assert_eq!(page.events.len(), 3);

        let first = &page.events[0];
        assert_eq!(first.event_type, EventType::Default);
        assert_eq!(first.rsvp, Rsvp::Accepted);
        assert_eq!(
            first.conference_links.first().map(|link| link.kind),
            Some(LinkKind::GoogleMeet)
        );
        assert_eq!(first.recurring_event_id.as_deref(), Some("series-1"));
        assert_eq!(first.meeting_room.as_deref(), Some("BER - R99 - Boardroom"));
        assert_eq!(first.title, "Recurring Meet");
        assert_eq!(first.start, utc(2026, 5, 22, 10, 0));
        assert_eq!(first.end, utc(2026, 5, 22, 10, 30));
        assert_eq!(first.time_zone.as_deref(), Some("UTC"));
        assert_eq!(first.original_start, Some(utc(2026, 5, 22, 10, 0)));
        assert_eq!(first.organizer_domain.as_deref(), Some("example.com"));
        assert_eq!(first.attendee_domains, vec!["example.com", "example.com"]);
        assert_eq!(first.updated_at, Some(utc(2026, 5, 21, 9, 0)));
        assert_eq!(
            first.html_link.as_deref(),
            Some("https://calendar.google.com/event?eid=1")
        );

        let second = &page.events[1];
        assert!(second.is_all_day);
        assert_eq!(second.busy, Busy::Free);
        assert_eq!(second.event_type, EventType::FocusTime);
        assert_eq!(second.start, utc(2026, 5, 23, 0, 0));
        assert_eq!(second.end, utc(2026, 5, 24, 0, 0));

        let third = &page.events[2];
        assert!(third.is_cancelled());
        assert_eq!(third.rsvp, Rsvp::Unknown);
        assert!(third.conference_links.is_empty());
    }

    #[test]
    fn map_meetings_drops_cancelled_events_and_keeps_the_join_url() {
        let meetings =
            map_meetings(EVENTS_FIXTURE, "acct", "acct::primary").expect("mapped meetings");

        assert_eq!(meetings.len(), 2);
        assert_eq!(
            meetings[0].join_url.as_deref(),
            Some("https://meet.google.com/abc-defg-hij")
        );
        assert_eq!(meetings[0].account, "acct");
        assert_eq!(meetings[0].calendar, "acct::primary");
        assert_eq!(
            meetings[0].id,
            "google::acct::acct::primary::event-1::1779444000"
        );
        assert_eq!(meetings[1].join_url, None);
    }

    #[test]
    fn conference_metadata_beats_a_description_link() {
        let json = r#"{
          "items": [{
            "id": "mixed",
            "summary": "Mixed",
            "start": {"dateTime": "2026-05-22T10:00:00Z"},
            "end": {"dateTime": "2026-05-22T10:30:00Z"},
            "description": "Backup: https://zoom.us/j/999",
            "location": "Room 4",
            "conferenceData": {"entryPoints": [{"entryPointType": "video", "uri": "https://meet.google.com/abc-defg-hij"}]}
          }]
        }"#;

        let event = &parse_events(json, "acct", "acct::primary")
            .expect("mapped")
            .events[0];
        assert_eq!(
            event.join_url().as_deref(),
            Some("https://meet.google.com/abc-defg-hij")
        );
        assert_eq!(event.links().len(), 2);
        assert_eq!(event.links()[1].source, LinkSource::Description);
    }

    #[test]
    fn empty_and_missing_summaries_fall_back_to_the_untitled_title() {
        let json = r#"{
          "items": [
            {"id": "empty", "summary": "", "start": {"dateTime": "2026-05-22T10:00:00Z"}, "end": {"dateTime": "2026-05-22T10:30:00Z"}},
            {"id": "missing", "start": {"dateTime": "2026-05-22T11:00:00Z"}, "end": {"dateTime": "2026-05-22T11:30:00Z"}}
          ]
        }"#;

        let page = parse_events(json, "acct", "acct::primary").expect("mapped");
        assert_eq!(page.events[0].title, "Untitled event");
        assert_eq!(page.events[1].title, "Untitled event");
    }

    #[test]
    fn an_unmappable_event_fails_the_page_unless_it_is_cancelled() {
        let broken =
            r#"{"items": [{"id": "broken", "summary": "Broken", "start": {"dateTime": "nope"}}]}"#;
        assert!(matches!(
            parse_events(broken, "acct", "acct::primary"),
            Err(CalendarError::InvalidResponse)
        ));

        let cancelled = r#"{"items": [{"id": "gone", "status": "cancelled"}]}"#;
        let page =
            parse_events(cancelled, "acct", "acct::primary").expect("cancelled event is skipped");
        assert!(page.events.is_empty());
    }

    #[test]
    fn a_payload_without_an_explicit_items_array_is_a_decode_error() {
        // A missing or null array is malformed even when the Google kind is
        // present. Only an explicit `"items": []` reads as an empty page.
        for json in [
            "{}",
            r#"{"kind":"calendar#events"}"#,
            r#"{"kind":"calendar#events","items":null}"#,
        ] {
            assert!(
                matches!(
                    parse_events(json, "acct", "acct::primary"),
                    Err(CalendarError::Decode(_))
                ),
                "{json}"
            );
        }
    }

    #[test]
    fn all_day_and_timed_boundaries_are_read_in_utc() {
        let json = r#"{
          "items": [{
            "id": "all-day",
            "start": {"date": "2026-05-23", "timeZone": "Europe/Berlin"},
            "end": {"date": "2026-05-24"}
          }]
        }"#;

        let event = &parse_events(json, "acct", "acct::primary")
            .expect("mapped")
            .events[0];
        assert!(event.is_all_day);
        assert_eq!(event.start, utc(2026, 5, 23, 0, 0));
        assert_eq!(event.end, utc(2026, 5, 24, 0, 0));
        assert_eq!(event.time_zone.as_deref(), Some("Europe/Berlin"));
    }

    #[test]
    fn malformed_all_day_dates_are_rejected() {
        assert_eq!(
            parse_all_day_date("2026-05-23"),
            Some(utc(2026, 5, 23, 0, 0))
        );
        assert_eq!(parse_all_day_date("2026-5-23"), None);
        assert_eq!(parse_all_day_date("2026-05-23T00:00:00Z"), None);
        assert_eq!(parse_all_day_date("2026-02-30"), None);
        assert_eq!(parse_all_day_date(""), None);
    }

    #[test]
    fn rsvp_comes_from_the_self_attendee_only() {
        let json = r#"{
          "items": [
            {"id": "a", "start": {"dateTime": "2026-05-22T10:00:00Z"}, "end": {"dateTime": "2026-05-22T10:30:00Z"},
             "attendees": [{"email": "other@example.com", "responseStatus": "accepted"},
                           {"email": "me@example.com", "responseStatus": "needsAction", "self": true}]},
            {"id": "b", "start": {"dateTime": "2026-05-22T11:00:00Z"}, "end": {"dateTime": "2026-05-22T11:30:00Z"},
             "attendees": [{"email": "me@example.com", "self": true}]},
            {"id": "c", "start": {"dateTime": "2026-05-22T12:00:00Z"}, "end": {"dateTime": "2026-05-22T12:30:00Z"},
             "attendees": [{"email": "me@example.com", "responseStatus": "declined", "self": true}]},
            {"id": "d", "start": {"dateTime": "2026-05-22T13:00:00Z"}, "end": {"dateTime": "2026-05-22T13:30:00Z"}}
          ]
        }"#;

        let page = parse_events(json, "acct", "acct::primary").expect("mapped");
        assert_eq!(page.events[0].rsvp, Rsvp::NeedsAction);
        assert_eq!(page.events[1].rsvp, Rsvp::Unknown);
        assert_eq!(page.events[2].rsvp, Rsvp::Declined);
        assert_eq!(page.events[3].rsvp, Rsvp::Unknown);
    }

    #[test]
    fn event_type_and_status_fall_back_as_google_does() {
        let json = r#"{
          "items": [
            {"id": "a", "start": {"dateTime": "2026-05-22T10:00:00Z"}, "end": {"dateTime": "2026-05-22T10:30:00Z"}},
            {"id": "b", "eventType": "outOfOffice", "status": "tentative",
             "start": {"dateTime": "2026-05-22T11:00:00Z"}, "end": {"dateTime": "2026-05-22T11:30:00Z"}},
            {"id": "c", "eventType": "birthday", "status": "weird",
             "start": {"dateTime": "2026-05-22T12:00:00Z"}, "end": {"dateTime": "2026-05-22T12:30:00Z"}}
          ]
        }"#;

        let page = parse_events(json, "acct", "acct::primary").expect("mapped");
        assert_eq!(page.events[0].event_type, EventType::Default);
        assert_eq!(page.events[0].status, EventStatus::Confirmed);
        assert_eq!(page.events[0].busy, Busy::Busy);
        assert_eq!(page.events[1].event_type, EventType::OutOfOffice);
        assert_eq!(page.events[1].status, EventStatus::Tentative);
        assert_eq!(page.events[2].event_type, EventType::Birthday);
        assert_eq!(page.events[2].status, EventStatus::Unknown);
    }

    #[test]
    fn meeting_room_prefers_a_non_blank_display_name_then_the_email() {
        let json = r#"{
          "items": [
            {"id": "a", "start": {"dateTime": "2026-05-22T10:00:00Z"}, "end": {"dateTime": "2026-05-22T10:30:00Z"},
             "attendees": [{"email": "room@example.com", "displayName": "   ", "resource": true}]},
            {"id": "b", "start": {"dateTime": "2026-05-22T11:00:00Z"}, "end": {"dateTime": "2026-05-22T11:30:00Z"},
             "attendees": [{"email": " room@example.com ", "resource": true},
                           {"email": "me@example.com", "displayName": "Person"}]}
          ]
        }"#;

        let page = parse_events(json, "acct", "acct::primary").expect("mapped");
        assert_eq!(
            page.events[0].meeting_room.as_deref(),
            Some("room@example.com")
        );
        assert_eq!(
            page.events[1].meeting_room.as_deref(),
            Some("room@example.com")
        );
    }

    #[test]
    fn domains_keep_an_email_without_an_at_sign() {
        assert_eq!(
            domain_from_email(Some("host@example.com")),
            Some("example.com".into())
        );
        assert_eq!(
            domain_from_email(Some("host.example.com")),
            Some("host.example.com".into())
        );
        assert_eq!(domain_from_email(Some("")), None);
        assert_eq!(domain_from_email(None), None);
    }

    #[test]
    fn calendar_ids_are_scoped_by_account() {
        let json = r##"{
          "items": [
            {"id": "first@example.com", "summary": "First Account", "primary": true, "selected": true, "backgroundColor": "#0A84FF"},
            {"id": "team-calendar@example.com", "summary": "Team Calendar", "hidden": false}
          ]
        }"##;

        let page = parse_calendar_list(json, None, None).expect("mapped calendars");

        assert_eq!(page.next_page_token, None);
        assert_eq!(
            page.calendars
                .iter()
                .map(|calendar| calendar.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "first@example.com::first@example.com",
                "first@example.com::team-calendar@example.com"
            ]
        );
        assert!(page
            .calendars
            .iter()
            .all(|calendar| calendar.account == "first@example.com"));
        assert_eq!(page.calendars[0].display_name, "First Account");
        assert_eq!(page.calendars[0].color_hex.as_deref(), Some("#0A84FF"));
        assert_eq!(
            page.calendars[1].source_calendar_id,
            "team-calendar@example.com"
        );
    }

    #[test]
    fn calendar_selection_honours_google_and_fails_safe_when_absent() {
        let json = r#"{
          "items": [
            {"id": "shown@example.com", "summary": "Shown", "primary": true, "selected": true},
            {"id": "unchecked@example.com", "summary": "Unchecked in Google UI", "selected": false},
            {"id": "unspecified@example.com", "summary": "No selected field"},
            {"id": "hidden@example.com", "summary": "Hidden", "selected": true, "hidden": true}
          ]
        }"#;

        let page = parse_calendar_list(json, None, None).expect("mapped calendars");
        let selection: Vec<(&str, bool)> = page
            .calendars
            .iter()
            .map(|calendar| (calendar.source_calendar_id.as_str(), calendar.is_selected))
            .collect();

        // Absent flags fail safe toward protection: extra alerts beat missed meetings.
        assert_eq!(
            selection,
            vec![
                ("shown@example.com", true),
                ("unchecked@example.com", false),
                ("unspecified@example.com", true),
                ("hidden@example.com", false)
            ]
        );
    }

    #[test]
    fn calendar_list_honours_a_supplied_identity_and_summary_override() {
        let json = r#"{"items": [{"id": "primary", "summary": "Summary", "summaryOverride": "Override", "accessRole": "freeBusyReader"}]}"#;

        let page = parse_calendar_list(json, Some("acct"), Some("Work")).expect("mapped");

        assert_eq!(page.calendars[0].id, "acct::primary");
        assert_eq!(page.calendars[0].display_name, "Override");
        assert_eq!(
            page.calendars[0].access_role.as_deref(),
            Some("freeBusyReader")
        );
        assert!(page.calendars[0].is_selected);
    }

    #[test]
    fn an_empty_calendar_list_falls_back_to_a_google_identity() {
        let page = parse_calendar_list(r#"{"items": []}"#, None, None).expect("mapped");

        assert!(page.calendars.is_empty());
    }

    #[test]
    fn calendar_list_without_an_explicit_items_array_is_a_decode_error() {
        for json in [
            "{}",
            r#"{"kind":"calendar#calendarList"}"#,
            r#"{"kind":"calendar#calendarList","items":null}"#,
        ] {
            assert!(
                matches!(
                    parse_calendar_list(json, None, None),
                    Err(CalendarError::Decode(_))
                ),
                "{json}"
            );
        }
    }

    #[test]
    fn menu_window_keeps_running_meetings_and_excludes_the_boundary() {
        let now = utc(2026, 5, 22, 10, 0);
        let window_end = now + 2 * 60 * 60;
        let in_progress = meeting("in-progress", "primary", "In progress", now - 60, now + 30);
        let ended = meeting("ended", "primary", "Ended", now - 3600, now - 1800);
        let inside = meeting("inside", "primary", "Inside", now + 60, now + 120);
        let boundary = meeting(
            "boundary",
            "primary",
            "Boundary",
            window_end,
            window_end + 600,
        );
        let ends_now = meeting("ends-now", "primary", "Ends now", now - 600, now);

        let meetings = [inside, ended, boundary, in_progress, ends_now];

        let visible = visible_meetings(&meetings, now, window_end, |_| true);

        assert_eq!(
            visible
                .iter()
                .map(|meeting| meeting.id.as_str())
                .collect::<Vec<_>>(),
            vec!["in-progress", "inside"]
        );
    }

    #[test]
    fn selection_isolates_accounts_and_unselected_calendars() {
        let now = utc(2026, 5, 22, 10, 0);
        let window_end = now + 3600;
        let mut first = meeting("first", "acct-a::primary", "First", now + 60, now + 120);
        first.account = "acct-a".to_string();
        let mut other_account = meeting(
            "other-account",
            "acct-b::primary",
            "Other account",
            now + 90,
            now + 150,
        );
        other_account.account = "acct-b".to_string();
        let unselected = meeting(
            "unselected",
            "acct-a::team",
            "Unselected",
            now + 120,
            now + 180,
        );

        let meetings = [first, other_account, unselected];

        let visible = visible_meetings(&meetings, now, window_end, |meeting| {
            meeting.account == "acct-a" && meeting.calendar == "acct-a::primary"
        });

        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, "first");
    }

    #[test]
    fn agenda_orders_by_start_then_case_insensitive_title() {
        let now = utc(2026, 5, 22, 10, 0);
        let window_end = now + 24 * 3600;
        let start = now + 60;
        let beta = meeting("beta", "primary", "beta", start, start + 600);
        let alpha = meeting("alpha", "primary", "Alpha", start, start + 600);
        let later = meeting("later", "primary", "Later", start + 60, start + 660);

        let meetings = [beta, later, alpha];

        let visible = visible_meetings(&meetings, now, window_end, |_| true);

        assert_eq!(
            visible
                .iter()
                .map(|meeting| meeting.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta", "later"]
        );
    }

    #[test]
    fn next_meeting_skips_running_and_excluded_events() {
        let now = utc(2026, 5, 22, 10, 0);
        let window_end = now + 4 * 3600;
        let ended = meeting("ended", "primary", "Ended", now - 600, now - 1);
        let in_progress = meeting("in-progress", "primary", "In progress", now - 60, now + 60);
        let later = meeting("later", "primary", "Later", now + 120, now + 180);

        let meetings = [later, ended, in_progress];

        let next = next_meeting(&meetings, now, window_end, |_| true);

        assert_eq!(next.map(|meeting| meeting.id.as_str()), Some("later"));
    }

    #[test]
    fn next_meeting_honours_the_allowed_predicate() {
        let now = utc(2026, 5, 22, 10, 0);
        let window_end = now + 4 * 3600;
        let all_day = meeting("all-day", "primary", "All day", now, now + 24 * 3600);
        let timed = meeting("timed", "primary", "Timed", now + 3600, now + 3900);

        let meetings = [all_day, timed];

        let next = next_meeting(&meetings, now, window_end, |meeting| {
            meeting.id != "all-day"
        });

        assert_eq!(next.map(|meeting| meeting.id.as_str()), Some("timed"));
    }

    #[test]
    fn next_meeting_is_none_when_nothing_is_visible() {
        let now = utc(2026, 5, 22, 10, 0);

        assert!(next_meeting(&[], now, now + 3600, |_| true).is_none());
    }

    #[test]
    fn occurrence_ids_differ_per_instance_and_per_calendar() {
        assert_ne!(
            occurrence_id("acct", "acct::primary", "event", Some(100)),
            occurrence_id("acct", "acct::primary", "event", Some(200))
        );
        assert_ne!(
            occurrence_id("acct-a", "acct-a::primary", "event", None),
            occurrence_id("acct-b", "acct-b::primary", "event", None)
        );
        assert_eq!(
            occurrence_id("acct", "acct::primary", "event", None),
            "google::acct::acct::primary::event::0"
        );
    }

    #[test]
    fn conference_entry_points_must_be_video_and_classifiable() {
        let json = r#"{
          "items": [{
            "id": "entries",
            "start": {"dateTime": "2026-05-22T10:00:00Z"},
            "end": {"dateTime": "2026-05-22T10:30:00Z"},
            "conferenceData": {"entryPoints": [
              {"entryPointType": "phone", "uri": "tel:+4930123456"},
              {"entryPointType": "video", "uri": "https://example.com/docs"},
              {"entryPointType": "video", "uri": "https://zoom.us/j/123"}
            ]}
          }]
        }"#;

        let event = &parse_events(json, "acct", "acct::primary")
            .expect("mapped")
            .events[0];

        assert_eq!(event.conference_links.len(), 1);
        assert_eq!(event.conference_links[0].url, "https://zoom.us/j/123");
        assert_eq!(event.join_url().as_deref(), Some("https://zoom.us/j/123"));
    }

    #[test]
    fn every_offset_form_of_one_instant_maps_to_one_timestamp() {
        let expected = utc(2026, 5, 22, 10, 0);
        for date_time in [
            "2026-05-22T10:00:00Z",
            "2026-05-22T10:00:00.000Z",
            "2026-05-22T10:00:00.999Z",
            "2026-05-22T10:00:00+00:00",
            "2026-05-22T12:00:00+02:00",
            "2026-05-22T03:00:00-07:00",
        ] {
            let json = format!(
                r#"{{"items":[{{"id":"instant","start":{{"dateTime":"{date_time}"}},"end":{{"dateTime":"{date_time}"}}}}]}}"#
            );

            let page = parse_events(&json, "acct", "acct::primary").expect("mapped instant");

            assert_eq!(page.events[0].start, expected, "{date_time}");
            assert!(!page.events[0].is_all_day, "{date_time}");
        }
    }

    #[test]
    fn a_date_time_without_an_offset_is_never_guessed() {
        // Swift's ISO 8601 parser requires an offset, and so does this one: a page
        // with such an event fails instead of inventing a zone. A cancelled event
        // without usable times is still skipped rather than fatal.
        let naive = r#"{"items":[{"id":"naive","start":{"dateTime":"2026-05-22T10:00:00"},"end":{"dateTime":"2026-05-22T11:00:00"}}]}"#;
        let cancelled = r#"{"items":[{"id":"gone","status":"cancelled","start":{"dateTime":"2026-05-22T10:00:00"}}]}"#;

        assert!(matches!(
            parse_events(naive, "acct", "acct::primary"),
            Err(CalendarError::InvalidResponse)
        ));
        assert!(parse_events(cancelled, "acct", "acct::primary")
            .expect("cancelled event is skipped")
            .events
            .is_empty());
    }

    #[test]
    fn all_day_dates_are_utc_midnight_and_accept_only_the_date_form() {
        for (date, (year, month, day)) in [
            ("2026-05-23", (2026, 5, 23)),
            ("2028-02-29", (2028, 2, 29)),
            ("1999-12-31", (1999, 12, 31)),
        ] {
            assert_eq!(
                parse_all_day_date(date),
                Some(utc(year, month, day, 0, 0)),
                "{date}"
            );
        }
        for invalid in [
            "2026-5-23",
            "2026-05-23 ",
            "2026-05-23T00:00:00Z",
            "2026-05-23Z",
            "2026-02-30",
            "",
        ] {
            assert_eq!(parse_all_day_date(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn a_mixed_day_and_timed_event_is_all_day_and_keeps_both_instants() {
        let json = r#"{"items":[{"id":"mixed","start":{"date":"2026-05-22"},"end":{"dateTime":"2026-05-22T12:00:00Z"}}]}"#;

        let event = &parse_events(json, "acct", "acct::primary")
            .expect("mapped")
            .events[0];

        assert!(event.is_all_day);
        assert_eq!(event.start, utc(2026, 5, 22, 0, 0));
        assert_eq!(event.end, utc(2026, 5, 22, 12, 0));
    }

    #[test]
    fn the_start_time_zone_wins_and_the_end_fills_in() {
        let json = r#"{"items":[
            {"id":"both","start":{"dateTime":"2026-05-22T10:00:00Z","timeZone":"Europe/Berlin"},"end":{"dateTime":"2026-05-22T11:00:00Z","timeZone":"America/New_York"}},
            {"id":"end-only","start":{"dateTime":"2026-05-22T10:00:00Z"},"end":{"dateTime":"2026-05-22T11:00:00Z","timeZone":"America/New_York"}}
        ]}"#;

        let page = parse_events(json, "acct", "acct::primary").expect("mapped");

        assert_eq!(page.events[0].time_zone.as_deref(), Some("Europe/Berlin"));
        assert_eq!(
            page.events[1].time_zone.as_deref(),
            Some("America/New_York")
        );
    }

    #[test]
    fn an_all_day_original_start_keeps_the_instance_identity() {
        let json = r#"{"items":[{"id":"series-2026","summary":"Weekly",
            "recurringEventId":"series",
            "start":{"dateTime":"2026-05-22T10:00:00Z"},
            "end":{"dateTime":"2026-05-22T11:00:00Z"},
            "originalStartTime":{"date":"2026-05-22"}}]}"#;

        let event = &parse_events(json, "acct", "acct::primary")
            .expect("mapped")
            .events[0];

        assert_eq!(event.original_start, Some(utc(2026, 5, 22, 0, 0)));
        assert_eq!(
            event.occurrence_id(),
            format!(
                "google::acct::acct::primary::series-2026::{}",
                utc(2026, 5, 22, 0, 0)
            )
        );
    }

    #[test]
    fn next_page_tokens_are_passed_through() {
        let json = r#"{"items": [], "nextPageToken": "page-2"}"#;

        assert_eq!(
            parse_events(json, "acct", "acct::primary")
                .expect("page")
                .next_page_token
                .as_deref(),
            Some("page-2")
        );
    }

    /// A real empty `events.list` response: Google omits `items` entirely.
    const EMPTY_EVENTS_PAGE: &str = r#"{
      "kind": "calendar#events",
      "etag": "\"p32o8u1r2m3s4t5v6w7x8y9z\"",
      "summary": "david@example.com",
      "description": "Synthetic account",
      "updated": "2026-12-22T08:00:00.000Z",
      "timeZone": "Europe/Berlin",
      "accessRole": "owner",
      "defaultReminders": [{"method": "popup", "minutes": 10}],
      "nextSyncToken": "CPDAlpqX6sK1uDoSAggA"
    }"#;

    /// Synthetic `calendarList.list` page with Google resource fields.
    const CALENDAR_LIST_PAGE: &str = r##"{
      "kind": "calendar#calendarList",
      "etag": "\"p33o8u1r2m3s4t5v6w7x8y9z\"",
      "nextSyncToken": "CPDAlpqX6sK1uDoSAggB",
      "items": [
        {
          "kind": "calendar#calendarListEntry",
          "etag": "\"p34o8u1r2m3s4t5v6w7x8y9z\"",
          "id": "david@example.com",
          "summary": "david@example.com",
          "timeZone": "Europe/Berlin",
          "colorId": "1",
          "backgroundColor": "#ac725e",
          "foregroundColor": "#1d1d1d",
          "selected": true,
          "accessRole": "owner",
          "defaultReminders": [{"method": "popup", "minutes": 10}],
          "primary": true
        },
        {
          "kind": "calendar#calendarListEntry",
          "id": "en.german#holiday@group.v.calendar.google.com",
          "summary": "Feiertage in Deutschland",
          "timeZone": "Europe/Berlin",
          "colorId": "8",
          "backgroundColor": "#16a765",
          "foregroundColor": "#1d1d1d",
          "selected": false,
          "accessRole": "reader"
        },
        {
          "kind": "calendar#calendarListEntry",
          "id": "team@group.calendar.google.com",
          "summary": "Team",
          "timeZone": "Europe/Berlin",
          "hidden": true,
          "selected": true,
          "accessRole": "writer"
        }
      ]
    }"##;

    /// Synthetic `events.list` page. The start and end have no offset because the
    /// `timeZone` field carries the zone, which Google allows.
    const EVENTS_PAGE: &str = r##"{
      "kind": "calendar#events",
      "etag": "\"p35o8u1r2m3s4t5v6w7x8y9z\"",
      "summary": "david@example.com",
      "updated": "2026-12-22T08:00:00.000Z",
      "timeZone": "Europe/Berlin",
      "accessRole": "owner",
      "defaultReminders": [{"method": "popup", "minutes": 10}],
      "nextPageToken": "page-2",
      "items": [
        {
          "kind": "calendar#event",
          "etag": "\"p36o8u1r2m3s4t5v6w7x8y9z\"",
          "id": "_60q30c1g60o30e1i60o4ac1g60rj8gpl",
          "status": "confirmed",
          "htmlLink": "https://www.google.com/calendar/event?eid=NjBxMzBjMWc2MG8zMGUxaTYwbzRhYzFnNjByajhncGw",
          "created": "2026-12-01T09:00:00.000Z",
          "updated": "2026-12-20T17:30:00.000Z",
          "summary": "Weekly sync",
          "description": "Agenda: https://example.com/notes",
          "location": "BER - R99 - Boardroom",
          "creator": {"email": "david@example.com", "self": true},
          "organizer": {"email": "david@example.com", "self": true},
          "start": {"dateTime": "2026-12-22T10:00:00", "timeZone": "Europe/Berlin"},
          "end": {"dateTime": "2026-12-22T10:30:00", "timeZone": "Europe/Berlin"},
          "recurringEventId": "_60q30c1g60o30e1i60o4ac1g60rj8gpl_20261222T090000Z",
          "originalStartTime": {"dateTime": "2026-12-22T10:00:00", "timeZone": "Europe/Berlin"},
          "iCalUID": "abc123@google.com",
          "sequence": 0,
          "attendees": [
            {"email": "david@example.com", "self": true, "responseStatus": "accepted"},
            {"email": "ber-r99@resource.calendar.google.com", "displayName": "BER - R99 - Boardroom", "resource": true, "responseStatus": "accepted"}
          ],
          "conferenceData": {
            "entryPoints": [{"entryPointType": "video", "uri": "https://meet.google.com/abc-defg-hij", "label": "meet.google.com/abc-defg-hij"}],
            "conferenceId": "abc-defg-hij",
            "conferenceSolution": {"key": {"type": "hangoutsMeet"}, "name": "Google Meet"}
          },
          "eventType": "default",
          "transparency": "opaque"
        }
      ]
    }"##;

    #[test]
    fn an_events_page_without_items_is_rejected_despite_the_google_kind() {
        assert!(matches!(
            parse_events(EMPTY_EVENTS_PAGE, "acct", "acct::primary"),
            Err(CalendarError::Decode(_))
        ));
    }

    #[test]
    fn a_calendar_list_page_keeps_valid_ids_scoping_selection_and_colours() {
        let page = parse_calendar_list(CALENDAR_LIST_PAGE, None, None).expect("calendar list");

        assert_eq!(page.next_page_token, None);
        assert_eq!(page.calendars.len(), 3);
        assert!(page
            .calendars
            .iter()
            .all(|calendar| calendar.account == "david@example.com"));
        assert_eq!(page.calendars[0].id, "david@example.com::david@example.com");
        assert_eq!(
            page.calendars[1].source_calendar_id,
            "en.german#holiday@group.v.calendar.google.com"
        );
        assert_eq!(
            page.calendars[1].id,
            "david@example.com::en.german#holiday@group.v.calendar.google.com"
        );
        assert_eq!(page.calendars[1].display_name, "Feiertage in Deutschland");
        assert!(!page.calendars[1].is_selected);
        assert_eq!(page.calendars[1].access_role.as_deref(), Some("reader"));
        assert_eq!(page.calendars[1].color_hex.as_deref(), Some("#16a765"));
        assert_eq!(page.calendars[2].color_hex, None);
        assert!(!page.calendars[2].is_selected, "hidden beats selected");
    }

    #[test]
    fn an_events_page_maps_ids_instants_room_and_join_url() {
        let page = parse_events(EVENTS_PAGE, "acct", "acct::primary").expect("events page");

        assert_eq!(page.next_page_token.as_deref(), Some("page-2"));
        let event = &page.events[0];
        assert_eq!(event.id, "_60q30c1g60o30e1i60o4ac1g60rj8gpl");
        assert_eq!(event.start, utc(2026, 12, 22, 9, 0));
        assert_eq!(event.end, utc(2026, 12, 22, 9, 30));
        assert_eq!(event.original_start, Some(utc(2026, 12, 22, 9, 0)));
        assert_eq!(event.time_zone.as_deref(), Some("Europe/Berlin"));
        assert_eq!(event.meeting_room.as_deref(), Some("BER - R99 - Boardroom"));
        assert_eq!(
            event.join_url().as_deref(),
            Some("https://meet.google.com/abc-defg-hij")
        );
        assert_eq!(event.organizer_domain.as_deref(), Some("example.com"));
        assert_eq!(
            event.attendee_domains,
            vec!["example.com", "resource.calendar.google.com"]
        );
        assert!(event.html_link.is_some());
    }

    #[test]
    fn event_and_calendar_ids_are_kept_verbatim_and_account_scoped() {
        let json = r##"{"items":[{
          "id": "_60q30c1g60o30e1i60o4ac1g60rj8gpl",
          "summary": "Weekly",
          "start": {"dateTime": "2026-05-22T10:00:00Z"},
          "end": {"dateTime": "2026-05-22T11:00:00Z"}
        }]}"##;
        let calendar = "a@example.com::en.german#holiday@group.v.calendar.google.com";

        let first = parse_events(json, "a@example.com", calendar).expect("first account");
        let second = parse_events(json, "b@example.com", calendar).expect("second account");

        assert_eq!(first.events[0].id, "_60q30c1g60o30e1i60o4ac1g60rj8gpl");
        assert_eq!(first.events[0].calendar, calendar);
        assert_ne!(
            first.events[0].occurrence_id(),
            second.events[0].occurrence_id(),
            "the same Google id in two accounts must not collide"
        );
    }

    #[test]
    fn blank_event_and_calendar_ids_fail_closed() {
        let blank_event = r#"{"items":[{"id":"   ","start":{"dateTime":"2026-05-22T10:00:00Z"},"end":{"dateTime":"2026-05-22T11:00:00Z"}}]}"#;
        assert!(matches!(
            parse_events(blank_event, "acct", "acct::primary"),
            Err(CalendarError::InvalidResponse)
        ));

        let blank_calendar = r#"{"items":[{"id":"","summary":"No id"}]}"#;
        assert!(matches!(
            parse_calendar_list(blank_calendar, Some("acct"), None),
            Err(CalendarError::InvalidResponse)
        ));
    }

    #[test]
    fn a_calendar_entry_without_a_summary_uses_a_neutral_label() {
        let json = r#"{"items":[
            {"id":"bare@example.com","selected":true},
            {"id":"en.german#holiday@group.v.calendar.google.com","summary":null},
            {"id":"_opaque_provider_id_123","summary":"   "}
        ]}"#;

        let page = parse_calendar_list(json, Some("acct"), Some("Acct")).expect("calendar entries");

        assert!(page
            .calendars
            .iter()
            .all(|calendar| calendar.display_name == "Kalender"));
        // The opaque provider id is still the identity, never the display name.
        assert_eq!(page.calendars[0].source_calendar_id, "bare@example.com");
        assert_eq!(
            page.calendars[1].source_calendar_id,
            "en.german#holiday@group.v.calendar.google.com"
        );
        assert!(page.calendars[0].is_selected);
    }

    #[test]
    fn malformed_list_rows_fail_instead_of_becoming_empty_pages() {
        for json in [
            r#"{"items":[{"summary":"No id"}]}"#,
            r#"{"items":"not-an-array"}"#,
            r#"{"items":{}}"#,
            r#"{"items":[{"id":7,"summary":"Number id"}]}"#,
            r#"{"items":[{"id":"x","summary":123}]}"#,
        ] {
            assert!(
                matches!(
                    parse_events(json, "acct", "acct::primary"),
                    Err(CalendarError::Decode(_))
                ),
                "events: {json}"
            );
            assert!(
                matches!(
                    parse_calendar_list(json, Some("acct"), None),
                    Err(CalendarError::Decode(_))
                ),
                "calendar list: {json}"
            );
        }
    }

    #[test]
    fn an_offsetless_date_time_uses_the_explicit_iana_zone() {
        let json = r#"{"items":[{
          "id": "zoned",
          "start": {"dateTime": "2026-05-22T10:00:00", "timeZone": "Europe/Berlin"},
          "end": {"dateTime": "2026-05-22T11:00:00", "timeZone": "Europe/Berlin"}
        }]}"#;

        let event = &parse_events(json, "acct", "acct::primary")
            .expect("mapped zoned event")
            .events[0];

        assert!(!event.is_all_day);
        assert_eq!(event.start, utc(2026, 5, 22, 8, 0));
        assert_eq!(event.end, utc(2026, 5, 22, 9, 0));
        assert_eq!(event.time_zone.as_deref(), Some("Europe/Berlin"));
    }

    #[test]
    fn offsetless_fractional_seconds_keep_the_whole_second() {
        let json = r#"{"items":[{
          "id": "fractional",
          "start": {"dateTime": "2026-05-22T10:00:00.500", "timeZone": "Europe/Berlin"},
          "end": {"dateTime": "2026-05-22T11:00:00.999999", "timeZone": "Europe/Berlin"}
        }]}"#;

        let event = &parse_events(json, "acct", "acct::primary")
            .expect("mapped fractional event")
            .events[0];

        assert_eq!(event.start, utc(2026, 5, 22, 8, 0));
        assert_eq!(event.end, utc(2026, 5, 22, 9, 0));
    }

    #[test]
    fn a_half_hour_zone_is_applied_without_rounding() {
        let json = r#"{"items":[{
          "id": "kolkata",
          "start": {"dateTime": "2026-05-22T10:00:00", "timeZone": "Asia/Kolkata"},
          "end": {"dateTime": "2026-05-22T11:00:00", "timeZone": "Asia/Kolkata"}
        }]}"#;

        let event = &parse_events(json, "acct", "acct::primary")
            .expect("mapped half-hour zone")
            .events[0];

        assert_eq!(event.start, utc(2026, 5, 22, 4, 30));
        assert_eq!(event.end, utc(2026, 5, 22, 5, 30));
    }

    #[test]
    fn an_explicit_offset_wins_over_the_zone_field() {
        let json = r#"{"items":[{
          "id": "offset-wins",
          "start": {"dateTime": "2026-05-22T10:00:00Z", "timeZone": "America/New_York"},
          "end": {"dateTime": "2026-05-22T11:00:00Z", "timeZone": "America/New_York"}
        }]}"#;

        let event = &parse_events(json, "acct", "acct::primary")
            .expect("mapped offset event")
            .events[0];

        assert_eq!(event.start, utc(2026, 5, 22, 10, 0));
        assert_eq!(event.end, utc(2026, 5, 22, 11, 0));
    }

    #[test]
    fn only_explicit_offsets_disambiguate_repeated_berlin_origins() {
        let body = r#"{"items":[{"id":"instance","recurringEventId":"series",
            "originalStartTime":{"dateTime":"2026-10-25T02:30:00","timeZone":"Europe/Berlin"},
            "start":{"dateTime":"2026-10-25T10:00:00Z"},"end":{"dateTime":"2026-10-25T11:00:00Z"}}]}"#;
        let origins = ["+02:00", "+01:00"].map(|offset| {
            let explicit = body.replace("02:30:00", &format!("02:30:00{offset}"));
            parse_events(&explicit, "a", "a::primary").unwrap().events[0]
                .original_start
                .unwrap()
        });
        assert_eq!(origins[1] - origins[0], 3600);
        let cancelled = body.replace("\"id\"", "\"status\":\"cancelled\",\"id\"");
        assert!(parse_events(&cancelled, "a", "a::primary")
            .unwrap()
            .events
            .is_empty());
        assert!(matches!(
            parse_events(body, "a", "a::primary"),
            Err(CalendarError::InvalidResponse)
        ));
    }

    #[test]
    fn reversed_explicit_fractional_and_all_day_intervals_are_unmappable() {
        for pair in [
            r#""start":{"dateTime":"2026-10-25T10:00:00+01:00"},"end":{"dateTime":"2026-10-25T10:30:00+05:30"}"#,
            r#""start":{"dateTime":"2026-10-25T10:00:00.900Z"},"end":{"dateTime":"2026-10-25T10:00:00.100Z"}"#,
            r#""start":{"date":"2026-10-26"},"end":{"date":"2026-10-25"}"#,
        ] {
            let body = format!(r#"{{"items":[{{"id":"x",{pair}}}]}}"#);
            assert!(matches!(
                parse_events(&body, "a", "a::primary"),
                Err(CalendarError::InvalidResponse)
            ));
            let cancelled = body.replace("\"id\"", "\"status\":\"cancelled\",\"id\"");
            assert!(parse_events(&cancelled, "a", "a::primary")
                .unwrap()
                .events
                .is_empty());
        }
    }

    #[test]
    fn an_offsetless_original_start_keeps_the_instance_identity() {
        let json = r#"{"items":[{
          "id": "series-2026",
          "summary": "Weekly",
          "recurringEventId": "series",
          "start": {"dateTime": "2026-05-22T10:00:00", "timeZone": "Europe/Berlin"},
          "end": {"dateTime": "2026-05-22T11:00:00", "timeZone": "Europe/Berlin"},
          "originalStartTime": {"dateTime": "2026-05-22T10:00:00", "timeZone": "Europe/Berlin"}
        }]}"#;

        let event = &parse_events(json, "acct", "acct::primary")
            .expect("mapped recurring instance")
            .events[0];

        assert_eq!(event.original_start, Some(utc(2026, 5, 22, 8, 0)));
        assert_eq!(
            event.occurrence_id(),
            format!(
                "google::acct::acct::primary::series-2026::{}",
                utc(2026, 5, 22, 8, 0)
            )
        );
    }

    #[test]
    fn fractional_recurrence_identity_matches_for_offset_and_offsetless_origins() {
        // Both origins are the same instant: 10:00:00.500Z. A Swift cache
        // import keeps the fraction in the occurrence identity, so the Google
        // refresh must produce the same scheduled id either way.
        let explicit = r#"{"items":[{
          "id": "series-2026",
          "recurringEventId": "series",
          "iCalUID": "series-2026@google.com",
          "start": {"dateTime": "2026-05-22T10:00:00Z"},
          "end": {"dateTime": "2026-05-22T11:00:00Z"},
          "originalStartTime": {"dateTime": "2026-05-22T10:00:00.500Z"}
        }]}"#;
        let offsetless = r#"{"items":[{
          "id": "series-2026",
          "recurringEventId": "series",
          "iCalUID": "series-2026@google.com",
          "start": {"dateTime": "2026-05-22T10:00:00Z"},
          "end": {"dateTime": "2026-05-22T11:00:00Z"},
          "originalStartTime": {"dateTime": "2026-05-22T12:00:00.500", "timeZone": "Europe/Berlin"}
        }]}"#;
        let reference =
            (utc(2026, 5, 22, 10, 0) - crate::import::REFERENCE_DATE_UNIX_SECONDS) as f64 + 0.5;
        let expected_id = format!("series-2026\u{1f}swift-origin:{reference}");
        let expected_uid = format!("series-2026@google.com\u{1f}swift-origin:{reference}");

        let explicit = &parse_events(explicit, "acct", "acct::primary")
            .expect("explicit origin")
            .events[0];
        let offsetless = &parse_events(offsetless, "acct", "acct::primary")
            .expect("offsetless origin")
            .events[0];

        assert_eq!(explicit.id, expected_id);
        assert_eq!(offsetless.id, expected_id);
        assert_eq!(explicit.ical_uid.as_deref(), Some(expected_uid.as_str()));
        assert_eq!(offsetless.ical_uid.as_deref(), Some(expected_uid.as_str()));
        assert_eq!(explicit.original_start, offsetless.original_start);
    }

    #[test]
    fn offsetless_date_times_fail_closed_on_bad_dates_zones_and_offsets() {
        for (date_time, time_zone) in [
            ("2026-02-30T10:00:00", "Europe/Berlin"),
            ("2026-13-01T10:00:00", "Europe/Berlin"),
            ("2026-05-22T24:00:00", "Europe/Berlin"),
            ("2026-05-22T10:60:00", "Europe/Berlin"),
            ("2026-05-22T10:00:00", "Not/AZone"),
            ("2026-05-22T10:00:00", ""),
            ("2026-05-22T10:00:00+99:00", "Europe/Berlin"),
            ("2026-05-22 10:00:00", "Europe/Berlin"),
            ("2026-05-22T10:00:00.", "Europe/Berlin"),
            ("2026-05-22T10:00:00.abc", "Europe/Berlin"),
        ] {
            let json = format!(
                r#"{{"items":[{{"id":"bad","start":{{"dateTime":"{date_time}","timeZone":"{time_zone}"}},"end":{{"dateTime":"{date_time}","timeZone":"{time_zone}"}}}}]}}"#
            );

            assert!(
                matches!(
                    parse_events(&json, "acct", "acct::primary"),
                    Err(CalendarError::InvalidResponse)
                ),
                "{date_time} in {time_zone:?} must not be guessed"
            );
        }
    }

    #[test]
    fn ambiguous_and_nonexistent_local_times_are_rejected() {
        for date_time in [
            // Berlin falls back on this date, so 02:30 happens twice.
            "2026-10-25T02:30:00",
            // Berlin springs forward on this date, so 02:30 never happens.
            "2026-03-29T02:30:00",
        ] {
            let json = format!(
                r#"{{"items":[{{"id":"bad","start":{{"dateTime":"{date_time}","timeZone":"Europe/Berlin"}},"end":{{"dateTime":"{date_time}","timeZone":"Europe/Berlin"}}}}]}}"#
            );

            assert!(
                matches!(
                    parse_events(&json, "acct", "acct::primary"),
                    Err(CalendarError::InvalidResponse)
                ),
                "{date_time} is not a single local instant"
            );

            let cancelled = format!(
                r#"{{"items":[{{"id":"gone","status":"cancelled","start":{{"dateTime":"{date_time}","timeZone":"Europe/Berlin"}}}}]}}"#
            );
            assert!(
                parse_events(&cancelled, "acct", "acct::primary")
                    .expect("a cancelled event is skipped")
                    .events
                    .is_empty(),
                "{date_time} must not make a cancelled event fatal"
            );
        }
    }

    #[test]
    fn a_cancelled_incremental_event_without_times_is_skipped() {
        let json = r#"{"items":[{
          "kind": "calendar#event",
          "id": "_60q30c1g60o30e1i60o4ac1g60rj8gpl",
          "status": "cancelled",
          "recurringEventId": "_60q30c1g60o30e1i60o4ac1g60rj8gpl",
          "originalStartTime": {"dateTime": "2026-05-22T10:00:00", "timeZone": "Europe/Berlin"}
        }]}"#;

        let page = parse_events(json, "acct", "acct::primary").expect("cancelled page");

        assert!(page.events.is_empty());
    }
}
