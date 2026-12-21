//! Custom reminder rules and event eligibility.
//!
//! Ported from the Swift oracle `Sources/Services/RuleEngine.swift` and
//! `Sources/Services/EventEligibilityEngine.swift`. Times are Unix seconds.
//!
//! [`evaluate`] answers one question for one event: should this occurrence
//! alert, how long before it starts, and in which browser? It applies, in the
//! same order as Swift, every static eligibility rule that
//! [`crate::Scheduler::reconcile_events`] applies today — cancellation,
//! account and calendar selection, calendar overrides, time validity,
//! all-day, event type, RSVP and busy state — and then the owner's custom
//! rules, first match wins.
//!
//! Dismissal and snooze are deliberately absent: they are reminder state owned
//! by [`crate::Scheduler`], and `evaluate` has no state argument.
//!
//! # Public API
//!
//! | Item | Purpose |
//! | --- | --- |
//! | [`evaluate`] | Eligibility, lead time and browser for one event, using the system time zone. |
//! | [`evaluate_at_offset`] | The same decision with an explicit UTC offset, for tests and hosts that track their own zone. |
//! | [`Decision`] | `enabled`, `reason`, `lead_seconds`, `browser`, and the rule that matched. |
//! | [`EligibilityReason`] | Why an event was rejected, with Swift's raw values. |
//! | [`Rule`], [`Condition`], [`RuleOutcome`], [`TextField`] | The rule payload shape. |
//! | [`parse_rules`] | Decode stored rule payloads, skipping damaged entries. |
//! | [`parse_rules_reporting`], [`RuleRejection`] | Decode and report every entry that cannot be read. |
//! | [`first_matching_rule`], [`first_matching_rule_at_offset`] | The first enabled rule whose conditions all match. |
//! | [`fn@matches`], [`matches_at_offset`] | Evaluate one condition against one event. |
//!
//! # Rule payload shape
//!
//! Rules live in [`Preferences::rules`] as decoded JSON, so this module owns
//! their shape. It is Swift's wire shape, and every field also accepts the
//! snake_case form the rest of the settings payload uses:
//!
//! ```json
//! {
//!   "id": "2f1c…",
//!   "name": "Suppress planning",
//!   "isEnabled": true,
//!   "conditions": [
//!     {"type": "textContains", "field": "title", "text": "plan"},
//!     {"type": "hasMeetingLink", "hasMeetingLink": true}
//!   ],
//!   "outcome": {
//!     "shouldAlert": false,
//!     "leadTimeOverride": 300,
//!     "browserOverride": {"browser": "chrome", "profileID": "Profile 1"}
//!   }
//! }
//! ```
//!
//! A rule whose payload does not decode is ignored. A damaged rule can never
//! suppress an alert and can never force one. [`parse_rules_reporting`] names the
//! entries that were ignored, so the settings surface can tell the owner instead
//! of losing a rule silently.
//!
//! `isEnabled` is required: a rule that does not state whether it is enabled is
//! rejected rather than assumed enabled, because a wrongly enabled suppression
//! costs a missed meeting. `leadTimeOverride` accepts what Swift's `TimeInterval`
//! writes — `300`, `300.0` or a fractional value — and rounds to whole seconds,
//! the same way [`crate::import`] converts the same field.
//!
//! # Parity notes
//!
//! * Conditions inside one rule are AND only; there is no OR. The first enabled
//!   rule in array order whose conditions all match decides the outcome, and an
//!   empty condition list matches everything.
//! * A rule that suppresses keeps its own lead and browser overrides; without
//!   them the calendar's value applies, then the global default.
//! * Both a disabled account and an unselected calendar report
//!   [`EligibilityReason::UnselectedCalendar`], exactly as Swift does.
//! * `weekday` uses Swift's numbering: 1 is Sunday and 7 is Saturday.
//! * Time conditions use the offset in force at the event's own instant. A timestamp
//!   with no representable civil time, or an offset outside the fixed-offset range,
//!   makes those conditions not match. The engine never substitutes UTC.
//! * `timeOfDay` compares the local start minute, inclusive at both ends. A
//!   range whose start is after its end wraps over midnight.
//! * `textContains` is case-insensitive and diacritic-insensitive, and an empty
//!   search text matches every event.
//! * `hasMeetingLink` uses the same link identification as the rest of the
//!   engine ([`crate::calendar::NormalizedEvent::links`]).
//!
//! # Known gaps
//!
//! * Use [`prepend_calendar_rules`] when assembling preferences from separate
//!   calendar and global lists. The stored list includes explicit calendar conditions.
//! * Every entry of [`Preferences::rules`] must decode on its own. A payload that
//!   is not an object, or whose `conditions` is not an array, cannot be scoped to a
//!   calendar, so [`prepend_calendar_rules`] leaves it out instead of letting it
//!   apply to every calendar.
//! * Diacritic folding covers Latin characters and strips combining marks; it is
//!   not full ICU folding, so a search for Cyrillic or Greek letters ignores case
//!   but not accents.
//! * Lead times are reported unclamped, like Swift's `EligibilityResult`.
//!   Normalizing into `30...900` is the settings store's job, and
//!   [`crate::Scheduler`] clamps the fire time at the meeting start.

use chrono::{DateTime, Datelike, FixedOffset, Local, Offset, Timelike};
use serde::{Deserialize, Serialize};

use crate::calendar::NormalizedEvent;
use crate::preferences::{BrowserSelection, Preferences, SYSTEM_DEFAULT_BROWSER};

/// Why an event is or is not eligible to alert.
///
/// The serialized names match the Swift `EligibilityReason` raw values. Swift's
/// `dismissed` is absent because dismissal is [`crate::Scheduler`] state, not an
/// eligibility input to [`evaluate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EligibilityReason {
    /// The event may alert.
    Eligible,
    /// Google reports the event as cancelled.
    Cancelled,
    /// The account is disabled, or the calendar is not selected.
    UnselectedCalendar,
    /// Alerts are switched off for this calendar.
    CalendarDisabled,
    /// The event does not end after it starts.
    InvalidTime,
    /// The event is all-day and the calendar does not include all-day events.
    AllDay,
    /// The calendar does not include this event type.
    EventTypeExcluded,
    /// The calendar does not include this RSVP status.
    RsvpExcluded,
    /// The calendar does not include this busy state.
    FreeExcluded,
    /// A custom rule matched and decided not to alert.
    RuleSuppressed,
}

impl EligibilityReason {
    /// The stable string form, matching the Swift raw value.
    pub fn as_str(self) -> &'static str {
        match self {
            EligibilityReason::Eligible => "eligible",
            EligibilityReason::Cancelled => "cancelled",
            EligibilityReason::UnselectedCalendar => "unselectedCalendar",
            EligibilityReason::CalendarDisabled => "calendarDisabled",
            EligibilityReason::InvalidTime => "invalidTime",
            EligibilityReason::AllDay => "allDay",
            EligibilityReason::EventTypeExcluded => "eventTypeExcluded",
            EligibilityReason::RsvpExcluded => "rsvpExcluded",
            EligibilityReason::FreeExcluded => "freeExcluded",
            EligibilityReason::RuleSuppressed => "ruleSuppressed",
        }
    }
}

/// What one rule does when it matches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RuleOutcomeWire", into = "RuleOutcomeWire")]
pub struct RuleOutcome {
    /// False suppresses the reminder; true keeps it and may tune it.
    pub should_alert: bool,
    /// Lead time in seconds to use instead of the calendar's value.
    pub lead_time_override: Option<i64>,
    /// Browser to open the meeting in instead of the calendar's value.
    pub browser_override: Option<BrowserSelection>,
}

impl RuleOutcome {
    /// Alert with the calendar's lead time and browser, like Swift `.alert`.
    pub fn alert() -> Self {
        Self {
            should_alert: true,
            lead_time_override: None,
            browser_override: None,
        }
    }

    /// Suppress the reminder, like Swift `.suppress`.
    pub fn suppress() -> Self {
        Self {
            should_alert: false,
            lead_time_override: None,
            browser_override: None,
        }
    }
}

/// Which text field a [`Condition::TextContains`] condition reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TextField {
    /// The event title.
    Title,
    /// The event location.
    Location,
    /// The event description.
    Description,
}

impl TextField {
    /// The stable string form, matching the Swift raw value.
    pub fn as_str(self) -> &'static str {
        match self {
            TextField::Title => "title",
            TextField::Location => "location",
            TextField::Description => "description",
        }
    }
}

/// One condition of a rule. All conditions of a rule must match.
///
/// The tag is Swift's `type` key; field names accept the camelCase Swift form
/// and the snake_case settings form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Condition {
    /// The event belongs to this account-scoped calendar.
    Calendar {
        /// The account-scoped calendar id, `<account>::<calendar>`.
        id: String,
    },
    /// The event has this Google event type.
    EventType {
        /// An [`crate::calendar::EventType`] raw value.
        #[serde(alias = "event_type")]
        event_type: String,
    },
    /// The signed-in user has this RSVP status.
    Rsvp {
        /// An [`crate::calendar::Rsvp`] raw value.
        rsvp: String,
    },
    /// The event has this busy state.
    Busy {
        /// A [`crate::calendar::Busy`] raw value.
        busy: String,
    },
    /// The event starts on this weekday, 1 Sunday to 7 Saturday.
    Weekday {
        /// Swift weekday number.
        weekday: i32,
    },
    /// The event starts inside this local time range, inclusive.
    #[serde(alias = "time_of_day")]
    TimeOfDay {
        /// First minute of the day, 0 to 1439.
        #[serde(alias = "start_minute")]
        start_minute: i32,
        /// Last minute of the day, 0 to 1439.
        #[serde(alias = "end_minute")]
        end_minute: i32,
    },
    /// One text field contains the search text.
    #[serde(alias = "text_contains")]
    TextContains {
        /// The field to search.
        field: TextField,
        /// The text to find. Empty text matches every event.
        text: String,
    },
    /// The event has, or does not have, a joinable meeting link.
    #[serde(alias = "has_meeting_link")]
    HasMeetingLink {
        /// The expected presence of a meeting link.
        #[serde(alias = "has_meeting_link")]
        has_meeting_link: bool,
    },
}

/// One custom reminder rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    /// Stable identifier of the rule.
    #[serde(default)]
    pub id: String,
    /// Name shown to the owner.
    #[serde(default)]
    pub name: String,
    /// Whether the rule takes part in evaluation.
    ///
    /// Required in the payload: a rule that does not say so is rejected rather
    /// than assumed enabled, because a wrongly enabled suppression costs a
    /// missed meeting.
    #[serde(alias = "is_enabled")]
    pub is_enabled: bool,
    /// Conditions that must all match. Empty means "every event".
    #[serde(default)]
    pub conditions: Vec<Condition>,
    /// What happens on a match.
    pub outcome: RuleOutcome,
}

/// The decision for one event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// Whether the event may alert.
    pub enabled: bool,
    /// Why.
    pub reason: EligibilityReason,
    /// Lead time in seconds before the meeting start.
    pub lead_seconds: i64,
    /// Browser and profile to open the meeting in.
    pub browser: BrowserSelection,
    /// The outcome of the matching rule, when one matched.
    pub rule: Option<RuleOutcome>,
    /// The name of the matching rule, when one matched.
    pub rule_name: Option<String>,
}

/// Decide whether one event may alert, and how.
///
/// Uses the system time zone at the event start for `weekday` and `timeOfDay`
/// conditions, like Swift's `Calendar.current`.
pub fn evaluate(event: &NormalizedEvent, prefs: &Preferences) -> Decision {
    evaluate_with_offset(event, prefs, local_offset(event.start))
}

/// Decide whether one event may alert, with an explicit UTC offset in seconds
/// east of Greenwich for `weekday` and `timeOfDay` conditions.
///
/// The offset is the caller's contract: the engine never guesses a zone. An offset
/// outside the fixed-offset range cannot describe a civil time, and the engine does
/// not fall back to UTC: those conditions do not match, so a rule that needs one
/// cannot suppress the reminder. Use [`evaluate`] to follow the system zone.
pub fn evaluate_at_offset(
    event: &NormalizedEvent,
    prefs: &Preferences,
    utc_offset_seconds: i32,
) -> Decision {
    evaluate_with_offset(event, prefs, CivilOffset::from_seconds(utc_offset_seconds))
}

fn evaluate_with_offset(
    event: &NormalizedEvent,
    prefs: &Preferences,
    utc_offset: Option<CivilOffset>,
) -> Decision {
    let settings = prefs.calendar_preference(&event.calendar);
    let base_lead = settings
        .lead_time_override
        .unwrap_or(prefs.default_lead_time);
    let base_browser = settings
        .browser
        .clone()
        .unwrap_or_else(|| prefs.default_browser.clone());

    let rejected = |reason: EligibilityReason| Decision {
        enabled: false,
        reason,
        lead_seconds: base_lead,
        browser: base_browser.clone(),
        rule: None,
        rule_name: None,
    };

    // Swift `EventEligibilityEngine.evaluate`, in the same order. Swift reports
    // a disabled account as `unselectedCalendar` too.
    if event.is_cancelled() {
        return rejected(EligibilityReason::Cancelled);
    }
    if !prefs.is_account_enabled(&event.account) {
        return rejected(EligibilityReason::UnselectedCalendar);
    }
    if !prefs.is_calendar_selected(&event.calendar) {
        return rejected(EligibilityReason::UnselectedCalendar);
    }
    if !settings.alerts_enabled {
        return rejected(EligibilityReason::CalendarDisabled);
    }
    if event.end <= event.start {
        return rejected(EligibilityReason::InvalidTime);
    }
    if event.is_all_day && !settings.include_all_day {
        return rejected(EligibilityReason::AllDay);
    }
    if !settings.event_types.contains(event.event_type.as_str()) {
        return rejected(EligibilityReason::EventTypeExcluded);
    }
    if !settings.rsvp_statuses.contains(event.rsvp.as_str()) {
        return rejected(EligibilityReason::RsvpExcluded);
    }
    if !settings.busy_states.contains(event.busy.as_str()) {
        return rejected(EligibilityReason::FreeExcluded);
    }

    let rules = parse_rules(&prefs.rules);
    let matched = first_matching_rule_with_offset(event, &rules, utc_offset);
    let outcome = matched.map(|rule| &rule.outcome);
    let lead_seconds = outcome
        .and_then(|outcome| outcome.lead_time_override)
        .unwrap_or(base_lead);
    let browser = outcome
        .and_then(|outcome| outcome.browser_override.clone())
        .unwrap_or(base_browser);
    let rule_name = matched.map(|rule| rule.name.clone());
    let rule = outcome.cloned();

    if outcome.is_some_and(|outcome| !outcome.should_alert) {
        return Decision {
            enabled: false,
            reason: EligibilityReason::RuleSuppressed,
            lead_seconds,
            browser,
            rule,
            rule_name,
        };
    }

    Decision {
        enabled: true,
        reason: EligibilityReason::Eligible,
        lead_seconds,
        browser,
        rule,
        rule_name,
    }
}

/// Prepend one calendar's rules to a fresh global list, preserving first-match
/// order. The calendar condition prevents a local rule affecting other calendars.
pub fn prepend_calendar_rules(
    rules: &mut Vec<serde_json::Value>,
    calendar: &str,
    local: &[serde_json::Value],
) {
    let scoped: Vec<serde_json::Value> = local
        .iter()
        .cloned()
        .filter_map(|mut value| scope_to_calendar(&mut value, calendar).then_some(value))
        .collect();
    rules.splice(0..0, scoped);
}

/// Add the calendar condition to one rule payload.
///
/// Returns false when the value cannot carry conditions — it is not an object, or
/// its `conditions` is not an array. Such an entry is left out: a rule that cannot
/// be scoped would otherwise apply to every calendar.
fn scope_to_calendar(value: &mut serde_json::Value, calendar: &str) -> bool {
    let Some(object) = value.as_object_mut() else {
        return false;
    };
    let condition = serde_json::json!({"type": "calendar", "id": calendar});
    match object.get_mut("conditions") {
        Some(serde_json::Value::Array(conditions)) => {
            conditions.insert(0, condition);
            true
        }
        Some(_) => false,
        None => {
            object.insert(
                "conditions".to_string(),
                serde_json::Value::Array(vec![condition]),
            );
            true
        }
    }
}

/// A stored rule payload that could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleRejection {
    /// Position in the stored list, so the owner can find the entry.
    pub index: usize,
    /// Why the entry was rejected. It carries no rule text of its own.
    pub message: String,
}

impl std::fmt::Display for RuleRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rule {} could not be read: {}", self.index, self.message)
    }
}

/// Decode the owner's stored rule payloads and report every entry that cannot be
/// read.
///
/// A damaged rule never suppresses an alert and never forces one, but it must not
/// disappear without a trace either: the settings surface reads the rejections and
/// tells the owner which entry it had to skip.
pub fn parse_rules_reporting(values: &[serde_json::Value]) -> (Vec<Rule>, Vec<RuleRejection>) {
    let mut rules = Vec::with_capacity(values.len());
    let mut rejections = Vec::new();
    for (index, value) in values.iter().enumerate() {
        match serde_json::from_value::<Rule>(value.clone()) {
            Ok(rule) => rules.push(rule),
            Err(error) => rejections.push(RuleRejection {
                index,
                message: error.to_string(),
            }),
        }
    }
    (rules, rejections)
}

/// Decode the owner's stored rule payloads, dropping entries that do not decode.
///
/// Use [`parse_rules_reporting`] wherever the entries can be shown to the owner.
pub fn parse_rules(values: &[serde_json::Value]) -> Vec<Rule> {
    parse_rules_reporting(values).0
}

/// The first enabled rule whose conditions all match, in array order.
pub fn first_matching_rule<'a>(event: &NormalizedEvent, rules: &'a [Rule]) -> Option<&'a Rule> {
    first_matching_rule_with_offset(event, rules, local_offset(event.start))
}

/// The first enabled rule whose conditions all match, with an explicit UTC
/// offset in seconds east of Greenwich for time-based conditions.
///
/// An offset outside the fixed-offset range cannot describe a civil time, so
/// `weekday` and `timeOfDay` conditions do not match; the engine does not fall
/// back to UTC.
pub fn first_matching_rule_at_offset<'a>(
    event: &NormalizedEvent,
    rules: &'a [Rule],
    utc_offset_seconds: i32,
) -> Option<&'a Rule> {
    first_matching_rule_with_offset(event, rules, CivilOffset::from_seconds(utc_offset_seconds))
}

fn first_matching_rule_with_offset<'a>(
    event: &NormalizedEvent,
    rules: &'a [Rule],
    utc_offset: Option<CivilOffset>,
) -> Option<&'a Rule> {
    rules.iter().find(|rule| {
        rule.is_enabled
            && rule
                .conditions
                .iter()
                .all(|condition| matches_with_offset(condition, event, utc_offset))
    })
}

/// Whether one condition matches one event, using the system time zone.
pub fn matches(condition: &Condition, event: &NormalizedEvent) -> bool {
    matches_with_offset(condition, event, local_offset(event.start))
}

/// Whether one condition matches one event, with an explicit UTC offset in
/// seconds east of Greenwich for time-based conditions.
///
/// An offset outside the fixed-offset range cannot describe a civil time, so
/// `weekday` and `timeOfDay` do not match; the engine does not fall back to UTC.
pub fn matches_at_offset(
    condition: &Condition,
    event: &NormalizedEvent,
    utc_offset_seconds: i32,
) -> bool {
    matches_with_offset(
        condition,
        event,
        CivilOffset::from_seconds(utc_offset_seconds),
    )
}

fn matches_with_offset(
    condition: &Condition,
    event: &NormalizedEvent,
    utc_offset: Option<CivilOffset>,
) -> bool {
    match condition {
        Condition::Calendar { id } => event.calendar == *id,
        Condition::EventType { event_type } => event.event_type.as_str() == event_type,
        Condition::Rsvp { rsvp } => event.rsvp.as_str() == rsvp,
        Condition::Busy { busy } => event.busy.as_str() == busy,
        Condition::Weekday { weekday } => weekday_at(event.start, utc_offset) == Some(*weekday),
        Condition::TimeOfDay {
            start_minute,
            end_minute,
        } => {
            let Some(minute) = minute_of_day_at(event.start, utc_offset) else {
                return false;
            };
            if start_minute <= end_minute {
                minute >= *start_minute && minute <= *end_minute
            } else {
                minute >= *start_minute || minute <= *end_minute
            }
        }
        Condition::TextContains { field, text } => {
            if text.is_empty() {
                return true;
            }
            let Some(haystack) = text_field(event, *field) else {
                return false;
            };
            fold_for_search(haystack).contains(&fold_for_search(text))
        }
        Condition::HasMeetingLink { has_meeting_link } => {
            !event.links().is_empty() == *has_meeting_link
        }
    }
}

fn text_field(event: &NormalizedEvent, field: TextField) -> Option<&str> {
    match field {
        TextField::Title => Some(event.title.as_str()),
        TextField::Location => event.location.as_deref(),
        TextField::Description => event.description.as_deref(),
    }
}

/// A fixed UTC offset that can describe a civil time.
///
/// Only [`CivilOffset::from_seconds`] builds one, so a value outside the
/// fixed-offset range can never reach a date computation. The engine never
/// substitutes UTC for an offset it cannot interpret: a condition that needs a
/// civil time simply does not match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CivilOffset(FixedOffset);

impl CivilOffset {
    fn from_seconds(seconds: i32) -> Option<Self> {
        FixedOffset::east_opt(seconds).map(Self)
    }

    fn datetime(self, seconds: i64) -> Option<DateTime<FixedOffset>> {
        DateTime::from_timestamp(seconds, 0).map(|utc| utc.with_timezone(&self.0))
    }
}

/// The system's offset at an instant, or `None` when the instant has no
/// representable local time.
fn local_offset(seconds: i64) -> Option<CivilOffset> {
    let utc = DateTime::from_timestamp(seconds, 0)?;
    CivilOffset::from_seconds(utc.with_timezone(&Local).offset().fix().local_minus_utc())
}

/// Swift's `Calendar.component(.weekday …)`: 1 is Sunday, 7 is Saturday.
fn weekday_at(seconds: i64, offset: Option<CivilOffset>) -> Option<i32> {
    offset
        .and_then(|offset| offset.datetime(seconds))
        .map(|date| date.weekday().num_days_from_sunday() as i32 + 1)
}

fn minute_of_day_at(seconds: i64, offset: Option<CivilOffset>) -> Option<i32> {
    offset
        .and_then(|offset| offset.datetime(seconds))
        .map(|date| date.hour() as i32 * 60 + date.minute() as i32)
}

/// Case-insensitive, diacritic-insensitive form used by `textContains`.
///
/// Swift asks `range(of:options:[.caseInsensitive, .diacriticInsensitive])`.
/// This folds case, strips combining marks and maps the common Latin letters
/// with diacritics to their base letter.
fn fold_for_search(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .filter(|character| !is_combining_mark(*character))
        .map(fold_character)
        .collect()
}

fn is_combining_mark(character: char) -> bool {
    matches!(character, '\u{0300}'..='\u{036f}')
}

fn fold_character(character: char) -> char {
    match character {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ţ' | 'ť' | 'ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        other => other,
    }
}

/// The JSON shape of [`RuleOutcome`], accepting Swift camelCase and settings
/// snake_case keys.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuleOutcomeWire {
    #[serde(alias = "should_alert")]
    should_alert: bool,
    #[serde(
        default,
        alias = "lead_time_override",
        deserialize_with = "deserialize_lead_override"
    )]
    lead_time_override: Option<i64>,
    #[serde(default, alias = "browser_override")]
    browser_override: Option<BrowserOverrideWire>,
}

/// The JSON shape of a browser override: Swift writes `profileID`, the settings
/// payload writes `profile_id`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowserOverrideWire {
    #[serde(default = "default_browser")]
    browser: String,
    #[serde(
        default,
        rename = "profileID",
        alias = "profile_id",
        alias = "profileId"
    )]
    profile_id: Option<String>,
}

fn default_browser() -> String {
    SYSTEM_DEFAULT_BROWSER.to_string()
}

/// Read a lead override the way Swift's `TimeInterval` writes it.
///
/// Swift stores `leadTimeOverride` as a Double, so the payload may carry `300`,
/// `300.0` or a fractional value. Seconds are rounded, matching
/// `crate::import`'s conversion of the same field.
fn deserialize_lead_override<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Seconds {
        Whole(i64),
        Fractional(f64),
    }

    Ok(
        Option::<Seconds>::deserialize(deserializer)?.map(|seconds| match seconds {
            Seconds::Whole(seconds) => seconds,
            Seconds::Fractional(seconds) => seconds.round() as i64,
        }),
    )
}

impl From<RuleOutcomeWire> for RuleOutcome {
    fn from(wire: RuleOutcomeWire) -> Self {
        Self {
            should_alert: wire.should_alert,
            lead_time_override: wire.lead_time_override,
            browser_override: wire.browser_override.map(BrowserSelection::from),
        }
    }
}

impl From<RuleOutcome> for RuleOutcomeWire {
    fn from(outcome: RuleOutcome) -> Self {
        Self {
            should_alert: outcome.should_alert,
            lead_time_override: outcome.lead_time_override,
            browser_override: outcome.browser_override.map(BrowserOverrideWire::from),
        }
    }
}

impl From<BrowserOverrideWire> for BrowserSelection {
    fn from(wire: BrowserOverrideWire) -> Self {
        Self {
            browser: wire.browser,
            profile_id: wire.profile_id,
        }
    }
}

impl From<BrowserSelection> for BrowserOverrideWire {
    fn from(selection: BrowserSelection) -> Self {
        Self {
            browser: selection.browser,
            profile_id: selection.profile_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{Busy, EventStatus, EventType, Rsvp};
    use crate::preferences::CalendarPreference;
    use serde_json::json;
    use std::collections::BTreeSet;

    /// 2026-05-22T10:00:00Z, a Friday.
    const BASE: i64 = 1_779_444_000;
    const HALF_HOUR: i64 = 1_800;

    fn sample(id: &str, start: i64) -> NormalizedEvent {
        NormalizedEvent {
            id: id.to_string(),
            account: "acct".to_string(),
            calendar: "acct::primary".to_string(),
            title: format!("Synthetic {id}"),
            start,
            end: start + HALF_HOUR,
            time_zone: Some("UTC".to_string()),
            is_all_day: false,
            event_type: EventType::Default,
            status: EventStatus::Confirmed,
            rsvp: Rsvp::Accepted,
            busy: Busy::Busy,
            recurring_event_id: None,
            ical_uid: None,
            original_start: None,
            meeting_room: None,
            location: None,
            description: None,
            conference_links: Vec::new(),
            html_link: None,
            updated_at: None,
            organizer_domain: None,
            attendee_domains: Vec::new(),
        }
    }

    fn prefs_with_rules(rules: Vec<serde_json::Value>) -> Preferences {
        let mut prefs = Preferences::default();
        prefs.rules = rules;
        prefs
    }

    fn prefs_with_calendar(calendar: &str, preference: CalendarPreference) -> Preferences {
        let mut prefs = Preferences::default();
        prefs
            .calendar_settings
            .insert(calendar.to_string(), preference);
        prefs
    }

    fn text_rule(name: &str, text: &str, outcome: RuleOutcome) -> serde_json::Value {
        json!({
            "id": name,
            "name": name,
            "isEnabled": true,
            "conditions": [{"type": "textContains", "field": "title", "text": text}],
            "outcome": outcome
        })
    }

    #[test]
    fn defaults_include_a_timed_default_busy_accepted_event() {
        let event = sample("ok", BASE);

        let decision = evaluate(&event, &Preferences::default());

        assert!(decision.enabled);
        assert_eq!(decision.reason, EligibilityReason::Eligible);
        assert_eq!(decision.lead_seconds, 120);
        assert_eq!(decision.browser, BrowserSelection::system_default());
        assert_eq!(decision.rule, None);
        assert_eq!(decision.rule_name, None);
    }

    #[test]
    fn defaults_exclude_cancelled_declined_free_focus_and_all_day_events() {
        let mut cancelled = sample("cancelled", BASE);
        cancelled.status = EventStatus::Cancelled;
        let mut declined = sample("declined", BASE);
        declined.rsvp = Rsvp::Declined;
        let mut free = sample("free", BASE);
        free.busy = Busy::Free;
        let mut focus = sample("focus", BASE);
        focus.event_type = EventType::FocusTime;
        let mut all_day = sample("all-day", BASE);
        all_day.is_all_day = true;

        let cases = [
            (cancelled, EligibilityReason::Cancelled),
            (declined, EligibilityReason::RsvpExcluded),
            (free, EligibilityReason::FreeExcluded),
            (focus, EligibilityReason::EventTypeExcluded),
            (all_day, EligibilityReason::AllDay),
        ];

        for (event, reason) in cases {
            let decision = evaluate(&event, &Preferences::default());
            assert!(!decision.enabled, "{}", event.id);
            assert_eq!(decision.reason, reason, "{}", event.id);
        }
    }

    #[test]
    fn all_day_events_become_eligible_when_the_calendar_opts_in() {
        let mut event = sample("all-day-opt-in", BASE);
        event.is_all_day = true;
        event.end = event.start + 24 * 60 * 60;
        let mut preference = CalendarPreference::defaults(&event.calendar);
        preference.include_all_day = true;

        let decision = evaluate(&event, &prefs_with_calendar(&event.calendar, preference));

        assert!(decision.enabled);
        assert_eq!(decision.reason, EligibilityReason::Eligible);
    }

    #[test]
    fn a_zero_duration_event_is_invalid_time() {
        let mut event = sample("zero", BASE);
        event.end = event.start;

        let decision = evaluate(&event, &Preferences::default());

        assert!(!decision.enabled);
        assert_eq!(decision.reason, EligibilityReason::InvalidTime);
    }

    #[test]
    fn a_calendar_override_can_include_free_events() {
        let mut event = sample("free", BASE);
        event.busy = Busy::Free;
        let mut preference = CalendarPreference::defaults(&event.calendar);
        preference.busy_states = BTreeSet::from(["busy".to_string(), "free".to_string()]);

        let decision = evaluate(&event, &prefs_with_calendar(&event.calendar, preference));

        assert!(decision.enabled);
    }

    #[test]
    fn a_disabled_account_and_an_unselected_calendar_report_unselected_calendar() {
        let event = sample("isolation", BASE);
        let mut disabled_account = Preferences::default();
        disabled_account
            .disabled_google_account_ids
            .insert("acct".to_string());
        let mut unselected = Preferences::default();
        unselected.select_calendars(["acct::other".to_string()]);

        for prefs in [disabled_account, unselected] {
            let decision = evaluate(&event, &prefs);
            assert!(!decision.enabled);
            assert_eq!(decision.reason, EligibilityReason::UnselectedCalendar);
        }
    }

    #[test]
    fn account_disabling_wins_over_an_explicit_selection() {
        let event = sample("both", BASE);
        let mut prefs = Preferences::default();
        prefs.select_calendars([event.calendar.clone()]);
        prefs.disabled_google_account_ids.insert("acct".to_string());

        assert_eq!(
            evaluate(&event, &prefs).reason,
            EligibilityReason::UnselectedCalendar
        );
    }

    #[test]
    fn a_calendar_with_alerts_off_is_disabled() {
        let event = sample("quiet", BASE);
        let mut preference = CalendarPreference::defaults(&event.calendar);
        preference.alerts_enabled = false;

        let decision = evaluate(&event, &prefs_with_calendar(&event.calendar, preference));

        assert!(!decision.enabled);
        assert_eq!(decision.reason, EligibilityReason::CalendarDisabled);
    }

    #[test]
    fn the_calendar_lead_time_and_browser_overrides_beat_the_global_defaults() {
        let event = sample("override", BASE);
        let mut preference = CalendarPreference::defaults(&event.calendar);
        preference.lead_time_override = Some(300);
        preference.browser = Some(BrowserSelection {
            browser: "chrome".to_string(),
            profile_id: Some("Profile 1".to_string()),
        });

        let decision = evaluate(&event, &prefs_with_calendar(&event.calendar, preference));

        assert!(decision.enabled);
        assert_eq!(decision.lead_seconds, 300);
        assert_eq!(decision.browser.browser, "chrome");
        assert_eq!(decision.browser.profile_id.as_deref(), Some("Profile 1"));
    }

    #[test]
    fn a_matching_suppress_rule_disables_the_reminder() {
        let mut event = sample("planning", BASE);
        event.title = "Planning".to_string();
        let prefs = prefs_with_rules(vec![text_rule(
            "Suppress planning",
            "plan",
            RuleOutcome::suppress(),
        )]);

        let decision = evaluate(&event, &prefs);

        assert!(!decision.enabled);
        assert_eq!(decision.reason, EligibilityReason::RuleSuppressed);
        assert_eq!(decision.lead_seconds, 120);
        assert_eq!(decision.browser, BrowserSelection::system_default());
        assert_eq!(decision.rule, Some(RuleOutcome::suppress()));
        assert_eq!(decision.rule_name.as_deref(), Some("Suppress planning"));
    }

    #[test]
    fn a_suppress_rule_keeps_its_own_lead_time_and_browser() {
        let mut event = sample("tuned", BASE);
        event.title = "Tuned".to_string();
        let prefs = prefs_with_rules(vec![text_rule(
            "Suppress tuned",
            "tuned",
            RuleOutcome {
                should_alert: false,
                lead_time_override: Some(600),
                browser_override: Some(BrowserSelection {
                    browser: "arc".to_string(),
                    profile_id: Some("Profile 2".to_string()),
                }),
            },
        )]);

        let decision = evaluate(&event, &prefs);

        assert!(!decision.enabled);
        assert_eq!(decision.reason, EligibilityReason::RuleSuppressed);
        assert_eq!(decision.lead_seconds, 600);
        assert_eq!(decision.browser.browser, "arc");
        assert_eq!(decision.browser.profile_id.as_deref(), Some("Profile 2"));
    }

    #[test]
    fn an_alert_rule_with_overrides_keeps_the_event_eligible_and_tunes_it() {
        let mut event = sample("tuned-alert", BASE);
        event.title = "Tuned alert".to_string();
        let prefs = prefs_with_rules(vec![text_rule(
            "Earlier for tuned",
            "tuned",
            RuleOutcome {
                should_alert: true,
                lead_time_override: Some(600),
                browser_override: None,
            },
        )]);

        let decision = evaluate(&event, &prefs);

        assert!(decision.enabled);
        assert_eq!(decision.reason, EligibilityReason::Eligible);
        assert_eq!(decision.lead_seconds, 600);
        assert_eq!(decision.rule_name.as_deref(), Some("Earlier for tuned"));
    }

    #[test]
    fn a_rule_override_beats_a_calendar_override() {
        let mut event = sample("layer", BASE);
        event.title = "Layer".to_string();
        let mut preference = CalendarPreference::defaults(&event.calendar);
        preference.lead_time_override = Some(300);
        preference.browser = Some(BrowserSelection {
            browser: "chrome".to_string(),
            profile_id: Some("Profile 1".to_string()),
        });
        let mut prefs = prefs_with_calendar(&event.calendar, preference);
        prefs.rules = vec![text_rule(
            "Layer rule",
            "layer",
            RuleOutcome {
                should_alert: true,
                lead_time_override: Some(600),
                browser_override: Some(BrowserSelection {
                    browser: "chromium".to_string(),
                    profile_id: None,
                }),
            },
        )];

        let decision = evaluate(&event, &prefs);

        assert_eq!(decision.lead_seconds, 600);
        assert_eq!(decision.browser.browser, "chromium");
    }

    #[test]
    fn rules_are_first_match_and_disabled_rules_are_skipped() {
        let mut event = sample("first", BASE);
        event.title = "Planning".to_string();
        let mut disabled = text_rule("Disabled", "plan", RuleOutcome::suppress());
        disabled["isEnabled"] = json!(false);
        let prefs = prefs_with_rules(vec![
            disabled,
            text_rule("Suppress planning", "plan", RuleOutcome::suppress()),
            text_rule("Alert everything", "", RuleOutcome::alert()),
        ]);

        let decision = evaluate(&event, &prefs);

        assert!(!decision.enabled);
        assert_eq!(decision.rule_name.as_deref(), Some("Suppress planning"));

        let prefs = prefs_with_rules(vec![text_rule(
            "Alert everything",
            "",
            RuleOutcome::alert(),
        )]);
        assert!(evaluate(&event, &prefs).enabled);
    }

    #[test]
    fn conditions_inside_one_rule_are_and_only() {
        let mut event = sample("and", BASE);
        event.title = "Planning".to_string();
        let rule = json!({
            "name": "Needs link too",
            "isEnabled": true,
            "conditions": [
                {"type": "textContains", "field": "title", "text": "plan"},
                {"type": "hasMeetingLink", "hasMeetingLink": true}
            ],
            "outcome": RuleOutcome::suppress()
        });

        let without_link = evaluate(&event, &prefs_with_rules(vec![rule.clone()]));
        let mut linked = event.clone();
        linked.conference_links =
            vec![
                crate::links::conference_link("https://meet.google.com/abc-defg-hij")
                    .expect("synthetic conference link"),
            ];
        let with_link = evaluate(&linked, &prefs_with_rules(vec![rule]));

        assert!(without_link.enabled);
        assert!(!with_link.enabled);
        assert_eq!(with_link.reason, EligibilityReason::RuleSuppressed);
    }

    #[test]
    fn has_meeting_link_false_matches_an_event_without_a_join_url() {
        let event = sample("no-link", BASE);
        let no_link = Condition::HasMeetingLink {
            has_meeting_link: false,
        };

        assert!(matches(&no_link, &event));

        let mut linked = event.clone();
        linked.location = Some("meet.google.com/abc-defg-hij".to_string());
        assert!(!matches(&no_link, &linked));
        assert!(matches(
            &Condition::HasMeetingLink {
                has_meeting_link: true
            },
            &linked
        ));
    }

    #[test]
    fn a_time_of_day_condition_wraps_over_midnight() {
        // 2026-05-22T23:30:00Z.
        let late = sample("late", 1_779_492_600);

        assert!(matches_at_offset(
            &Condition::TimeOfDay {
                start_minute: 22 * 60,
                end_minute: 2 * 60,
            },
            &late,
            0
        ));
        assert!(!matches_at_offset(
            &Condition::TimeOfDay {
                start_minute: 9 * 60,
                end_minute: 17 * 60,
            },
            &late,
            0
        ));
    }

    #[test]
    fn a_time_of_day_range_is_inclusive_and_uses_the_supplied_offset() {
        let ten_oh_five = sample("boundary", BASE + 5 * 60);
        let ten_oh_six = sample("after", BASE + 6 * 60);
        let range = Condition::TimeOfDay {
            start_minute: 10 * 60,
            end_minute: 10 * 60 + 5,
        };

        // Both ends are inclusive: 10:05 matches a 10:00-10:05 range.
        assert!(matches_at_offset(&range, &ten_oh_five, 0));
        assert!(!matches_at_offset(&range, &ten_oh_six, 0));
        // Two hours east the same instant is 12:05 local.
        assert!(!matches_at_offset(&range, &ten_oh_five, 2 * 60 * 60));
    }

    #[test]
    fn weekday_uses_swift_numbering() {
        // 2026-05-22 is a Friday: Swift weekday 6, Sunday is 1.
        let friday = sample("friday", BASE);

        assert!(matches_at_offset(
            &Condition::Weekday { weekday: 6 },
            &friday,
            0
        ));
        assert!(!matches_at_offset(
            &Condition::Weekday { weekday: 1 },
            &friday,
            0
        ));
        // 23:30 UTC Friday is already Saturday at UTC+2.
        let late = sample("late", 1_779_492_600);
        assert!(matches_at_offset(
            &Condition::Weekday { weekday: 7 },
            &late,
            2 * 60 * 60
        ));
    }

    #[test]
    fn text_contains_ignores_case_and_latin_diacritics() {
        let mut event = sample("cafe", BASE);
        event.title = "Café planning".to_string();
        event.description = Some("Notes from the Straße".to_string());

        assert!(matches(
            &Condition::TextContains {
                field: TextField::Title,
                text: "cafe".to_string()
            },
            &event
        ));
        assert!(matches(
            &Condition::TextContains {
                field: TextField::Title,
                text: "CAFÉ".to_string()
            },
            &event
        ));
        // Diacritic folding is letter based: it does not expand ß to ss, and it
        // does not need to for the accented words above.
        assert!(!matches(
            &Condition::TextContains {
                field: TextField::Description,
                text: "strasse".to_string()
            },
            &event
        ));
    }

    #[test]
    fn empty_text_matches_everything_and_a_missing_field_never_matches() {
        let event = sample("empty", BASE);

        assert!(matches(
            &Condition::TextContains {
                field: TextField::Description,
                text: "".to_string()
            },
            &event
        ));
        assert!(!matches(
            &Condition::TextContains {
                field: TextField::Location,
                text: "room".to_string()
            },
            &event
        ));
        assert!(!matches(
            &Condition::TextContains {
                field: TextField::Description,
                text: "room".to_string()
            },
            &event
        ));
    }

    #[test]
    fn a_calendar_condition_matches_the_scoped_id_only() {
        let event = sample("scope", BASE);

        assert!(matches(
            &Condition::Calendar {
                id: "acct::primary".to_string()
            },
            &event
        ));
        assert!(!matches(
            &Condition::Calendar {
                id: "primary".to_string()
            },
            &event
        ));
    }

    #[test]
    fn a_rule_payload_without_an_outcome_is_ignored_and_never_suppresses() {
        let event = sample("broken", BASE);
        let prefs = prefs_with_rules(vec![
            json!({"name": "Broken", "conditions": [{"type": "weekday", "weekday": 6}]}),
            json!({"name": "Unknown condition", "conditions": [{"type": "moonPhase"}], "outcome": RuleOutcome::suppress()}),
        ]);

        assert!(parse_rules(&prefs.rules).is_empty());
        assert!(evaluate(&event, &prefs).enabled);
    }

    #[test]
    fn swift_wire_payloads_decode_with_camel_case_and_profile_id() {
        let value = json!({
            "id": "rule-1",
            "name": "Suppress overnight",
            "isEnabled": true,
            "conditions": [
                {"type": "timeOfDay", "startMinute": 22 * 60, "endMinute": 2 * 60},
                {"type": "eventType", "eventType": "default"},
                {"type": "rsvp", "rsvp": "accepted"},
                {"type": "busy", "busy": "busy"},
                {"type": "calendar", "id": "acct::primary"}
            ],
            "outcome": {
                "shouldAlert": false,
                "leadTimeOverride": 300,
                "browserOverride": {"browser": "chrome", "profileID": "Profile 1"}
            }
        });

        let rules = parse_rules(&[value]);

        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "Suppress overnight");
        assert!(rules[0].is_enabled);
        assert_eq!(rules[0].conditions.len(), 5);
        assert_eq!(rules[0].outcome.lead_time_override, Some(300));
        let browser = rules[0].outcome.browser_override.clone().expect("browser");
        assert_eq!(browser.browser, "chrome");
        assert_eq!(browser.profile_id.as_deref(), Some("Profile 1"));
    }

    #[test]
    fn snake_case_payloads_decode_to_the_same_rules() {
        let camel = json!({
            "id": "rule-1",
            "name": "Same",
            "isEnabled": true,
            "conditions": [
                {"type": "hasMeetingLink", "hasMeetingLink": true},
                {"type": "timeOfDay", "startMinute": 540, "endMinute": 1020}
            ],
            "outcome": {
                "shouldAlert": false,
                "leadTimeOverride": 180,
                "browserOverride": {"browser": "arc", "profileID": "Profile 2"}
            }
        });
        let snake = json!({
            "id": "rule-1",
            "name": "Same",
            "is_enabled": true,
            "conditions": [
                {"type": "has_meeting_link", "has_meeting_link": true},
                {"type": "time_of_day", "start_minute": 540, "end_minute": 1020}
            ],
            "outcome": {
                "should_alert": false,
                "lead_time_override": 180,
                "browser_override": {"browser": "arc", "profile_id": "Profile 2"}
            }
        });

        let camel_rules = parse_rules(&[camel]);
        let snake_rules = parse_rules(&[snake]);

        assert_eq!(camel_rules.len(), 1);
        assert_eq!(camel_rules, snake_rules);
    }

    #[test]
    fn rules_round_trip_through_json_with_swift_keys() {
        let rule = Rule {
            id: "rule-1".to_string(),
            name: "Round trip".to_string(),
            is_enabled: true,
            conditions: vec![
                Condition::TextContains {
                    field: TextField::Title,
                    text: "plan".to_string(),
                },
                Condition::HasMeetingLink {
                    has_meeting_link: true,
                },
            ],
            outcome: RuleOutcome {
                should_alert: false,
                lead_time_override: Some(300),
                browser_override: Some(BrowserSelection {
                    browser: "chrome".to_string(),
                    profile_id: Some("Profile 1".to_string()),
                }),
            },
        };

        let encoded = serde_json::to_value(&rule).expect("rule encodes");
        let decoded: Rule = serde_json::from_value(encoded.clone()).expect("rule decodes");

        assert_eq!(decoded, rule);
        assert_eq!(encoded["isEnabled"], json!(true));
        assert_eq!(encoded["conditions"][0]["type"], json!("textContains"));
        assert_eq!(encoded["outcome"]["shouldAlert"], json!(false));
        assert_eq!(encoded["outcome"]["leadTimeOverride"], json!(300));
        assert_eq!(
            encoded["outcome"]["browserOverride"]["profileID"],
            json!("Profile 1")
        );
    }

    #[test]
    fn a_decision_serializes_with_its_reason_and_rule() {
        let event = sample("serialize", BASE);
        let decision = evaluate(&event, &Preferences::default());
        let encoded = serde_json::to_value(&decision).expect("decision encodes");

        assert_eq!(encoded["enabled"], json!(true));
        assert_eq!(encoded["reason"], json!("eligible"));
        assert_eq!(encoded["lead_seconds"], json!(120));
        assert_eq!(encoded["browser"]["browser"], json!("systemDefault"));
        assert_eq!(encoded["rule"], json!(null));
    }

    #[test]
    fn lead_overrides_accept_every_number_form_swift_writes() {
        // Swift stores `leadTimeOverride` as `TimeInterval`, a Double, so JSON may
        // carry `300`, `300.0` or a fractional step. `import.rs` models the same
        // field as f64 and rounds it; the rule decoder must agree.
        for (value, expected) in [
            (json!(300), Some(300)),
            (json!(300.0), Some(300)),
            (json!(299.4), Some(299)),
            (json!(299.5), Some(300)),
            (json!(-30.4), Some(-30)),
            (json!(0), Some(0)),
            (json!(null), None),
        ] {
            let rule: Rule = serde_json::from_value(json!({
                "name": "Lead",
                "isEnabled": true,
                "conditions": [],
                "outcome": {"shouldAlert": true, "leadTimeOverride": value}
            }))
            .unwrap_or_else(|error| panic!("decode leadTimeOverride {value}: {error}"));

            assert_eq!(rule.outcome.lead_time_override, expected, "{value}");
        }

        let missing: Rule = serde_json::from_value(json!({
            "name": "No lead",
            "isEnabled": true,
            "conditions": [],
            "outcome": {"shouldAlert": true}
        }))
        .expect("a missing lead override still decodes");
        assert_eq!(missing.outcome.lead_time_override, None);
    }

    #[test]
    fn a_fractional_lead_override_still_tunes_the_reminder() {
        let mut event = sample("fractional", BASE);
        event.title = "Fractional".to_string();
        let prefs = prefs_with_rules(vec![json!({
            "name": "Fractional lead",
            "isEnabled": true,
            "conditions": [{"type": "textContains", "field": "title", "text": "fractional"}],
            "outcome": {"shouldAlert": true, "leadTimeOverride": 300.0}
        })]);

        let decision = evaluate(&event, &prefs);

        assert!(decision.enabled);
        assert_eq!(decision.lead_seconds, 300);
        assert_eq!(decision.rule_name.as_deref(), Some("Fractional lead"));
    }

    #[test]
    fn a_rule_without_an_enabled_flag_is_rejected_and_never_suppresses() {
        let mut event = sample("no-flag", BASE);
        event.title = "Planning".to_string();
        let prefs = prefs_with_rules(vec![json!({
            "name": "Silent suppression",
            "conditions": [{"type": "textContains", "field": "title", "text": "plan"}],
            "outcome": {"shouldAlert": false}
        })]);

        let (rules, rejections) = parse_rules_reporting(&prefs.rules);
        let decision = evaluate(&event, &prefs);

        assert!(rules.is_empty(), "a rule must state whether it is enabled");
        assert_eq!(rejections.len(), 1);
        assert_eq!(rejections[0].index, 0);
        assert!(
            rejections[0].message.contains("isEnabled"),
            "{}",
            rejections[0].message
        );
        // Failing toward protection: an unreadable suppression must not silence it.
        assert!(decision.enabled);
        assert_eq!(decision.reason, EligibilityReason::Eligible);
    }

    #[test]
    fn every_unreadable_rule_is_reported_with_its_index() {
        let values = vec![
            json!({"name": "ok", "isEnabled": true, "conditions": [], "outcome": {"shouldAlert": true}}),
            json!({"name": "no outcome", "isEnabled": true, "conditions": []}),
            json!({"name": "unknown condition", "isEnabled": true, "conditions": [{"type": "moonPhase"}], "outcome": {"shouldAlert": false}}),
            json!({"name": "wrong flag", "isEnabled": "yes", "conditions": [], "outcome": {"shouldAlert": true}}),
            json!("not a rule"),
        ];

        let (rules, rejections) = parse_rules_reporting(&values);

        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "ok");
        assert_eq!(
            rejections
                .iter()
                .map(|rejection| rejection.index)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert!(rejections
            .iter()
            .all(|rejection| !rejection.message.is_empty()));
        assert_eq!(parse_rules(&values), rules);
    }

    #[test]
    fn prepend_calendar_rules_keeps_every_shape_it_can_scope() {
        let mut rules: Vec<serde_json::Value> = Vec::new();
        let local = vec![
            json!({"name": "with conditions", "isEnabled": true,
                   "conditions": [{"type": "weekday", "weekday": 6}],
                   "outcome": {"shouldAlert": true}}),
            json!({"name": "without conditions", "isEnabled": true,
                   "outcome": {"shouldAlert": true}}),
            json!({"name": "empty conditions", "isEnabled": true, "conditions": [],
                   "outcome": {"shouldAlert": true, "leadTimeOverride": 300}}),
            json!("junk"),
            json!({"name": "null conditions", "isEnabled": true, "conditions": null,
                   "outcome": {"shouldAlert": true}}),
        ];

        prepend_calendar_rules(&mut rules, "acct::primary", &local);

        let parsed = parse_rules(&rules);
        assert_eq!(
            parsed
                .iter()
                .map(|rule| rule.name.as_str())
                .collect::<Vec<_>>(),
            vec!["with conditions", "without conditions", "empty conditions"]
        );
        assert!(parsed.iter().all(|rule| rule.conditions.first()
            == Some(&Condition::Calendar {
                id: "acct::primary".to_string()
            })));
    }

    #[test]
    fn a_prepended_calendar_wide_rule_applies_to_its_calendar_only() {
        let mut rules: Vec<serde_json::Value> = Vec::new();
        let local = vec![json!({"name": "Calendar quiet", "isEnabled": true,
            "outcome": {"shouldAlert": false}})];
        prepend_calendar_rules(&mut rules, "acct::primary", &local);
        let mut prefs = Preferences::default();
        prefs.rules = rules;
        let own = sample("own", BASE);
        let mut foreign = own.clone();
        foreign.calendar = "acct::other".to_string();

        assert!(!evaluate(&own, &prefs).enabled);
        assert!(evaluate(&foreign, &prefs).enabled);
        assert_eq!(
            evaluate(&foreign, &prefs).reason,
            EligibilityReason::Eligible
        );
    }

    #[test]
    fn prepended_calendar_rules_stay_ahead_of_globals_and_first_match_wins() {
        let local = vec![json!({"name": "Local alert", "isEnabled": true,
            "conditions": [{"type": "textContains", "field": "title", "text": "design"}],
            "outcome": {"shouldAlert": true, "leadTimeOverride": 300}})];
        let mut rules = vec![json!({"name": "Global suppress", "isEnabled": true,
            "conditions": [{"type": "textContains", "field": "title", "text": "review"}],
            "outcome": {"shouldAlert": false}})];
        prepend_calendar_rules(&mut rules, "acct::primary", &local);
        let mut prefs = Preferences::default();
        prefs.rules = rules;
        let mut event = sample("order", BASE);
        event.title = "Design review".to_string();

        let decision = evaluate(&event, &prefs);
        assert!(decision.enabled);
        assert_eq!(decision.rule_name.as_deref(), Some("Local alert"));
        assert_eq!(decision.lead_seconds, 300);

        event.calendar = "acct::other".to_string();
        let foreign = evaluate(&event, &prefs);
        assert!(!foreign.enabled);
        assert_eq!(foreign.rule_name.as_deref(), Some("Global suppress"));
    }

    #[test]
    fn an_out_of_range_offset_never_falls_back_to_utc() {
        // 2026-05-22T23:30:00Z is Friday 23:30 in UTC and Saturday 00:30 at +01:00.
        let late_friday = sample("late-friday", 1_779_492_600);
        let friday = Condition::Weekday { weekday: 6 };
        let half_past_eleven = Condition::TimeOfDay {
            start_minute: 23 * 60 + 30,
            end_minute: 23 * 60 + 30,
        };

        assert!(matches_at_offset(&friday, &late_friday, 0));
        assert!(!matches_at_offset(&friday, &late_friday, 3_600));

        // An offset outside the fixed-offset range cannot describe a civil time.
        // Refusing to interpret it must not mean pretending the zone is UTC.
        for offset in [100_000, -100_000, i32::MAX, i32::MIN] {
            assert!(
                !matches_at_offset(&friday, &late_friday, offset),
                "weekday matched at offset {offset}"
            );
            assert!(
                !matches_at_offset(&half_past_eleven, &late_friday, offset),
                "time of day matched at offset {offset}"
            );
        }
    }

    #[test]
    fn a_rule_that_needs_an_impossible_offset_cannot_suppress() {
        // Friday 23:30 UTC. At +01:00 the meeting is already Saturday, so a
        // Friday rule does not match; an impossible offset must behave the same
        // way instead of silently using UTC and suppressing the reminder.
        let late_friday = sample("late-friday", 1_779_492_600);
        let prefs = prefs_with_rules(vec![json!({
            "name": "Suppress Friday",
            "isEnabled": true,
            "conditions": [{"type": "weekday", "weekday": 6}],
            "outcome": {"shouldAlert": false}
        })]);

        assert!(!evaluate_at_offset(&late_friday, &prefs, 0).enabled);
        assert!(evaluate_at_offset(&late_friday, &prefs, 3_600).enabled);

        let impossible = evaluate_at_offset(&late_friday, &prefs, 100_000);
        assert!(impossible.enabled);
        assert_eq!(impossible.reason, EligibilityReason::Eligible);
        assert_eq!(impossible.rule, None);
    }

    #[test]
    fn an_unreadable_timestamp_never_matches_a_civil_condition() {
        // A start time that cannot be represented is not treated as the epoch.
        // One step inside the maximum keeps the helper's end time from overflowing.
        let unreadable = sample("unreadable", i64::MAX - HALF_HOUR);

        assert!(!matches(&Condition::Weekday { weekday: 1 }, &unreadable));
        assert!(!matches(
            &Condition::TimeOfDay {
                start_minute: 0,
                end_minute: 1_439
            },
            &unreadable
        ));
    }

    #[test]
    fn civil_conditions_agree_with_independent_day_and_minute_arithmetic() {
        // 1970-01-01 was a Thursday, which is Swift weekday 5 (Sunday is 1).
        let instants = [
            0,
            -1,
            BASE,
            BASE + 13 * 3_600 + 1_800,
            1_774_744_200,
            1_792_888_200,
            1_779_492_600,
        ];
        let offsets = [0, 3_600, -25_200, 50_400, -39_600];

        for seconds in instants {
            for offset in offsets {
                let shifted = seconds + i64::from(offset);
                let days = shifted.div_euclid(86_400);
                let weekday = ((days + 4).rem_euclid(7) + 1) as i32;
                let minute = (shifted.rem_euclid(86_400) / 60) as i32;
                let event = sample("civil", seconds);

                assert!(
                    matches_at_offset(&Condition::Weekday { weekday }, &event, offset),
                    "{seconds} {offset}"
                );
                assert!(
                    matches_at_offset(
                        &Condition::TimeOfDay {
                            start_minute: minute,
                            end_minute: minute
                        },
                        &event,
                        offset
                    ),
                    "{seconds} {offset}"
                );
                let other = (minute + 1) % 1_440;
                assert!(
                    !matches_at_offset(
                        &Condition::TimeOfDay {
                            start_minute: other,
                            end_minute: other
                        },
                        &event,
                        offset
                    ),
                    "{seconds} {offset}"
                );
            }
        }
    }

    #[test]
    fn dst_transition_instants_follow_the_caller_offset() {
        // Europe/Berlin, 2026-03-29: at 00:30Z the zone is still +01:00 (01:30 local),
        // an hour later it is +02:00 (03:30 local). The same instant therefore has a
        // different civil time, and the engine uses the offset it is given.
        let spring = 1_774_744_200;
        // Europe/Berlin, 2026-10-25: at 00:30Z the zone is +02:00 (02:30 local), an
        // hour later +01:00 (01:30 local).
        let autumn = 1_792_888_200;
        let half_past_one = Condition::TimeOfDay {
            start_minute: 90,
            end_minute: 90,
        };

        let spring_event = sample("spring", spring);
        assert!(matches_at_offset(&half_past_one, &spring_event, 3_600));
        assert!(!matches_at_offset(&half_past_one, &spring_event, 7_200));
        // Both offsets still agree that 2026-03-29 is a Sunday.
        for offset in [3_600, 7_200] {
            assert!(matches_at_offset(
                &Condition::Weekday { weekday: 1 },
                &spring_event,
                offset
            ));
        }

        let autumn_event = sample("autumn", autumn);
        assert!(matches_at_offset(&half_past_one, &autumn_event, 3_600));
        assert!(!matches_at_offset(&half_past_one, &autumn_event, 7_200));
    }

    #[test]
    fn an_unknown_event_type_raw_value_still_reaches_the_rule_engine() {
        let mut event = sample("unknown-type", BASE);
        event.event_type = EventType::Unknown;
        let mut preference = CalendarPreference::defaults(&event.calendar);
        preference.event_types.insert("unknown".to_string());
        let mut prefs = prefs_with_calendar(&event.calendar, preference);
        prefs.rules = vec![json!({
            "name": "Known unknown",
            "isEnabled": true,
            "conditions": [{"type": "eventType", "eventType": "unknown"}],
            "outcome": RuleOutcome::suppress()
        })];

        let decision = evaluate(&event, &prefs);

        assert!(!decision.enabled);
        assert_eq!(decision.reason, EligibilityReason::RuleSuppressed);
    }
}
