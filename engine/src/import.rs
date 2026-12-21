//! Import of the state the Swift app wrote, from bytes only.
//!
//! The Rust rewrite starts without any existing user state. This module reads the three
//! Swift-written payloads and returns engine values, so the new app can carry a person's
//! settings, snoozes and cached agenda forward without asking them to reconfigure.
//!
//! | Entry point | Swift source | Bytes |
//! | --- | --- | --- |
//! | [`preferences`] | `AppSettingsSnapshot`, stored as `Data` under the `meetingShield.settings.v1` preference | Raw JSON or an XML or binary property list containing it |
//! | [`reminders`] | `ReminderStateStore`, `Application Support/MeetingShield/reminder-state.json` | The JSON array `JSONEncoder` wrote |
//! | [`cache`] | `EventCacheStore`, `Application Support/MeetingShield/event-cache.json` | The JSON envelope `JSONEncoder` wrote |
//!
//! # Boundaries
//!
//! * **Bytes in, values out.** Nothing here reads a file, resolves a path, opens a socket or
//!   writes a store. The caller reads the bytes it is allowed to read and decides what to
//!   keep; the input slice is never modified, and no source file is replaced or deleted.
//! * **No credentials.** The OAuth client identifier in the settings payload is dropped and
//!   reported as [`ImportNote::CredentialsOmitted`]. No token, key or secret is read.
//! * **No guessing.** An unknown enum value, a truncated payload or two cached records that
//!   share one occurrence but disagree all fail with [`ImportError`]. A payload that merely
//!   lacks an optional field falls back to the engine's default, exactly as the Swift
//!   decoder does.
//!
//! # Value conversions
//!
//! * Swift `Date` values are JSON doubles counting seconds from 2001-01-01T00:00:00Z.
//!   [`REFERENCE_DATE_UNIX_SECONDS`] converts them to Unix seconds, rounded to the nearest
//!   second because [`crate::Meeting`] carries whole seconds. Every date field in the three
//!   payloads goes through that one function; the private `SwiftDate` raw type makes the
//!   conversion explicit at each field.
//! * `TimeInterval` settings values (lead time, snooze duration, lead override) are plain
//!   seconds, not dates; they are rounded without the reference offset. The private
//!   `SwiftDuration` type keeps them apart from dates at compile time.
//! * Occurrence identity keeps the stored `Date` exact, as Swift's `OccurrenceKey` does, so
//!   two records that differ only below one second stay distinct. Imported instants are
//!   rounded for the engine's whole-second API; only identity and the `>=` tie-break between
//!   duplicate reminder records use the unrounded value.
//! * Swift set payloads are JSON arrays of raw-value strings. They keep the raw values, so
//!   [`crate::Preferences`] stores the same strings its filter compares against.
//! * Calendar identifiers are imported verbatim. The Swift mapper already scopes them as
//!   `<account>::<calendar>`, which is the engine's convention too; an unscoped identifier
//!   is reported as [`ImportNote::CalendarWithoutAccountScope`] rather than rewritten.
//! * A reminder key is classified in three ways, matching Swift: [`ReminderScope::Scoped`]
//!   (both ids), [`ReminderScope::Legacy`] (neither) and [`ReminderScope::Partial`] (exactly
//!   one, which Swift neither scopes nor migrates).
//! * Use [`crate::migration::preview`] with both original byte buffers to verify Swift
//!   dismissals and acknowledgements, preserve fractional recurrence identities and obtain
//!   a per-record outcome. [`ImportedReminders::preview_scheduler`] is the conservative
//!   compatibility path for already rounded inputs.
//!
//! # Limits
//!
//! * Only the top-level settings Data value is imported from a preferences domain.
//! * Swift keeps per-calendar rules beside the global list. Import merges them into the one
//!   [`crate::Preferences::rules`] list with [`crate::rules::prepend_calendar_rules`], which
//!   scopes each rule to its calendar and puts it ahead of the global rules, matching Swift's
//!   `calendarSettings.rules + settings.rules` evaluation order. The original split is not
//!   recoverable from the imported value.
//! * [`cache`] returns scheduling data. [`crate::display::display`] preserves display
//!   names, calendar colours, access roles and coverage windows from the same input.
//! * Unknown payload keys are ignored, as the Swift decoder ignores them. A date field that
//!   a later Swift version adds is therefore not imported until this module is extended.
//! * [`cache`] widens the identity of a fractional recurrence origin before it drops the raw
//!   date, because [`crate::Meeting`] carries whole seconds: two instances in one second would
//!   otherwise share one scheduler key. `exact_cache` returns the unmodified ids and the raw
//!   dates for the migration path, which schedules them itself.
//! * The importer does not apply settings filters. Pass the imported [`crate::Preferences`]
//!   to [`crate::storage::CacheStore::retained_snapshot`] or to
//!   [`crate::Scheduler::reconcile_events`], as the caller does for live data.
//!
//! # Fixtures
//!
//! `engine/tests/fixtures/import/` holds synthetic payloads written in the shapes Swift
//! produces. They are embedded at compile time with `include_bytes!`, so the tests read no
//! file at run time either.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::Deserialize;

use crate::calendar::{self, Busy, EventStatus, EventType, NormalizedEvent, Rsvp};
use crate::links::MeetingLink;
use crate::preferences::{BrowserSelection, CalendarPreference, Preferences, VisibilityWindow};
use crate::rules::prepend_calendar_rules;
use crate::storage::{AccountCache, CacheEnvelope};
use crate::Meeting;

/// Seconds from 1970-01-01 to 2001-01-01, the Swift `Date` reference date.
pub const REFERENCE_DATE_UNIX_SECONDS: i64 = 978_307_200;

/// The preference key the Swift app stores its settings `Data` under.
pub const SWIFT_PREFERENCES_KEY: &str = "meetingShield.settings.v1";

/// The Swift refresh cache file name inside its application-support folder.
pub const SWIFT_CACHE_FILE_NAME: &str = "event-cache.json";

/// The Swift reminder state file name inside its application-support folder.
pub const SWIFT_REMINDER_FILE_NAME: &str = "reminder-state.json";

/// The browser identifiers `BrowserKind` accepts, in its declaration order.
const BROWSER_KINDS: [&str; 5] = ["systemDefault", "safari", "chrome", "arc", "chromium"];

/// The visibility kinds `MenuVisibilityKind` accepts.
const VISIBILITY_KINDS: [&str; 4] = ["nextMeetingOnly", "nextHours", "today", "nextDays"];

/// The event types `EventType` accepts, including its unknown case.
const EVENT_TYPES: [&str; 7] = [
    "default",
    "focusTime",
    "outOfOffice",
    "workingLocation",
    "birthday",
    "fromGmail",
    "unknown",
];

/// The RSVP values `RSVPStatus` accepts.
const RSVP_STATUSES: [&str; 5] = [
    "accepted",
    "tentative",
    "needsAction",
    "declined",
    "unknown",
];

/// The busy values `BusyState` accepts.
const BUSY_STATES: [&str; 3] = ["busy", "free", "unknown"];

/// Why a Swift payload could not be imported.
#[derive(Debug)]
pub enum ImportError {
    /// The bytes are a container this module does not decode.
    UnsupportedContainer(&'static str),
    /// The property list has no `meetingShield.settings.v1` data value.
    MissingPreferencesValue,
    /// The settings value is not valid base64.
    InvalidBase64,
    /// A raw value is outside the enum the Swift model accepts.
    UnknownValue {
        /// The payload key or field the value came from.
        field: &'static str,
        /// The rejected value.
        value: String,
    },
    /// Two cached records share one occurrence identity but carry different content.
    ConflictingOccurrence {
        /// The shared occurrence, in readable form.
        occurrence: String,
    },
    /// The bytes are not the JSON shape this entry point expects.
    Decode(serde_json::Error),
}

impl fmt::Display for ImportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportError::UnsupportedContainer(reason) => {
                write!(formatter, "unsupported Swift payload container: {reason}")
            }
            ImportError::MissingPreferencesValue => write!(
                formatter,
                "the property list has no {SWIFT_PREFERENCES_KEY} data value"
            ),
            ImportError::InvalidBase64 => {
                formatter.write_str("the settings data value is not valid base64")
            }
            ImportError::UnknownValue { field, value } => write!(
                formatter,
                "the Swift payload has an unsupported {field} value {value:?}"
            ),
            ImportError::ConflictingOccurrence { occurrence } => write!(
                formatter,
                "two cached events share the occurrence {occurrence} but differ"
            ),
            ImportError::Decode(error) => {
                write!(formatter, "the Swift payload could not be decoded: {error}")
            }
        }
    }
}

impl std::error::Error for ImportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ImportError::Decode(error) => Some(error),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for ImportError {
    fn from(error: serde_json::Error) -> Self {
        ImportError::Decode(error)
    }
}

/// A tolerated difference between the Swift payload and the engine's model.
///
/// A note never blocks an import; it tells the caller what was adapted so the change can be
/// shown or logged. Order is deterministic: payload fields first, then sorted identifier
/// collections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportNote {
    /// The removed `visibleWindowDays` key supplied the menu window.
    LegacyVisibilityDays(i32),
    /// The OAuth client identifier was not imported.
    CredentialsOmitted,
    /// A per-calendar entry is stored under a different id than its own `calendarID`.
    CalendarSettingKeyMismatch {
        /// The map key, which is authoritative for lookups.
        key: String,
        /// The `calendarID` the value carries.
        calendar: String,
    },
    /// A calendar identifier has no `<account>::<calendar>` scope.
    CalendarWithoutAccountScope {
        /// The identifier as stored.
        calendar: String,
    },
    /// A reminder record has neither an account nor a calendar scope.
    LegacyReminderState {
        /// The occurrence, in readable form.
        occurrence: String,
    },
    /// Two reminder records shared an occurrence; the later update was kept.
    DuplicateReminderResolved {
        /// The occurrence, in readable form.
        occurrence: String,
    },
    /// An exact duplicate cached event collapsed onto the first copy.
    DuplicateCacheEventCollapsed {
        /// The occurrence, in readable form.
        occurrence: String,
    },
    /// A reminder key carries exactly one of account and calendar.
    PartialReminderScope {
        /// The occurrence, in readable form.
        occurrence: String,
    },
    /// A cache account entry carries a different id than its dictionary key.
    AccountEntryMismatch {
        /// The dictionary key, which Swift uses for filtering and lookups.
        key: String,
        /// The `account.id` the value carries.
        account: String,
    },
    /// The account entry had no coverage; its calendar list supplied the ids.
    CoverageInferredFromCalendars {
        /// The account the entry belongs to.
        account: String,
    },
}

impl fmt::Display for ImportNote {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportNote::LegacyVisibilityDays(days) => write!(
                formatter,
                "the removed visibleWindowDays key supplied the menu window: {days} day(s)"
            ),
            ImportNote::CredentialsOmitted => formatter.write_str(
                "the OAuth client identifier was not imported; credentials stay out of the engine",
            ),
            ImportNote::CalendarSettingKeyMismatch { key, calendar } => write!(
                formatter,
                "the calendar settings entry {key} carries the calendar id {calendar}"
            ),
            ImportNote::CalendarWithoutAccountScope { calendar } => write!(
                formatter,
                "the calendar id {calendar} has no <account>::<calendar> scope"
            ),
            ImportNote::LegacyReminderState { occurrence } => {
                write!(
                    formatter,
                    "the reminder state {occurrence} has no account scope"
                )
            }
            ImportNote::DuplicateReminderResolved { occurrence } => write!(
                formatter,
                "duplicate reminder state for {occurrence} collapsed onto the later update"
            ),
            ImportNote::DuplicateCacheEventCollapsed { occurrence } => write!(
                formatter,
                "an exact duplicate cached event for {occurrence} collapsed onto the first copy"
            ),
            ImportNote::PartialReminderScope { occurrence } => write!(
                formatter,
                "the reminder state {occurrence} carries only one of an account and a calendar"
            ),
            ImportNote::AccountEntryMismatch { key, account } => write!(
                formatter,
                "the cache account entry {key} carries the account id {account}"
            ),
            ImportNote::CoverageInferredFromCalendars { account } => write!(
                formatter,
                "account {account} has no coverage; its calendar list supplied the ids"
            ),
        }
    }
}

/// The result of [`preferences`].
#[derive(Clone, Debug, PartialEq)]
pub struct ImportedPreferences {
    /// The settings, already normalized the way the Swift store normalizes on read.
    pub preferences: Preferences,
    /// Adaptations the caller may want to show.
    pub notes: Vec<ImportNote>,
}

/// The result of [`reminders`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedReminders {
    /// The durable records, ordered by the exact occurrence identity Swift keys them by.
    pub records: Vec<ImportedReminder>,
    /// Adaptations the caller may want to show.
    pub notes: Vec<ImportNote>,
}

impl ImportedReminders {
    /// Build a separate preview without touching existing scheduler state. Only
    /// scoped snoozes and mutes can be verified without Swift fingerprints.
    ///
    /// A record is skipped when its whole-second identity matches more than one event or is
    /// claimed by more than one record, when the record carries a fingerprint-bound dismissal
    /// or acknowledgement, and when it names both a mute and a snooze. An event whose id
    /// carries a widened fractional-origin identity is never named by a whole-second reminder
    /// key, so it is left alone rather than matched by rounding.
    pub fn preview_scheduler(
        &self,
        events: &[crate::calendar::NormalizedEvent],
        now: i64,
        preferences: &crate::Preferences,
    ) -> crate::Scheduler {
        let mut scheduler = crate::Scheduler::default();
        scheduler.reconcile_events(events, now, preferences);

        // The engine's identity is whole seconds, so more than one event, or more than one
        // record, can share it. An action on such a match would silence a reminder the record
        // was never about, so ambiguous matches are skipped.
        let mut matches: Vec<Vec<usize>> = Vec::with_capacity(self.records.len());
        for record in &self.records {
            let key = &record.occurrence;
            if !key.is_scoped() || key.provider != "google" || record.legacy_migration_blocked {
                matches.push(Vec::new());
                continue;
            }
            matches.push(
                events
                    .iter()
                    .enumerate()
                    .filter(|(_, event)| {
                        Some(event.account.as_str()) == key.account.as_deref()
                            && Some(event.calendar.as_str()) == key.calendar.as_deref()
                            && event.id == key.event
                            && event.original_start == key.original_start
                    })
                    .map(|(index, _)| index)
                    .collect(),
            );
        }
        let mut claims = vec![0usize; events.len()];
        for candidates in &matches {
            if let [index] = candidates.as_slice() {
                claims[*index] += 1;
            }
        }

        for (record, candidates) in self.records.iter().zip(&matches) {
            let [index] = candidates.as_slice() else {
                continue;
            };
            if claims[*index] != 1 {
                continue;
            }
            // A dismissal and an acknowledgement are fingerprint-bound. The engine cannot
            // verify the fingerprint, so a record carrying one never replays a partial
            // action: the occurrence may have changed since Swift wrote it.
            if record.dismissed_fingerprint.is_some() || record.acknowledgement.is_some() {
                continue;
            }
            // Mute and snooze suppress over different scopes and the record does not say
            // which one the owner meant.
            if record.muted_until_event_end && record.snoozed_until.is_some() {
                continue;
            }
            let event = &events[*index];
            if event.end <= now || !crate::rules::evaluate(event, preferences).enabled {
                continue;
            }
            let meeting = crate::Scheduler::meeting_for_event(event);
            if record.muted_until_event_end {
                scheduler.restore_scoped(&meeting, crate::scheduler::RestoredAction::Mute, event);
            } else if let Some(until) = record.snoozed_until.filter(|until| *until > now) {
                scheduler.restore_scoped(
                    &meeting,
                    crate::scheduler::RestoredAction::Snooze(until),
                    event,
                );
            }
        }
        scheduler
    }

    /// How many records carry no account/calendar scope (Swift's legacy keys).
    pub fn legacy_count(&self) -> usize {
        self.records
            .iter()
            .filter(|record| record.is_legacy())
            .count()
    }

    /// The meeting ids whose reminder the owner muted until the occurrence ends.
    ///
    /// A mute has no material fingerprint, so it survives the import: resolve these ids to
    /// meetings and apply the engine's mute action. Order is by id.
    pub fn muted(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .records
            .iter()
            .filter(|record| record.muted_until_event_end)
            .filter_map(ImportedReminder::meeting_id)
            .collect();
        ids.sort();
        ids
    }

    /// The snooze deadlines that map onto an engine meeting identity.
    ///
    /// Only scoped `google` records appear, as `(meeting id, deadline)` pairs ordered by id.
    /// These compatibility IDs use whole seconds. Use [`crate::migration::preview`]
    /// to replay fractional origins and verify the exact target before restoring.
    pub fn snoozes(&self) -> Vec<(String, i64)> {
        let mut deadlines: Vec<(String, i64)> = self
            .records
            .iter()
            .filter_map(|record| {
                let id = record.meeting_id()?;
                let until = record.snoozed_until?;
                Some((id, until))
            })
            .collect();
        deadlines.sort();
        deadlines
    }
}

/// The result of [`cache`].
#[derive(Clone, Debug, PartialEq)]
pub struct ImportedCache {
    /// Unix seconds when the Swift app fetched the payload.
    pub cached_at: i64,
    /// The cached occurrences, in payload order, with exact duplicates collapsed.
    ///
    /// Fractional recurrence origins carry the scheduler's widened identity
    /// (`schedule_event`); integral origins are unchanged.
    pub events: Vec<NormalizedEvent>,
    /// Per-account coverage, keyed by account id.
    pub accounts: BTreeMap<String, AccountCache>,
    /// Adaptations the caller may want to show.
    pub notes: Vec<ImportNote>,
}

impl ImportedCache {
    /// The cached occurrences as engine meetings, ready for an agenda or a reminder pass.
    ///
    /// Cancelled events are included: the cache retains what the provider returned, and
    /// eligibility filtering belongs to [`crate::Scheduler::reconcile_events`].
    pub fn meetings(&self) -> Vec<Meeting> {
        self.events
            .iter()
            .map(NormalizedEvent::to_meeting)
            .collect()
    }

    /// A cache envelope that [`crate::storage::CacheStore`] can persist.
    pub fn envelope(&self) -> CacheEnvelope {
        CacheEnvelope {
            cached_at: self.cached_at,
            events: self.meetings(),
            accounts: self.accounts.clone(),
        }
    }
}

/// How much of a reminder occurrence key is scoped to an account and calendar.
///
/// Swift distinguishes a scoped key (`isScoped`, both ids present) from a legacy key
/// (`isLegacy`, both absent). A key with only one id is neither, and Swift neither uses nor
/// migrates it. Treating that third state as legacy would report the wrong thing and could
/// resolve a state the Swift app refuses to touch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReminderScope {
    /// Both the account and the calendar are present.
    Scoped,
    /// Neither the account nor the calendar is present.
    Legacy,
    /// Exactly one of the account and the calendar is present.
    Partial,
}

/// The identifier components of one reminder record.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ImportedOccurrenceKey {
    /// The provider id, usually `google`.
    pub provider: String,
    /// The provider's event id.
    pub event: String,
    /// The original start of the recurring instance, in Unix seconds.
    pub original_start: Option<i64>,
    /// The account the occurrence belongs to, when the key is scoped.
    pub account: Option<String>,
    /// The account-scoped calendar id, when the key is scoped.
    pub calendar: Option<String>,
}

impl ImportedOccurrenceKey {
    /// The key's scope, in Swift's own three-way classification.
    pub fn scope(&self) -> ReminderScope {
        match (&self.account, &self.calendar) {
            (Some(_), Some(_)) => ReminderScope::Scoped,
            (None, None) => ReminderScope::Legacy,
            _ => ReminderScope::Partial,
        }
    }

    /// Whether the key names both an account and a calendar.
    pub fn is_scoped(&self) -> bool {
        self.scope() == ReminderScope::Scoped
    }

    /// Whether the key names neither an account nor a calendar.
    pub fn is_legacy(&self) -> bool {
        self.scope() == ReminderScope::Legacy
    }

    /// Whether the key names exactly one of an account and a calendar.
    pub fn is_partial(&self) -> bool {
        self.scope() == ReminderScope::Partial
    }

    /// The engine meeting id this occurrence maps to, when one exists.
    ///
    /// Returns `None` for a legacy key and for a provider other than `google`, because the
    /// engine's identity is built for Google occurrences only.
    pub fn meeting_id(&self) -> Option<String> {
        if self.provider != "google" {
            return None;
        }
        let account = self.account.as_deref()?;
        let calendar = self.calendar.as_deref()?;
        Some(calendar::occurrence_id(
            account,
            calendar,
            &self.event,
            self.original_start,
        ))
    }
}

impl fmt::Display for ImportedOccurrenceKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.account, &self.calendar) {
            (Some(account), Some(calendar)) => {
                write!(formatter, "{account}::{calendar}::{}", self.event)?;
            }
            _ => write!(formatter, "{}:{}", self.provider, self.event)?,
        }
        if let Some(original) = self.original_start {
            write!(formatter, "@{original}")?;
        }
        Ok(())
    }
}

/// A material fingerprint the Swift app computed with SHA-256.
///
/// Verified against the original cache dates by [`crate::migration::preview`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedFingerprint(pub String);

/// An imported acknowledgement of a meeting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedAcknowledgement {
    /// The material fingerprint the owner acknowledged.
    pub fingerprint: ImportedFingerprint,
    /// When the acknowledged occurrence ends, in Unix seconds.
    pub event_end: i64,
}

/// One durable reminder record, as the Swift store held it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedReminder {
    /// Which occurrence the record belongs to.
    pub occurrence: ImportedOccurrenceKey,
    /// The snooze deadline in Unix seconds, if one was stored.
    pub snoozed_until: Option<i64>,
    /// The fingerprint the owner dismissed, if any.
    pub dismissed_fingerprint: Option<ImportedFingerprint>,
    /// Whether the reminder was muted until the occurrence ended.
    pub muted_until_event_end: bool,
    /// The acknowledgement, if the owner joined.
    pub acknowledgement: Option<ImportedAcknowledgement>,
    /// When the record was last written, in Unix seconds.
    pub updated_at: i64,
    /// The deadline Swift allowed for resolving a legacy key.
    pub legacy_recovery_deadline: Option<i64>,
    /// Whether Swift blocked migrating this legacy key.
    pub legacy_migration_blocked: bool,
    /// The scoped source Swift observed for a legacy key.
    pub legacy_observed_source: Option<ImportedOccurrenceKey>,
}

impl ImportedReminder {
    /// Whether the record has neither an account nor a calendar scope.
    ///
    /// A half-scoped key is not legacy: Swift neither scopes it nor migrates it, so the
    /// record is reported through [`ImportNote::PartialReminderScope`] instead.
    pub fn is_legacy(&self) -> bool {
        self.occurrence.is_legacy()
    }

    /// The engine meeting id this record maps to, when one exists.
    pub fn meeting_id(&self) -> Option<String> {
        self.occurrence.meeting_id()
    }
}

/// Import the Swift settings payload.
///
/// Accepts the JSON `Data` value the app wrote under [`SWIFT_PREFERENCES_KEY`], or an XML
/// or binary property list that contains that data value. The result is
/// normalized, matching the Swift store's read path.
pub fn preferences(bytes: &[u8]) -> Result<ImportedPreferences, ImportError> {
    let json = preferences_json(bytes)?;
    let raw: RawPreferences = serde_json::from_slice(&json)?;
    imported_preferences(raw)
}

/// Import the Swift reminder state file.
///
/// The payload is the JSON array `JSONEncoder` wrote. Duplicate occurrence keys keep the
/// record with the later `updatedAt`, as the Swift store does when it loads.
pub fn reminders(bytes: &[u8]) -> Result<ImportedReminders, ImportError> {
    let (parsed, notes) = reminder_parts(bytes)?;
    Ok(ImportedReminders {
        records: parsed.into_iter().map(|entry| entry.record).collect(),
        notes,
    })
}

/// One accepted reminder record with its exact identity and raw acknowledgement end.
#[derive(Clone, Debug, PartialEq)]
struct ParsedReminder {
    identity: ReminderIdentity,
    record: ImportedReminder,
    acknowledgement_end: Option<SwiftDate>,
}

fn reminder_parts(bytes: &[u8]) -> Result<(Vec<ParsedReminder>, Vec<ImportNote>), ImportError> {
    let raw: Vec<RawReminderState> = serde_json::from_slice(bytes)?;
    let mut notes = Vec::new();
    let mut records: BTreeMap<ReminderIdentity, (SwiftDate, ParsedReminder)> = BTreeMap::new();

    for state in raw {
        let identity = state.occurrence.identity();
        let occurrence = state.occurrence.into_key();
        let updated_at = state.updated_at;
        let acknowledgement_end = state
            .acknowledgement
            .as_ref()
            .map(|acknowledgement| acknowledgement.event_end);
        let reminder = ImportedReminder {
            occurrence: occurrence.clone(),
            snoozed_until: state.snoozed_until.map(SwiftDate::unix_seconds),
            dismissed_fingerprint: state
                .dismissed_fingerprint
                .map(|value| ImportedFingerprint(value.value)),
            muted_until_event_end: state.muted_until_event_end,
            acknowledgement: state
                .acknowledgement
                .map(|acknowledgement| ImportedAcknowledgement {
                    fingerprint: ImportedFingerprint(acknowledgement.fingerprint.value),
                    event_end: acknowledgement.event_end.unix_seconds(),
                }),
            updated_at: updated_at.unix_seconds(),
            legacy_recovery_deadline: state.legacy_recovery_deadline.map(SwiftDate::unix_seconds),
            legacy_migration_blocked: state.legacy_migration_blocked.unwrap_or(false),
            legacy_observed_source: state.legacy_observed_source.map(RawOccurrenceKey::into_key),
        };

        let label = occurrence.to_string();
        match occurrence.scope() {
            ReminderScope::Scoped => {}
            ReminderScope::Legacy => notes.push(ImportNote::LegacyReminderState {
                occurrence: label.clone(),
            }),
            ReminderScope::Partial => notes.push(ImportNote::PartialReminderScope {
                occurrence: label.clone(),
            }),
        }

        let parsed = ParsedReminder {
            identity: identity.clone(),
            record: reminder,
            acknowledgement_end,
        };
        match records.entry(identity) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert((updated_at, parsed));
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                notes.push(ImportNote::DuplicateReminderResolved { occurrence: label });
                // Swift keeps the new value when the stamps are equal: `>=`.
                if updated_at >= slot.get().0 {
                    slot.insert((updated_at, parsed));
                }
            }
        }
    }

    Ok((
        records.into_values().map(|(_, parsed)| parsed).collect(),
        notes,
    ))
}

/// One cached event with the Swift `Date` values exactly as stored.
///
/// Crate-internal: the migration path needs sub-second scheduling identity, which
/// [`crate::Meeting`] and [`NormalizedEvent`] cannot carry.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExactEvent {
    /// The event converted to engine types, with whole-second dates.
    pub event: NormalizedEvent,
    /// The provider id, usually `google`.
    pub provider: String,
    /// `originalStartDate` as stored, in Swift reference seconds.
    pub original: Option<f64>,
    /// `startDate` as stored, in Swift reference seconds.
    pub start: f64,
    /// `endDate` as stored, in Swift reference seconds.
    pub end: f64,
}

/// Import the cache without rounding its identity or its content to whole seconds.
///
/// Conflicts that whole-second rounding would hide are rejected, exactly as Swift rejects
/// them when it loads the file.
pub(crate) fn exact_cache(bytes: &[u8]) -> Result<Vec<ExactEvent>, ImportError> {
    let parsed = cache_parts(bytes)?.events;
    Ok(parsed
        .into_iter()
        .map(|entry| ExactEvent {
            provider: entry.provider,
            original: entry.original.map(SwiftDate::raw),
            start: entry.start.raw(),
            end: entry.end.raw(),
            event: entry.event,
        })
        .collect())
}

/// One reminder record with the Swift `Date` values exactly as stored.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExactReminder {
    /// The record converted to engine types, with whole-second dates.
    pub record: ImportedReminder,
    /// `occurrenceKey.originalStartDate` as stored, in Swift reference seconds.
    pub original: Option<f64>,
    /// `acknowledgement.eventEnd` as stored, in Swift reference seconds.
    pub acknowledgement_end: Option<f64>,
}

/// Import reminder state without rounding its dates to whole seconds.
pub(crate) fn exact_reminders(bytes: &[u8]) -> Result<Vec<ExactReminder>, ImportError> {
    let (parsed, _notes) = reminder_parts(bytes)?;
    Ok(parsed
        .into_iter()
        .map(|entry| ExactReminder {
            original: entry.identity.original_start.map(SwiftDate::raw),
            acknowledgement_end: entry.acknowledgement_end.map(SwiftDate::raw),
            record: entry.record,
        })
        .collect())
}

/// Import the Swift refresh cache.
///
/// The payload is the JSON envelope `JSONEncoder` wrote. Events that share an occurrence but
/// disagree are rejected; exact duplicates collapse.
pub fn cache(bytes: &[u8]) -> Result<ImportedCache, ImportError> {
    let parts = cache_parts(bytes)?;
    Ok(ImportedCache {
        cached_at: parts.cached_at.unix_seconds(),
        // A fractional recurrence origin cannot survive the whole-second event id, so the
        // scheduling identity is widened before the raw date is dropped. `exact_cache`
        // deliberately returns the unmodified ids for callers that schedule themselves.
        events: parts
            .events
            .into_iter()
            .map(|entry| {
                crate::migration::schedule_event(&entry.event, entry.original.map(SwiftDate::raw))
            })
            .collect(),
        accounts: parts.accounts,
        notes: parts.notes,
    })
}

/// One accepted cached event with both its raw Swift dates and its engine form.
#[derive(Clone, Debug, PartialEq)]
struct ParsedCachedEvent {
    provider: String,
    original: Option<SwiftDate>,
    start: SwiftDate,
    end: SwiftDate,
    updated_at: Option<SwiftDate>,
    event: NormalizedEvent,
}

/// Parse the cache, collapse exact duplicates and reject any other shared occurrence.
///
/// The comparison uses every stored `Date`, not the whole-second projection: two records that
/// differ only below one second are a conflict in Swift, so they must not look like duplicates
/// here.
/// A parsed cache file, shared by [`cache`] and [`exact_cache`].
struct CacheParts {
    cached_at: SwiftDate,
    events: Vec<ParsedCachedEvent>,
    accounts: BTreeMap<String, AccountCache>,
    notes: Vec<ImportNote>,
}

fn cache_parts(bytes: &[u8]) -> Result<CacheParts, ImportError> {
    let RawCache {
        cached_at,
        events: raw_events,
        accounts: raw_accounts,
    } = serde_json::from_slice(bytes)?;

    let mut notes = Vec::new();
    let mut seen: BTreeMap<CacheIdentity, ParsedCachedEvent> = BTreeMap::new();
    let mut events = Vec::with_capacity(raw_events.len());
    let mut unscoped: BTreeSet<String> = BTreeSet::new();

    for raw_event in raw_events {
        let identity = raw_event.identity();
        let parsed = raw_event.into_parsed()?;
        if !is_scoped_calendar_id(&parsed.event.calendar) {
            unscoped.insert(parsed.event.calendar.clone());
        }
        if let Some(existing) = seen.get(&identity) {
            if existing != &parsed {
                return Err(ImportError::ConflictingOccurrence {
                    occurrence: identity.to_string(),
                });
            }
            notes.push(ImportNote::DuplicateCacheEventCollapsed {
                occurrence: identity.to_string(),
            });
            continue;
        }
        seen.insert(identity, parsed.clone());
        events.push(parsed);
    }

    let mut accounts = BTreeMap::new();
    for (account_id, entry) in raw_accounts {
        let RawAccountCache {
            account,
            calendars,
            fetched_at,
            coverage,
        } = entry;
        if account.id != account_id {
            notes.push(ImportNote::AccountEntryMismatch {
                key: account_id.clone(),
                account: account.id,
            });
        }
        let fetched_at = fetched_at.map(SwiftDate::unix_seconds);
        let calendar_ids: BTreeSet<String> = match coverage {
            Some(coverage) => coverage.calendar_ids.into_iter().collect(),
            None => {
                notes.push(ImportNote::CoverageInferredFromCalendars {
                    account: account_id.clone(),
                });
                calendars.into_iter().map(|calendar| calendar.id).collect()
            }
        };
        for calendar in &calendar_ids {
            if !is_scoped_calendar_id(calendar) {
                unscoped.insert(calendar.clone());
            }
        }
        accounts.insert(
            account_id,
            AccountCache {
                fetched_at,
                calendar_ids,
            },
        );
    }

    notes.extend(
        unscoped
            .into_iter()
            .map(|calendar| ImportNote::CalendarWithoutAccountScope { calendar }),
    );

    Ok(CacheParts {
        cached_at,
        events,
        accounts,
        notes,
    })
}

/// Round a Swift `Date` (seconds from 2001-01-01) into Unix seconds.
///
/// A finite double outside the `i64` range saturates, so a damaged payload cannot panic.
pub fn unix_seconds(reference: f64) -> i64 {
    (reference + REFERENCE_DATE_UNIX_SECONDS as f64).round() as i64
}

/// A Swift `Date` exactly as stored, before conversion to Unix seconds.
///
/// The raw value is kept for occurrence identity. Swift's `OccurrenceKey` compares `Date`s by
/// their stored value, so two records are one occurrence when the doubles are equal: `-0.0`
/// and `0.0` are one instant even though their bit patterns differ. [`SwiftDuration`] is a
/// separate type so a `TimeInterval` setting can never be fed through the date conversion.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(transparent)]
struct SwiftDate(f64);

impl SwiftDate {
    fn unix_seconds(self) -> i64 {
        unix_seconds(self.0)
    }

    fn raw(self) -> f64 {
        self.0
    }
}

impl PartialEq for SwiftDate {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0 || (self.0.is_nan() && other.0.is_nan())
    }
}

impl Eq for SwiftDate {}

impl PartialOrd for SwiftDate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SwiftDate {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self.0.is_nan(), other.0.is_nan()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            // JSON cannot carry NaN, so these doubles always compare.
            (false, false) => self
                .0
                .partial_cmp(&other.0)
                .unwrap_or(std::cmp::Ordering::Equal),
        }
    }
}

/// A Swift `TimeInterval` setting, in plain seconds. Not a date.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(transparent)]
struct SwiftDuration(f64);

impl SwiftDuration {
    fn whole_seconds(self) -> i64 {
        self.0.round() as i64
    }
}

fn unknown(field: &'static str, value: &str) -> ImportError {
    ImportError::UnknownValue {
        field,
        value: value.to_string(),
    }
}

fn is_scoped_calendar_id(calendar: &str) -> bool {
    match calendar.split_once("::") {
        Some((account, calendar)) => !account.is_empty() && !calendar.is_empty(),
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Preferences
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawPreferences {
    #[serde(rename = "defaultBrowserSelection")]
    default_browser: Option<RawBrowser>,
    #[serde(rename = "defaultLeadTime")]
    default_lead_time: Option<SwiftDuration>,
    #[serde(rename = "globalSnoozeDuration")]
    global_snooze_duration: Option<SwiftDuration>,
    #[serde(rename = "visibilityWindow")]
    visibility_window: Option<RawVisibilityWindow>,
    #[serde(rename = "visibleWindowDays")]
    visible_window_days: Option<i32>,
    #[serde(rename = "showEventTitlesInMenuBar")]
    show_event_titles_in_menu_bar: Option<bool>,
    #[serde(rename = "soundEnabled")]
    sound_enabled: Option<bool>,
    #[serde(rename = "urgentRepeatSoundEnabled")]
    urgent_repeat_sound_enabled: Option<bool>,
    #[serde(rename = "presentationModeDefault")]
    presentation_mode_default: Option<bool>,
    #[serde(rename = "launchAtLoginEnabled")]
    launch_at_login_enabled: Option<bool>,
    #[serde(rename = "wakeGraceEnabled")]
    wake_grace_enabled: Option<bool>,
    #[serde(rename = "selectedCalendarIDs")]
    selected_calendar_ids: Option<Vec<String>>,
    #[serde(rename = "hasExplicitCalendarSelection")]
    has_explicit_calendar_selection: Option<bool>,
    #[serde(rename = "providerDefaultCalendarIDs")]
    provider_default_calendar_ids: Option<Vec<String>>,
    #[serde(rename = "disabledGoogleAccountIDs")]
    disabled_google_account_ids: Option<Vec<String>>,
    #[serde(rename = "accountNicknames")]
    account_nicknames: Option<BTreeMap<String, String>>,
    #[serde(rename = "calendarAliases")]
    calendar_aliases: Option<BTreeMap<String, String>>,
    #[serde(rename = "calendarSettings")]
    calendar_settings: Option<BTreeMap<String, RawCalendarSettings>>,
    rules: Option<Vec<serde_json::Value>>,
    #[serde(rename = "googleOAuthClientID")]
    google_oauth_client_id: Option<String>,
}

#[derive(Deserialize)]
struct RawBrowser {
    browser: String,
    #[serde(rename = "profileID")]
    profile_id: Option<String>,
}

#[derive(Deserialize)]
struct RawVisibilityWindow {
    kind: String,
    hours: i32,
    days: i32,
}

#[derive(Deserialize)]
struct RawCalendarSettings {
    #[serde(rename = "calendarID")]
    calendar: String,
    #[serde(rename = "isAlertEnabled")]
    alerts_enabled: bool,
    #[serde(rename = "browserSelection")]
    browser: Option<RawBrowser>,
    #[serde(rename = "leadTimeOverride")]
    lead_time_override: Option<SwiftDuration>,
    #[serde(rename = "includedEventTypes")]
    event_types: BTreeSet<String>,
    #[serde(rename = "includedRSVPStatuses")]
    rsvp_statuses: BTreeSet<String>,
    #[serde(rename = "includedBusyStates")]
    busy_states: BTreeSet<String>,
    #[serde(rename = "includeAllDayEvents")]
    include_all_day: bool,
    rules: Vec<serde_json::Value>,
}

fn imported_preferences(raw: RawPreferences) -> Result<ImportedPreferences, ImportError> {
    let mut notes = Vec::new();

    let selected: BTreeSet<String> = raw
        .selected_calendar_ids
        .unwrap_or_default()
        .into_iter()
        .collect();
    let has_explicit_selection = raw
        .has_explicit_calendar_selection
        .unwrap_or(!selected.is_empty());
    // The engine keeps the selection and its explicit flag private, so build them through
    // the engine's own payload decoder rather than reaching past its interface.
    let mut preferences: Preferences = serde_json::from_value(serde_json::json!({
        "selected_calendar_ids": selected,
        "has_explicit_calendar_selection": has_explicit_selection,
    }))?;

    if let Some(browser) = raw.default_browser {
        preferences.default_browser = browser_selection(browser, "defaultBrowserSelection")?;
    }
    if let Some(lead_time) = raw.default_lead_time {
        preferences.default_lead_time = lead_time.whole_seconds();
    }
    // Missing Swift fields inherit Swift's original default, independent of Orbit.
    preferences.global_snooze_duration = raw
        .global_snooze_duration
        .map_or(120, |duration| duration.whole_seconds());
    preferences.visibility_window = match raw.visibility_window {
        Some(window) => VisibilityWindow {
            kind: validated(window.kind, &VISIBILITY_KINDS, "visibilityWindow.kind")?,
            hours: window.hours,
            days: window.days,
        },
        None => {
            let mut window = VisibilityWindow::default();
            if let Some(days) = raw.visible_window_days {
                window.days = days;
                notes.push(ImportNote::LegacyVisibilityDays(days));
            }
            window
        }
    };
    if let Some(value) = raw.show_event_titles_in_menu_bar {
        preferences.show_event_titles_in_menu_bar = value;
    }
    if let Some(value) = raw.sound_enabled {
        preferences.sound_enabled = value;
    }
    if let Some(value) = raw.urgent_repeat_sound_enabled {
        preferences.urgent_repeat_sound_enabled = value;
    }
    if let Some(value) = raw.presentation_mode_default {
        preferences.presentation_mode_default = value;
    }
    if let Some(value) = raw.launch_at_login_enabled {
        preferences.launch_at_login_enabled = value;
    }
    if let Some(value) = raw.wake_grace_enabled {
        preferences.wake_grace_enabled = value;
    }
    preferences.provider_default_calendar_ids = raw
        .provider_default_calendar_ids
        .map(|calendars| calendars.into_iter().collect());
    preferences.disabled_google_account_ids = raw
        .disabled_google_account_ids
        .unwrap_or_default()
        .into_iter()
        .collect();
    preferences.account_nicknames = raw.account_nicknames.unwrap_or_default();
    preferences.calendar_aliases = raw.calendar_aliases.unwrap_or_default();
    preferences.rules = raw.rules.unwrap_or_default();

    let mut calendar_settings = BTreeMap::new();
    for (calendar_id, settings) in raw.calendar_settings.unwrap_or_default() {
        if settings.calendar != calendar_id {
            notes.push(ImportNote::CalendarSettingKeyMismatch {
                key: calendar_id.clone(),
                calendar: settings.calendar.clone(),
            });
        }
        prepend_calendar_rules(&mut preferences.rules, &calendar_id, &settings.rules);
        let browser = match settings.browser {
            Some(browser) => Some(browser_selection(
                browser,
                "calendarSettings.browserSelection",
            )?),
            None => None,
        };
        calendar_settings.insert(
            calendar_id,
            CalendarPreference {
                calendar: settings.calendar,
                alerts_enabled: settings.alerts_enabled,
                browser,
                lead_time_override: settings
                    .lead_time_override
                    .map(SwiftDuration::whole_seconds),
                event_types: validated_set(
                    settings.event_types,
                    &EVENT_TYPES,
                    "calendarSettings.includedEventTypes",
                )?,
                rsvp_statuses: validated_set(
                    settings.rsvp_statuses,
                    &RSVP_STATUSES,
                    "calendarSettings.includedRSVPStatuses",
                )?,
                busy_states: validated_set(
                    settings.busy_states,
                    &BUSY_STATES,
                    "calendarSettings.includedBusyStates",
                )?,
                include_all_day: settings.include_all_day,
            },
        );
    }
    preferences.calendar_settings = calendar_settings;

    // Credentials never enter the engine. The identifier is not a secret, but carrying it
    // would let imported state authenticate a new session, which this import must not do.
    if raw
        .google_oauth_client_id
        .as_deref()
        .is_some_and(|client_id| !client_id.trim().is_empty())
    {
        notes.push(ImportNote::CredentialsOmitted);
    }

    let mut unscoped: BTreeSet<String> = BTreeSet::new();
    for calendar in preferences
        .selected_calendar_ids()
        .iter()
        .chain(preferences.calendar_settings.keys())
        .chain(preferences.calendar_aliases.keys())
    {
        if !is_scoped_calendar_id(calendar) {
            unscoped.insert(calendar.clone());
        }
    }
    if let Some(calendars) = &preferences.provider_default_calendar_ids {
        for calendar in calendars {
            if !is_scoped_calendar_id(calendar) {
                unscoped.insert(calendar.clone());
            }
        }
    }
    notes.extend(
        unscoped
            .into_iter()
            .map(|calendar| ImportNote::CalendarWithoutAccountScope { calendar }),
    );

    preferences.normalize();

    Ok(ImportedPreferences { preferences, notes })
}

fn browser_selection(
    raw: RawBrowser,
    field: &'static str,
) -> Result<BrowserSelection, ImportError> {
    Ok(BrowserSelection {
        browser: validated(raw.browser, &BROWSER_KINDS, field)?,
        profile_id: raw.profile_id,
    })
}

fn validated(value: String, allowed: &[&str], field: &'static str) -> Result<String, ImportError> {
    if allowed.contains(&value.as_str()) {
        Ok(value)
    } else {
        Err(unknown(field, &value))
    }
}

fn validated_set(
    values: BTreeSet<String>,
    allowed: &[&str],
    field: &'static str,
) -> Result<BTreeSet<String>, ImportError> {
    for value in &values {
        if !allowed.contains(&value.as_str()) {
            return Err(unknown(field, value));
        }
    }
    Ok(values)
}

/// The JSON settings bytes, from the value itself or its preferences domain.
fn preferences_json(bytes: &[u8]) -> Result<Vec<u8>, ImportError> {
    let start = strip_leading(bytes);
    if start.starts_with(b"{") {
        // Hand back the payload without a byte-order mark or leading whitespace; the JSON
        // decoder does not skip either.
        return Ok(start.to_vec());
    }
    if start.starts_with(b"bplist")
        || start.starts_with(b"<?xml")
        || start.starts_with(b"<plist")
        || start.starts_with(b"<!DOCTYPE")
    {
        let domain = plist::Value::from_reader(std::io::Cursor::new(start))
            .map_err(|_| ImportError::UnsupportedContainer("invalid preferences property list"))?;
        return domain
            .as_dictionary()
            .and_then(|values| values.get(SWIFT_PREFERENCES_KEY))
            .and_then(plist::Value::as_data)
            .map(<[u8]>::to_vec)
            .ok_or(ImportError::MissingPreferencesValue);
    }
    Err(ImportError::UnsupportedContainer(
        "expected JSON, XML plist or binary plist",
    ))
}

/// The payload after any UTF-8 byte-order mark and leading ASCII whitespace.
fn strip_leading(bytes: &[u8]) -> &[u8] {
    let bytes = bytes
        .strip_prefix(b"\xef\xbb\xbf".as_slice())
        .unwrap_or(bytes);
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

// ---------------------------------------------------------------------------
// Reminders
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawReminderState {
    #[serde(rename = "occurrenceKey")]
    occurrence: RawOccurrenceKey,
    #[serde(rename = "snoozedUntil")]
    snoozed_until: Option<SwiftDate>,
    #[serde(rename = "dismissedFingerprint")]
    dismissed_fingerprint: Option<RawFingerprint>,
    #[serde(rename = "mutedUntilEventEnd")]
    muted_until_event_end: bool,
    #[serde(rename = "updatedAt")]
    updated_at: SwiftDate,
    #[serde(rename = "legacyRecoveryDeadline")]
    legacy_recovery_deadline: Option<SwiftDate>,
    #[serde(rename = "legacyMigrationBlocked")]
    legacy_migration_blocked: Option<bool>,
    #[serde(rename = "legacyObservedSource")]
    legacy_observed_source: Option<RawOccurrenceKey>,
    acknowledgement: Option<RawAcknowledgement>,
}

#[derive(Deserialize)]
struct RawOccurrenceKey {
    #[serde(rename = "providerID")]
    provider: String,
    #[serde(rename = "eventID")]
    event: String,
    #[serde(rename = "originalStartDate")]
    original_start: Option<SwiftDate>,
    #[serde(rename = "accountID")]
    account: Option<String>,
    #[serde(rename = "calendarID")]
    calendar: Option<String>,
}

impl RawOccurrenceKey {
    /// The exact identity Swift keys the record by.
    fn identity(&self) -> ReminderIdentity {
        ReminderIdentity {
            provider: self.provider.clone(),
            event: self.event.clone(),
            original_start: self.original_start,
            account: self.account.clone(),
            calendar: self.calendar.clone(),
        }
    }

    fn into_key(self) -> ImportedOccurrenceKey {
        ImportedOccurrenceKey {
            provider: self.provider,
            event: self.event,
            original_start: self.original_start.map(SwiftDate::unix_seconds),
            account: self.account,
            calendar: self.calendar,
        }
    }
}

/// One reminder record's exact occurrence identity, as Swift's `OccurrenceKey` defines it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ReminderIdentity {
    provider: String,
    event: String,
    original_start: Option<SwiftDate>,
    account: Option<String>,
    calendar: Option<String>,
}

#[derive(Deserialize)]
struct RawFingerprint {
    value: String,
}

#[derive(Deserialize)]
struct RawAcknowledgement {
    fingerprint: RawFingerprint,
    #[serde(rename = "eventEnd")]
    event_end: SwiftDate,
}

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawCache {
    #[serde(rename = "cachedAt")]
    cached_at: SwiftDate,
    events: Vec<RawCachedEvent>,
    #[serde(default)]
    accounts: BTreeMap<String, RawAccountCache>,
}

#[derive(Deserialize)]
struct RawCachedEvent {
    #[serde(rename = "providerID")]
    provider: String,
    #[serde(rename = "eventID")]
    event: String,
    #[serde(rename = "calendarID")]
    calendar: String,
    #[serde(rename = "accountID")]
    account: String,
    #[serde(rename = "iCalUID")]
    ical_uid: Option<String>,
    #[serde(rename = "recurringEventID")]
    recurring_event: Option<String>,
    #[serde(rename = "originalStartDate")]
    original_start: Option<SwiftDate>,
    title: String,
    #[serde(rename = "startDate")]
    start: SwiftDate,
    #[serde(rename = "endDate")]
    end: SwiftDate,
    #[serde(rename = "timeZoneIdentifier")]
    time_zone: Option<String>,
    #[serde(rename = "eventType")]
    event_type: String,
    status: String,
    #[serde(rename = "rsvpStatus")]
    rsvp: String,
    #[serde(rename = "busyState")]
    busy: String,
    #[serde(rename = "isAllDay")]
    is_all_day: bool,
    #[serde(rename = "organizerDomain")]
    organizer_domain: Option<String>,
    #[serde(rename = "attendeeDomains")]
    attendee_domains: Vec<String>,
    location: Option<String>,
    #[serde(rename = "meetingRoom")]
    meeting_room: Option<String>,
    #[serde(rename = "eventDescription")]
    description: Option<String>,
    #[serde(rename = "conferenceLinks")]
    conference_links: Vec<MeetingLink>,
    #[serde(rename = "htmlLink")]
    html_link: Option<String>,
    #[serde(rename = "updatedAt")]
    updated_at: Option<SwiftDate>,
}

impl RawCachedEvent {
    fn identity(&self) -> CacheIdentity {
        CacheIdentity {
            provider: self.provider.clone(),
            event: self.event.clone(),
            account: self.account.clone(),
            calendar: self.calendar.clone(),
            original_start: self.original_start,
        }
    }

    fn into_parsed(self) -> Result<ParsedCachedEvent, ImportError> {
        Ok(ParsedCachedEvent {
            provider: self.provider.clone(),
            original: self.original_start,
            start: self.start,
            end: self.end,
            updated_at: self.updated_at,
            event: self.into_normalized()?,
        })
    }

    fn into_normalized(self) -> Result<NormalizedEvent, ImportError> {
        Ok(NormalizedEvent {
            id: self.event,
            account: self.account,
            calendar: self.calendar,
            title: self.title,
            start: self.start.unix_seconds(),
            end: self.end.unix_seconds(),
            time_zone: self.time_zone,
            is_all_day: self.is_all_day,
            event_type: event_type(&self.event_type)?,
            status: event_status(&self.status)?,
            rsvp: rsvp(&self.rsvp)?,
            busy: busy(&self.busy)?,
            recurring_event_id: self.recurring_event,
            ical_uid: self.ical_uid,
            original_start: self.original_start.map(SwiftDate::unix_seconds),
            meeting_room: self.meeting_room,
            location: self.location,
            description: self.description,
            conference_links: self.conference_links,
            html_link: self.html_link,
            updated_at: self.updated_at.map(SwiftDate::unix_seconds),
            organizer_domain: self.organizer_domain,
            attendee_domains: self.attendee_domains,
        })
    }
}

#[derive(Deserialize)]
struct RawAccountCache {
    account: RawAccount,
    calendars: Vec<RawCalendar>,
    #[serde(rename = "fetchedAt")]
    fetched_at: Option<SwiftDate>,
    coverage: Option<RawCoverage>,
}

#[derive(Deserialize)]
struct RawAccount {
    id: String,
}

#[derive(Deserialize)]
struct RawCalendar {
    id: String,
}

#[derive(Deserialize)]
struct RawCoverage {
    #[serde(rename = "calendarIDs")]
    calendar_ids: Vec<String>,
    /// Swift's coverage window. The engine's `AccountCache` has no window, so it is decoded
    /// to check the payload shape and then dropped.
    #[serde(rename = "window")]
    _window: RawFetchWindow,
}

#[derive(Deserialize)]
struct RawFetchWindow {
    #[serde(rename = "start")]
    _start: SwiftDate,
    #[serde(rename = "end")]
    _end: SwiftDate,
}

/// One cached occurrence's identity, as Swift's `OccurrenceKey` defines it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CacheIdentity {
    provider: String,
    event: String,
    account: String,
    calendar: String,
    original_start: Option<SwiftDate>,
}

impl fmt::Display for CacheIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}::{}::{}",
            self.account, self.calendar, self.event
        )?;
        if let Some(original) = self.original_start {
            write!(formatter, "@{}", original.unix_seconds())?;
        }
        Ok(())
    }
}

fn event_type(value: &str) -> Result<EventType, ImportError> {
    match value {
        "default" => Ok(EventType::Default),
        "focusTime" => Ok(EventType::FocusTime),
        "outOfOffice" => Ok(EventType::OutOfOffice),
        "workingLocation" => Ok(EventType::WorkingLocation),
        "birthday" => Ok(EventType::Birthday),
        "fromGmail" => Ok(EventType::FromGmail),
        "unknown" => Ok(EventType::Unknown),
        other => Err(unknown("eventType", other)),
    }
}

fn event_status(value: &str) -> Result<EventStatus, ImportError> {
    match value {
        "confirmed" => Ok(EventStatus::Confirmed),
        "tentative" => Ok(EventStatus::Tentative),
        "cancelled" => Ok(EventStatus::Cancelled),
        "unknown" => Ok(EventStatus::Unknown),
        other => Err(unknown("status", other)),
    }
}

fn rsvp(value: &str) -> Result<Rsvp, ImportError> {
    match value {
        "accepted" => Ok(Rsvp::Accepted),
        "tentative" => Ok(Rsvp::Tentative),
        "needsAction" => Ok(Rsvp::NeedsAction),
        "declined" => Ok(Rsvp::Declined),
        "unknown" => Ok(Rsvp::Unknown),
        other => Err(unknown("rsvpStatus", other)),
    }
}

fn busy(value: &str) -> Result<Busy, ImportError> {
    match value {
        "busy" => Ok(Busy::Busy),
        "free" => Ok(Busy::Free),
        "unknown" => Ok(Busy::Unknown),
        other => Err(unknown("busyState", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::CacheStore;
    use crate::Scheduler;

    const PREFERENCES: &[u8] = include_bytes!("../tests/fixtures/import/swift-preferences.json");
    const PREFERENCES_LEGACY: &[u8] =
        include_bytes!("../tests/fixtures/import/swift-preferences-legacy.json");
    const PREFERENCES_PLIST: &[u8] =
        include_bytes!("../tests/fixtures/import/swift-preferences.plist");
    const PREFERENCES_BINARY: &[u8] = include_bytes!("../tests/fixtures/import/binary-plist.bin");
    const PREFERENCES_CORRUPT: &[u8] =
        include_bytes!("../tests/fixtures/import/corrupt-preferences.json");
    const REMINDERS: &[u8] = include_bytes!("../tests/fixtures/import/swift-reminder-state.json");
    const REMINDERS_CORRUPT: &[u8] =
        include_bytes!("../tests/fixtures/import/corrupt-reminder-state.json");
    const CACHE: &[u8] = include_bytes!("../tests/fixtures/import/swift-event-cache.json");
    const CACHE_LEGACY: &[u8] =
        include_bytes!("../tests/fixtures/import/swift-event-cache-legacy.json");
    const CACHE_CORRUPT: &[u8] =
        include_bytes!("../tests/fixtures/import/corrupt-event-cache.json");

    /// Unix seconds for the fixture's reference stamp, 790160400 (= 2026-01-15T09:00Z).
    const NOW: i64 = 1_768_467_600;

    /// Convert one reference-date value from the fixtures into Unix seconds.
    fn at(reference: i64) -> i64 {
        unix_seconds(reference as f64)
    }

    fn meeting(calendar: &str) -> Meeting {
        let account = calendar
            .split_once("::")
            .map(|(account, _)| account)
            .unwrap_or_default();
        Meeting {
            id: format!("synthetic-{calendar}"),
            account: account.to_string(),
            calendar: calendar.to_string(),
            title: "Synthetic meeting".into(),
            start: NOW,
            end: NOW + 900,
            join_url: None,
        }
    }

    fn is_hex64(value: &str) -> bool {
        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    fn full_meeting() -> Meeting {
        Meeting {
            id: "synthetic-full".into(),
            account: "synthetic-account-a".into(),
            calendar: "synthetic-account-a::primary".into(),
            title: "Synthetic full meeting".into(),
            start: NOW,
            end: NOW + 900,
            join_url: None,
        }
    }

    #[test]
    fn full_preferences_fixture_maps_every_setting() {
        let imported = preferences(PREFERENCES).expect("import settings");
        let settings = &imported.preferences;

        assert_eq!(settings.default_lead_time, 180);
        assert_eq!(settings.global_snooze_duration, 300);
        assert_eq!(
            settings.default_browser,
            BrowserSelection {
                browser: "chrome".into(),
                profile_id: Some("Profile 2".into()),
            }
        );
        assert_eq!(
            settings.visibility_window,
            VisibilityWindow {
                kind: "nextDays".into(),
                hours: 4,
                days: 3,
            }
        );
        assert!(!settings.show_event_titles_in_menu_bar);
        assert!(settings.sound_enabled);
        assert!(!settings.urgent_repeat_sound_enabled);
        assert!(!settings.presentation_mode_default);
        assert!(settings.launch_at_login_enabled);
        assert!(settings.wake_grace_enabled);

        assert!(settings.has_explicit_calendar_selection());
        assert_eq!(
            settings.selected_calendar_ids(),
            &BTreeSet::from([
                "synthetic-account-a::primary".to_string(),
                "synthetic-account-a::secondary".to_string(),
            ])
        );
        assert_eq!(
            settings.provider_default_calendar_ids,
            Some(BTreeSet::from([
                "synthetic-account-a::primary".to_string(),
                "synthetic-account-a::secondary".to_string(),
                "synthetic-account-b::team".to_string(),
            ]))
        );
        assert_eq!(
            settings.disabled_google_account_ids,
            BTreeSet::from(["synthetic-account-b".to_string()])
        );

        // Blank nicknames are dropped, like the Swift normalization.
        assert_eq!(
            settings.account_nicknames,
            BTreeMap::from([("synthetic-account-a".to_string(), "Work".to_string())])
        );
        assert_eq!(settings.account_nickname("synthetic-account-b"), None);
        assert_eq!(
            settings.calendar_alias("synthetic-account-a::primary"),
            Some("Main calendar")
        );

        let primary = settings.calendar_preference("synthetic-account-a::primary");
        assert!(primary.alerts_enabled);
        assert_eq!(
            primary.browser,
            Some(BrowserSelection {
                browser: "arc".into(),
                profile_id: Some("Personal".into()),
            })
        );
        assert_eq!(primary.lead_time_override, Some(300));
        assert_eq!(
            primary.event_types,
            BTreeSet::from(["default".to_string(), "focusTime".to_string()])
        );
        assert_eq!(
            primary.rsvp_statuses,
            BTreeSet::from([
                "accepted".to_string(),
                "needsAction".to_string(),
                "unknown".to_string(),
            ])
        );
        assert_eq!(primary.busy_states, BTreeSet::from(["busy".to_string()]));
        assert!(!primary.include_all_day);

        let secondary = settings.calendar_preference("synthetic-account-a::secondary");
        assert!(!secondary.alerts_enabled);
        assert_eq!(secondary.browser, None);
        assert_eq!(secondary.lead_time_override, None);
        assert_eq!(
            secondary.event_types,
            BTreeSet::from(["default".to_string()])
        );
        assert_eq!(
            secondary.busy_states,
            BTreeSet::from(["busy".to_string(), "free".to_string()])
        );
        assert!(secondary.include_all_day);

        // The two rules on the secondary calendar move ahead of the global rule, each
        // scoped to its calendar the way Swift's `calendarSettings.rules + rules` is.
        assert_eq!(settings.rules.len(), 3);
        assert_eq!(
            settings.rules[0]["name"],
            serde_json::json!("Suppress the weekly sync")
        );
        assert_eq!(
            settings.rules[0]["conditions"][0],
            serde_json::json!({"type": "calendar", "id": "synthetic-account-a::secondary"})
        );
        assert_eq!(
            settings.rules[2]["name"],
            serde_json::json!("Never alert on focus time")
        );
        assert_eq!(settings.google_oauth_client_id, "");

        assert!(settings.protects(&full_meeting()));
        assert!(!settings.protects(&meeting("synthetic-account-b::team")));
        assert!(!settings.protects(&meeting("synthetic-account-a::secondary-discovered")));

        assert_eq!(imported.notes, vec![ImportNote::CredentialsOmitted]);
    }

    #[test]
    fn legacy_preferences_fixture_keeps_new_defaults() {
        let imported = preferences(PREFERENCES_LEGACY).expect("import legacy settings");
        let settings = &imported.preferences;

        assert_eq!(settings.default_lead_time, 240);
        assert_eq!(settings.global_snooze_duration, 90);
        assert_eq!(
            settings.visibility_window,
            VisibilityWindow {
                kind: "today".into(),
                hours: 4,
                days: 6,
            }
        );
        assert_eq!(
            settings.selected_calendar_ids(),
            &BTreeSet::from(["primary".to_string()])
        );
        assert!(settings.has_explicit_calendar_selection());
        assert_eq!(settings.default_browser, BrowserSelection::system_default());
        assert_eq!(settings.provider_default_calendar_ids, None);
        assert_eq!(
            settings.account_nickname("synthetic-account-a"),
            Some("Work")
        );
        assert_eq!(settings.google_oauth_client_id, "");

        assert_eq!(imported.notes.len(), 3, "{:?}", imported.notes);
        assert!(imported
            .notes
            .contains(&ImportNote::LegacyVisibilityDays(6)));
        assert!(imported.notes.contains(&ImportNote::CredentialsOmitted));
        assert!(imported
            .notes
            .contains(&ImportNote::CalendarWithoutAccountScope {
                calendar: "primary".into(),
            }));
    }

    #[test]
    fn xml_property_list_wrapper_yields_the_same_settings() {
        let from_json = preferences(PREFERENCES).expect("import settings json");
        let from_plist = preferences(PREFERENCES_PLIST).expect("import settings plist");

        assert_eq!(from_plist, from_json);
    }

    #[test]
    fn explicit_empty_selection_survives_the_import() {
        let imported =
            preferences(br#"{"hasExplicitCalendarSelection":true,"selectedCalendarIDs":[]}"#)
                .expect("import explicit none");

        assert!(imported.preferences.has_explicit_calendar_selection());
        assert!(imported.preferences.selected_calendar_ids().is_empty());
        assert!(!imported.preferences.protects(&full_meeting()));
        assert!(imported.notes.is_empty());
    }

    #[test]
    fn empty_swift_payload_keeps_the_legacy_two_minute_snooze() {
        let imported = preferences(b"{}").expect("import empty settings");
        let mut expected = Preferences::default();
        expected.global_snooze_duration = 120;
        assert_eq!(imported.preferences, expected);
    }

    #[test]
    fn binary_preferences_match_swift_json() {
        let binary = include_bytes!("../tests/fixtures/import/swift-preferences.binary.plist");
        assert!(binary.starts_with(b"bplist00"));
        assert_eq!(
            preferences(binary).unwrap(),
            preferences(PREFERENCES).unwrap()
        );
    }

    #[test]
    fn nested_settings_are_not_a_domain_value() {
        let xml = br#"<plist version="1.0"><dict><key>nested</key><dict>
            <key>meetingShield.settings.v1</key><data>e30=</data>
            </dict></dict></plist>"#;
        assert!(matches!(
            preferences(xml),
            Err(ImportError::MissingPreferencesValue)
        ));
    }

    #[test]
    fn malformed_binary_property_list_is_rejected() {
        let error = preferences(PREFERENCES_BINARY).expect_err("malformed binary plist");

        assert!(matches!(error, ImportError::UnsupportedContainer(_)));
    }

    #[test]
    fn corrupt_preferences_fixture_fails_to_decode() {
        let error = preferences(PREFERENCES_CORRUPT).expect_err("truncated settings");

        assert!(matches!(error, ImportError::Decode(_)));
    }

    #[test]
    fn unknown_enum_values_are_rejected() {
        let error = preferences(br#"{"defaultBrowserSelection":{"browser":"netscape"}}"#)
            .expect_err("unknown browser");
        assert!(matches!(
            error,
            ImportError::UnknownValue {
                field: "defaultBrowserSelection",
                ..
            }
        ));

        let error = preferences(br#"{"visibilityWindow":{"kind":"someday","hours":4,"days":1}}"#)
            .expect_err("unknown visibility kind");
        assert!(matches!(
            error,
            ImportError::UnknownValue {
                field: "visibilityWindow.kind",
                ..
            }
        ));

        let error = preferences(
            br#"{"calendarSettings":{"a::p":{"calendarID":"a::p","isAlertEnabled":true,
                "includedEventTypes":["default","mystery"],"includedRSVPStatuses":["accepted"],
                "includedBusyStates":["busy"],"includeAllDayEvents":false,"rules":[]}}}"#,
        )
        .expect_err("unknown event type");
        assert!(matches!(
            error,
            ImportError::UnknownValue { field: "calendarSettings.includedEventTypes", value } if value == "mystery"
        ));
    }

    #[test]
    fn reminder_fixture_converts_reference_dates_and_keeps_actions() {
        let imported = reminders(REMINDERS).expect("import reminder state");

        assert_eq!(imported.records.len(), 6);
        let record = |event: &str| {
            imported
                .records
                .iter()
                .find(|record| record.occurrence.event == event)
                .unwrap_or_else(|| panic!("missing {event}"))
        };

        let standup = record("evt-standup");
        assert_eq!(
            standup.occurrence.account.as_deref(),
            Some("synthetic-account-a")
        );
        assert_eq!(
            standup.occurrence.calendar.as_deref(),
            Some("synthetic-account-a::primary")
        );
        assert_eq!(standup.occurrence.original_start, Some(NOW));
        // The later of two duplicate updates wins.
        assert_eq!(standup.snoozed_until, Some(at(790_161_000)));
        assert_eq!(standup.updated_at, at(790_160_200));
        assert_eq!(standup.dismissed_fingerprint, None);

        let dismissed = record("evt-team-sync");
        assert_eq!(dismissed.snoozed_until, None);
        let fingerprint = dismissed
            .dismissed_fingerprint
            .as_ref()
            .expect("dismissed fingerprint");
        assert!(is_hex64(&fingerprint.0));

        let muted = record("evt-focus");
        assert!(muted.muted_until_event_end);
        assert_eq!(muted.dismissed_fingerprint, None);

        let acknowledged = record("evt-recurring");
        let acknowledgement = acknowledged
            .acknowledgement
            .as_ref()
            .expect("acknowledgement");
        assert!(is_hex64(&acknowledgement.fingerprint.0));
        assert_eq!(acknowledgement.event_end, at(790_167_600));
        assert_eq!(
            acknowledged.occurrence.original_start,
            Some(at(789_555_600))
        );

        let cleared = record("evt-null-state");
        assert_eq!(cleared.snoozed_until, None);
        assert_eq!(cleared.dismissed_fingerprint, None);
        assert_eq!(cleared.acknowledgement, None);
        assert!(!cleared.muted_until_event_end);

        let legacy = record("legacy-dismissed");
        assert!(legacy.is_legacy());
        assert_eq!(legacy.occurrence.account, None);
        assert_eq!(legacy.occurrence.calendar, None);
        assert_eq!(legacy.legacy_recovery_deadline, Some(at(790_592_400)));
        assert!(legacy.legacy_migration_blocked);
        let observed = legacy
            .legacy_observed_source
            .as_ref()
            .expect("observed source");
        assert_eq!(
            observed.calendar.as_deref(),
            Some("synthetic-account-a::primary")
        );
        assert_eq!(legacy.meeting_id(), None);

        assert_eq!(imported.legacy_count(), 1);
        assert_eq!(
            imported
                .notes
                .iter()
                .filter(|note| matches!(note, ImportNote::DuplicateReminderResolved { .. }))
                .count(),
            2
        );
        assert_eq!(
            imported
                .notes
                .iter()
                .filter(|note| matches!(note, ImportNote::LegacyReminderState { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn mutes_map_onto_the_engine_meeting_identity() {
        let imported = reminders(REMINDERS).expect("import reminder state");

        assert_eq!(
            imported.muted(),
            vec![
                "google::synthetic-account-a::synthetic-account-a::secondary::evt-focus::0"
                    .to_string()
            ]
        );
    }

    #[test]
    fn snoozes_map_onto_the_engine_meeting_identity() {
        let imported = reminders(REMINDERS).expect("import reminder state");

        assert_eq!(
            imported.snoozes(),
            vec![(
                format!(
                    "google::synthetic-account-a::synthetic-account-a::primary::evt-standup::{NOW}"
                ),
                at(790_161_000),
            )]
        );
    }

    #[test]
    fn reminder_without_an_update_stamp_is_rejected() {
        let error = reminders(
            br#"[{"occurrenceKey":{"providerID":"google","eventID":"e","accountID":"a",
                "calendarID":"a::p"},"mutedUntilEventEnd":false}]"#,
        )
        .expect_err("missing updatedAt");

        assert!(matches!(error, ImportError::Decode(_)));
    }

    #[test]
    fn corrupt_reminder_fixture_fails_to_decode() {
        let error = reminders(REMINDERS_CORRUPT).expect_err("truncated reminder state");

        assert!(matches!(error, ImportError::Decode(_)));
    }

    #[test]
    fn cache_fixture_maps_events_and_account_coverage() {
        let imported = cache(CACHE).expect("import cache");

        assert_eq!(imported.cached_at, NOW);
        assert_eq!(imported.events.len(), 4);
        assert_eq!(imported.accounts.len(), 2);

        let account_a = &imported.accounts["synthetic-account-a"];
        assert_eq!(account_a.fetched_at, Some(at(790_160_340)));
        assert_eq!(account_a.calendar_ids.len(), 2);
        let account_b = &imported.accounts["synthetic-account-b"];
        assert_eq!(account_b.fetched_at, None);
        assert_eq!(
            account_b.calendar_ids,
            BTreeSet::from(["synthetic-account-b::team".to_string()])
        );
        assert!(imported
            .notes
            .contains(&ImportNote::CoverageInferredFromCalendars {
                account: "synthetic-account-b".into(),
            }));
        assert!(imported.notes.iter().any(
            |note| matches!(note, ImportNote::DuplicateCacheEventCollapsed { occurrence }
            if *occurrence == format!(
                "synthetic-account-a::synthetic-account-a::primary::evt-standup@{NOW}"
            ))
        ));
        assert_eq!(imported.notes.len(), 2, "{:?}", imported.notes);

        let standup = imported
            .events
            .iter()
            .find(|event| event.id == "evt-standup")
            .expect("standup");
        assert_eq!(standup.account, "synthetic-account-a");
        assert_eq!(standup.calendar, "synthetic-account-a::primary");
        assert_eq!(standup.start, NOW);
        assert_eq!(standup.end, at(790_161_300));
        assert_eq!(standup.time_zone.as_deref(), Some("Europe/Berlin"));
        assert!(!standup.is_all_day);
        assert_eq!(standup.event_type, EventType::Default);
        assert_eq!(standup.status, EventStatus::Confirmed);
        assert_eq!(standup.rsvp, Rsvp::Accepted);
        assert_eq!(standup.busy, Busy::Busy);
        assert_eq!(
            standup.ical_uid.as_deref(),
            Some("evt-standup@example.invalid")
        );
        assert_eq!(
            standup.recurring_event_id.as_deref(),
            Some("series-standup@example.invalid")
        );
        assert_eq!(standup.original_start, Some(NOW));
        assert_eq!(standup.meeting_room.as_deref(), Some("Room 4"));
        assert_eq!(standup.description, None);
        assert_eq!(standup.conference_links.len(), 2);
        assert_eq!(standup.updated_at, Some(at(790_107_600)));
        assert_eq!(standup.organizer_domain.as_deref(), Some("example.invalid"));
        assert_eq!(
            standup.attendee_domains,
            vec!["example.invalid".to_string()]
        );

        let meetings = imported.meetings();
        let standup = meetings
            .iter()
            .find(|meeting| meeting.id.ends_with(&format!("::evt-standup::{NOW}")))
            .expect("standup meeting");
        assert_eq!(
            standup.join_url.as_deref(),
            Some("https://meet.google.com/abc-defg-hij")
        );
        let focus = meetings
            .iter()
            .find(|meeting| meeting.title == "Synthetic focus block")
            .expect("focus block");
        assert_eq!(focus.join_url, None);
        assert!(focus.calendar.ends_with("::secondary"));
        let team = meetings
            .iter()
            .find(|meeting| meeting.title == "Synthetic team sync")
            .expect("team sync");
        assert_eq!(
            team.join_url.as_deref(),
            Some("https://example-invalid.zoom.us/j/9876543210")
        );

        // A cancelled event stays in the cache; eligibility belongs to the reminder pass.
        assert!(imported
            .events
            .iter()
            .any(|event| event.status == EventStatus::Cancelled));
    }

    #[test]
    fn imported_settings_and_cache_compose_with_retention() {
        let settings = preferences(PREFERENCES)
            .expect("import settings")
            .preferences;
        let imported = cache(CACHE).expect("import cache");

        let retained = CacheStore::retained_snapshot(&imported.envelope(), NOW, 1, Some(&settings));

        // The disabled account and the unselected calendar are filtered out.
        assert_eq!(retained.events.len(), 3);
        assert_eq!(retained.accounts.len(), 1);
        assert_eq!(
            retained.accounts["synthetic-account-a"].calendar_ids.len(),
            2
        );
        assert!(retained
            .events
            .iter()
            .all(|event| event.account == "synthetic-account-a"));
    }

    #[test]
    fn imported_cache_feeds_the_reminder_pass() {
        let settings = preferences(PREFERENCES)
            .expect("import settings")
            .preferences;
        let imported = cache(CACHE).expect("import cache");
        let mut scheduler = Scheduler::default();

        scheduler.reconcile_events(&imported.events, NOW, &settings);

        let due = scheduler.due(NOW);
        assert_eq!(due.len(), 1, "{due:?}");
        assert_eq!(due[0].title, "Synthetic standup");
        assert_eq!(due[0].calendar, "synthetic-account-a::primary");
    }

    #[test]
    fn legacy_cache_without_coverage_still_imports() {
        let imported = cache(CACHE_LEGACY).expect("import legacy cache");

        assert_eq!(imported.cached_at, NOW);
        assert_eq!(imported.events.len(), 1);
        assert!(imported.accounts.is_empty());
        assert_eq!(
            imported.notes,
            vec![ImportNote::CalendarWithoutAccountScope {
                calendar: "primary".into(),
            }]
        );

        let meeting = &imported.meetings()[0];
        assert_eq!(meeting.calendar, "primary");
        assert_eq!(
            meeting.id,
            "google::synthetic-account-b::primary::evt-team-sync::0"
        );
    }

    #[test]
    fn conflicting_cache_events_are_rejected_in_either_order() {
        let first = r#"{"providerID":"google","eventID":"evt","calendarID":"a::p","accountID":"a",
            "title":"Synthetic","startDate":790160400,"endDate":790161300,
            "eventType":"default","status":"confirmed","rsvpStatus":"accepted","busyState":"busy",
            "isAllDay":false,"attendeeDomains":[],"conferenceLinks":[]}"#;
        let second = r#"{"providerID":"google","eventID":"evt","calendarID":"a::p","accountID":"a",
            "title":"Synthetic","startDate":790160400,"endDate":790161301,
            "eventType":"default","status":"confirmed","rsvpStatus":"accepted","busyState":"busy",
            "isAllDay":false,"attendeeDomains":[],"conferenceLinks":[]}"#;

        for events in [format!("[{first},{second}]"), format!("[{second},{first}]")] {
            let payload = format!(r#"{{"cachedAt":790160400,"events":{events}}}"#);
            let error = cache(payload.as_bytes()).expect_err("conflicting cache events");

            assert!(matches!(
                error,
                ImportError::ConflictingOccurrence { occurrence }
                    if occurrence == "a::a::p::evt"
            ));
        }
    }

    #[test]
    fn cache_without_a_stamp_is_rejected() {
        let error = cache(br#"{"events":[]}"#).expect_err("no cachedAt");

        assert!(matches!(error, ImportError::Decode(_)));
    }

    #[test]
    fn corrupt_cache_fixture_fails_to_decode() {
        let error = cache(CACHE_CORRUPT).expect_err("truncated cache");

        assert!(matches!(error, ImportError::Decode(_)));
    }

    // -- date-conversion and conflicting-state checks -----------------------

    #[test]
    fn reminder_identity_keeps_sub_second_original_starts_apart() {
        let payload = br#"[
            {"occurrenceKey":{"providerID":"google","eventID":"evt","originalStartDate":790160400.0,
                "accountID":"synthetic-account-a","calendarID":"synthetic-account-a::primary"},
             "mutedUntilEventEnd":false,"updatedAt":790160000},
            {"occurrenceKey":{"providerID":"google","eventID":"evt","originalStartDate":790160400.4,
                "accountID":"synthetic-account-a","calendarID":"synthetic-account-a::primary"},
             "mutedUntilEventEnd":false,"updatedAt":790160100}
        ]"#;

        let imported = reminders(payload).expect("import reminder state");

        // Swift keys occurrences by the stored Date, not by a rounded second.
        assert_eq!(imported.records.len(), 2);
        assert!(imported.notes.is_empty(), "{:?}", imported.notes);
    }

    #[test]
    fn cache_identity_treats_signed_zero_original_starts_as_one_occurrence() {
        let event = |original_start: &str| {
            format!(
                r#"{{"providerID":"google","eventID":"evt","calendarID":"synthetic-account-a::primary",
                    "accountID":"synthetic-account-a","title":"Synthetic","startDate":790160400,
                    "endDate":790161300,"originalStartDate":{original_start},"eventType":"default",
                    "status":"confirmed","rsvpStatus":"accepted","busyState":"busy","isAllDay":false,
                    "attendeeDomains":[],"conferenceLinks":[]}}"#
            )
        };
        let payload = format!(
            r#"{{"cachedAt":790160400,"events":[{},{}]}}"#,
            event("0.0"),
            event("-0.0")
        );

        let imported = cache(payload.as_bytes()).expect("import cache");

        // Date equality treats -0.0 and 0.0 as one instant, and so does Swift's OccurrenceKey.
        assert_eq!(imported.events.len(), 1);
        assert!(matches!(
            imported.notes.as_slice(),
            [ImportNote::DuplicateCacheEventCollapsed { .. }]
        ));
    }

    #[test]
    fn a_half_scoped_reminder_key_is_neither_legacy_nor_scoped() {
        let payload = br#"[
            {"occurrenceKey":{"providerID":"google","eventID":"evt","accountID":"synthetic-account-a"},
             "mutedUntilEventEnd":false,"updatedAt":790160000}
        ]"#;

        let imported = reminders(payload).expect("import reminder state");
        let record = &imported.records[0];

        assert!(!record.occurrence.is_scoped());
        assert!(!record.occurrence.is_legacy());
        assert!(record.occurrence.is_partial());
        assert!(!record.is_legacy());
        assert_eq!(imported.legacy_count(), 0);
        assert_eq!(
            imported.notes,
            vec![ImportNote::PartialReminderScope {
                occurrence: record.occurrence.to_string(),
            }]
        );
    }

    #[test]
    fn a_cache_account_entry_whose_id_differs_from_its_key_is_reported() {
        let payload = br#"{"cachedAt":790160400,"events":[],"accounts":{
            "synthetic-account-a":{"account":{"id":"synthetic-account-b","displayName":"Work"},
            "calendars":[{"id":"synthetic-account-a::primary"}],"fetchedAt":null,
            "coverage":{"calendarIDs":["synthetic-account-a::primary"],
            "window":{"start":790070400,"end":790387200}}}
        }}"#;

        let imported = cache(payload).expect("import cache");

        assert_eq!(
            imported.notes,
            vec![ImportNote::AccountEntryMismatch {
                key: "synthetic-account-a".into(),
                account: "synthetic-account-b".into(),
            }]
        );
    }

    #[test]
    fn an_inexplicit_selection_keeps_following_the_provider_defaults() {
        let imported = preferences(
            br#"{"hasExplicitCalendarSelection":false,
                "selectedCalendarIDs":["synthetic-account-a::secondary"],
                "providerDefaultCalendarIDs":["synthetic-account-a::primary"]}"#,
        )
        .expect("import settings");
        let settings = &imported.preferences;

        assert!(!settings.has_explicit_calendar_selection());
        assert!(settings.is_calendar_selected("synthetic-account-a::primary"));
        assert!(!settings.is_calendar_selected("synthetic-account-a::secondary"));
        assert!(imported.notes.is_empty(), "{:?}", imported.notes);
    }

    #[test]
    fn equal_reminder_update_stamps_keep_the_later_array_entry() {
        let payload = br#"[
            {"occurrenceKey":{"providerID":"google","eventID":"evt","accountID":"a","calendarID":"a::p"},
             "snoozedUntil":790160500,"mutedUntilEventEnd":false,"updatedAt":790160100},
            {"occurrenceKey":{"providerID":"google","eventID":"evt","accountID":"a","calendarID":"a::p"},
             "snoozedUntil":790160900,"mutedUntilEventEnd":false,"updatedAt":790160100}
        ]"#;

        let imported = reminders(payload).expect("import reminder state");

        assert_eq!(imported.records.len(), 1);
        assert_eq!(imported.records[0].snoozed_until, Some(at(790160900)));
        assert_eq!(
            imported.notes,
            vec![ImportNote::DuplicateReminderResolved {
                occurrence: "a::a::p::evt".into(),
            }]
        );
    }

    #[test]
    fn a_calendar_settings_key_mismatch_is_reported_and_the_key_stays_authoritative() {
        let imported = preferences(
            br#"{"calendarSettings":{"synthetic-account-a::primary":{
                "calendarID":"synthetic-account-a::secondary","isAlertEnabled":true,
                "includedEventTypes":["default"],"includedRSVPStatuses":["accepted"],
                "includedBusyStates":["busy"],"includeAllDayEvents":false,"rules":[]}}}"#,
        )
        .expect("import settings");

        assert_eq!(
            imported.notes,
            vec![ImportNote::CalendarSettingKeyMismatch {
                key: "synthetic-account-a::primary".into(),
                calendar: "synthetic-account-a::secondary".into(),
            }]
        );
        assert!(imported
            .preferences
            .calendar_settings
            .contains_key("synthetic-account-a::primary"));
    }

    #[test]
    fn every_swift_date_field_lands_on_unix_seconds() {
        let imported = reminders(REMINDERS).expect("import reminder state");
        let record = |event: &str| {
            imported
                .records
                .iter()
                .find(|record| record.occurrence.event == event)
                .unwrap_or_else(|| panic!("missing {event}"))
        };

        let standup = record("evt-standup");
        assert_eq!(standup.occurrence.original_start, Some(NOW));
        assert_eq!(standup.snoozed_until, Some(at(790_161_000)));
        assert_eq!(standup.updated_at, at(790_160_200));

        let legacy = record("legacy-dismissed");
        assert_eq!(legacy.occurrence.original_start, Some(at(789_555_600)));
        assert_eq!(legacy.updated_at, at(790_110_000));
        assert_eq!(legacy.legacy_recovery_deadline, Some(at(790_592_400)));

        let acknowledged = record("evt-recurring");
        assert_eq!(
            acknowledged
                .acknowledgement
                .as_ref()
                .map(|ack| ack.event_end),
            Some(at(790_167_600))
        );
        assert_eq!(acknowledged.updated_at, at(790_160_000));

        let imported = cache(CACHE).expect("import cache");
        assert_eq!(imported.cached_at, NOW);
        assert_eq!(
            imported.accounts["synthetic-account-a"].fetched_at,
            Some(at(790_160_340))
        );
        let standup = imported
            .events
            .iter()
            .find(|event| event.id == "evt-standup")
            .expect("standup");
        assert_eq!(standup.start, NOW);
        assert_eq!(standup.end, at(790_161_300));
        assert_eq!(standup.original_start, Some(NOW));
        assert_eq!(standup.updated_at, Some(at(790_107_600)));

        // A lead time is a TimeInterval, not a Date: the reference offset must not apply.
        let settings = preferences(PREFERENCES)
            .expect("import settings")
            .preferences;
        assert_eq!(settings.default_lead_time, 180);
        assert_eq!(settings.global_snooze_duration, 300);
        assert_eq!(
            settings
                .calendar_preference("synthetic-account-a::primary")
                .lead_time_override,
            Some(300)
        );
    }

    // -- exact migration view and preview safety ---------------------------

    const TEST_FINGERPRINT: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// Preview at `NOW`, then read the agenda once the original lead time has passed but a
    /// snooze to `NOW + 240` has not. A missing reminder here means the action was applied.
    fn due_titles(imported: &ImportedReminders, events: &[NormalizedEvent]) -> Vec<String> {
        imported
            .preview_scheduler(events, NOW, &Preferences::default())
            .due(NOW + 200)
            .into_iter()
            .map(|meeting| meeting.title)
            .collect()
    }

    fn normalized_event(id: &str) -> NormalizedEvent {
        NormalizedEvent {
            id: id.to_string(),
            account: "synthetic-account-a".into(),
            calendar: "synthetic-account-a::primary".into(),
            title: format!("Synthetic {id}"),
            start: NOW + 300,
            end: NOW + 900,
            time_zone: None,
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

    fn cached_event(start: &str, end: &str, updated_at: &str) -> String {
        format!(
            r#"{{"providerID":"google","eventID":"evt",
                "calendarID":"synthetic-account-a::primary","accountID":"synthetic-account-a",
                "title":"Synthetic","startDate":{start},"endDate":{end},"updatedAt":{updated_at},
                "eventType":"default","status":"confirmed","rsvpStatus":"accepted",
                "busyState":"busy","isAllDay":false,"attendeeDomains":[],"conferenceLinks":[]}}"#
        )
    }

    #[test]
    fn exact_cache_exposes_the_swift_raw_dates() {
        let payload = br#"{"cachedAt":790160400,"events":[{"providerID":"google","eventID":"evt",
            "calendarID":"synthetic-account-a::primary","accountID":"synthetic-account-a",
            "title":"Synthetic","startDate":790160400.75,"endDate":790161300.25,
            "originalStartDate":790160399.5,"eventType":"default","status":"confirmed",
            "rsvpStatus":"accepted","busyState":"busy","isAllDay":false,
            "attendeeDomains":[],"conferenceLinks":[]}]}"#;

        let exact = exact_cache(payload).expect("exact cache");
        assert_eq!(exact.len(), 1);
        let seen = &exact[0];

        assert_eq!(seen.provider, "google");
        assert_eq!(seen.start, 790_160_400.75);
        assert_eq!(seen.end, 790_161_300.25);
        assert_eq!(seen.original, Some(790_160_399.5));
        assert_eq!(seen.event.start, at(790_160_401));
        assert_eq!(seen.event.end, at(790_161_300));
        assert_eq!(seen.event.original_start, Some(at(790_160_400)));
    }

    #[test]
    fn exact_reminders_expose_the_swift_raw_dates() {
        let exact = exact_reminders(REMINDERS).expect("exact reminders");
        let by_event = |event: &str| {
            exact
                .iter()
                .find(|entry| entry.record.occurrence.event == event)
                .unwrap_or_else(|| panic!("missing {event}"))
        };

        let standup = by_event("evt-standup");
        assert_eq!(standup.original, Some(790_160_400.0));
        assert_eq!(standup.acknowledgement_end, None);
        let acknowledged = by_event("evt-recurring");
        assert_eq!(acknowledged.original, Some(789_555_600.0));
        assert_eq!(acknowledged.acknowledgement_end, Some(790_167_600.0));
        let legacy = by_event("legacy-dismissed");
        assert_eq!(legacy.original, Some(789_555_600.0));
        assert_eq!(legacy.acknowledgement_end, None);

        let public = reminders(REMINDERS).expect("public reminders");
        assert_eq!(
            exact
                .into_iter()
                .map(|entry| entry.record)
                .collect::<Vec<_>>(),
            public.records
        );
    }

    #[test]
    fn cache_rejects_a_conflict_that_whole_second_rounding_hides() {
        let pairs = [
            (
                cached_event("790160400.2", "790161300", "790107600"),
                cached_event("790160400.4", "790161300", "790107600"),
            ),
            (
                cached_event("790160400", "790161300.2", "790107600"),
                cached_event("790160400", "790161300.4", "790107600"),
            ),
            (
                cached_event("790160400", "790161300", "790107600.2"),
                cached_event("790160400", "790161300", "790107600.4"),
            ),
        ];

        for (left, right) in pairs {
            let payload = format!(r#"{{"cachedAt":790160400,"events":[{left},{right}]}}"#);

            assert!(
                matches!(
                    cache(payload.as_bytes()),
                    Err(ImportError::ConflictingOccurrence { .. })
                ),
                "cache accepted a sub-second conflict: {payload}"
            );
            assert!(
                matches!(
                    exact_cache(payload.as_bytes()),
                    Err(ImportError::ConflictingOccurrence { .. })
                ),
                "exact_cache accepted a sub-second conflict: {payload}"
            );
        }

        // An exact duplicate is still one occurrence, not a conflict.
        assert_eq!(exact_cache(CACHE).expect("exact cache fixture").len(), 4);
    }

    #[test]
    fn preview_skips_a_snooze_when_the_identity_matches_more_than_one_event() {
        let payload = br#"[{"occurrenceKey":{"providerID":"google","eventID":"evt",
            "accountID":"synthetic-account-a","calendarID":"synthetic-account-a::primary"},
            "snoozedUntil":790160640,"mutedUntilEventEnd":false,"updatedAt":790160000}]"#;
        let imported = reminders(payload).expect("import reminder state");

        let first = normalized_event("evt");
        let mut second = first.clone();
        second.title = "Synthetic second".into();
        second.end = NOW + 1_800;

        // Two events share the whole-second identity; neither action is verifiable.
        assert_eq!(
            due_titles(&imported, &[first, second]),
            vec!["Synthetic evt".to_string(), "Synthetic second".to_string()]
        );
    }

    #[test]
    fn preview_does_not_replay_a_snooze_beside_an_unverifiable_dismissal() {
        let payload = format!(
            r#"[{{"occurrenceKey":{{"providerID":"google","eventID":"evt",
              "accountID":"synthetic-account-a","calendarID":"synthetic-account-a::primary"}},
              "dismissedFingerprint":{{"value":"{TEST_FINGERPRINT}"}},
              "snoozedUntil":790160640,"mutedUntilEventEnd":false,"updatedAt":790160000}}]"#
        );
        let imported = reminders(payload.as_bytes()).expect("import reminder state");

        assert_eq!(
            due_titles(&imported, &[normalized_event("evt")]),
            vec!["Synthetic evt".to_string()]
        );
    }

    #[test]
    fn preview_does_not_replay_a_mute_beside_an_unverifiable_acknowledgement() {
        let payload = format!(
            r#"[{{"occurrenceKey":{{"providerID":"google","eventID":"evt",
              "accountID":"synthetic-account-a","calendarID":"synthetic-account-a::primary"}},
              "mutedUntilEventEnd":true,"updatedAt":790160000,
              "acknowledgement":{{"fingerprint":{{"value":"{TEST_FINGERPRINT}"}},
              "eventEnd":790167600}}}}]"#
        );
        let imported = reminders(payload.as_bytes()).expect("import reminder state");

        assert_eq!(
            due_titles(&imported, &[normalized_event("evt")]),
            vec!["Synthetic evt".to_string()]
        );
    }

    #[test]
    fn preview_does_not_choose_between_a_mute_and_a_snooze() {
        let payload = br#"[{"occurrenceKey":{"providerID":"google","eventID":"evt",
            "accountID":"synthetic-account-a","calendarID":"synthetic-account-a::primary"},
            "mutedUntilEventEnd":true,"snoozedUntil":790160640,"updatedAt":790160000}]"#;
        let imported = reminders(payload).expect("import reminder state");

        // The record names two different suppression scopes and no precedence.
        assert_eq!(
            due_titles(&imported, &[normalized_event("evt")]),
            vec!["Synthetic evt".to_string()]
        );
    }

    fn fractional_origin_cache(start: &str, first: &str, second: &str) -> String {
        let event = |original: &str| {
            format!(
                r#"{{"providerID":"google","eventID":"evt",
                    "calendarID":"synthetic-account-a::primary","accountID":"synthetic-account-a",
                    "title":"Synthetic evt","startDate":{start},"endDate":790161300,
                    "originalStartDate":{original},"eventType":"default","status":"confirmed",
                    "rsvpStatus":"accepted","busyState":"busy","isAllDay":false,
                    "attendeeDomains":[],"conferenceLinks":[]}}"#
            )
        };
        format!(
            r#"{{"cachedAt":790160340,"events":[{},{}]}}"#,
            event(first),
            event(second)
        )
    }

    #[test]
    fn public_cache_schedules_fractional_origins_apart() {
        let payload = fractional_origin_cache("790160340", "790160400.125", "790160400.25");
        let events = cache(payload.as_bytes()).expect("import cache").events;

        assert_ne!(events[0].id, events[1].id);
        let mut scheduler = Scheduler::default();
        scheduler.reconcile_events(&events, NOW, &Preferences::default());
        assert_eq!(scheduler.due(NOW).len(), 2);

        // The exact view keeps the provider id and hands the raw date to the caller, which
        // schedules the event itself.
        let exact = exact_cache(payload.as_bytes()).expect("exact cache");
        assert_eq!(exact.len(), 2);
        assert_eq!(exact[0].event.id, "evt");
        assert_eq!(exact[1].event.id, "evt");
        assert_eq!(exact[0].original, Some(790_160_400.125));
        assert_eq!(exact[1].original, Some(790_160_400.25));
    }

    #[test]
    fn preview_leaves_a_fractionally_scheduled_event_alone() {
        // The occurrence starts after now, so a snooze would be observable.
        let payload = fractional_origin_cache("790160700", "790160400.25", "790160400.25");
        let events = cache(payload.as_bytes()).expect("import cache").events;
        assert_eq!(events.len(), 1, "identical fraction is one occurrence");

        // A scheduled fractional id names a different occurrence than the whole-second
        // reminder key, so the preview must not guess and replay the snooze.
        let reminders_payload = br#"[{"occurrenceKey":{"providerID":"google","eventID":"evt",
            "originalStartDate":790160400.25,
            "accountID":"synthetic-account-a","calendarID":"synthetic-account-a::primary"},
            "snoozedUntil":790160640,"mutedUntilEventEnd":false,"updatedAt":790160000}]"#;
        let imported = reminders(reminders_payload).expect("import reminder state");

        assert_eq!(
            due_titles(&imported, &events),
            vec!["Synthetic evt".to_string()]
        );
    }

    #[test]
    fn reference_dates_convert_to_unix_seconds() {
        assert_eq!(unix_seconds(0.0), REFERENCE_DATE_UNIX_SECONDS);
        assert_eq!(unix_seconds(790_160_400.0), NOW);
        assert_eq!(unix_seconds(790_160_400.4), NOW);
        assert_eq!(unix_seconds(-1.0), REFERENCE_DATE_UNIX_SECONDS - 1);
        assert_eq!(unix_seconds(f64::MAX), i64::MAX);
    }
}
