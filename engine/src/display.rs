//! Display metadata from the Swift refresh cache.
//!
//! [`crate::import::cache`] reduces each cached event to a [`crate::calendar::NormalizedEvent`]
//! and drops what only the interface needs: the event, account and calendar display names, the
//! calendar swatch colour, the access role and the coverage window. This module reads the same
//! `event-cache.json` envelope for exactly those fields, so a migrated person keeps the names
//! and swatches the Swift app showed.
//!
//! # Division of labour
//!
//! * Eligibility values (`eventType`, `status`, `rsvpStatus`, `busyState`), titles, times, links
//!   and descriptions stay with [`crate::import::cache`], which validates them. This reader
//!   ignores them, so a value only one of the two understands cannot make the two disagree.
//! * Settings nicknames and aliases override these names. They live in [`crate::Preferences`]
//!   and the caller applies them, as `MeetingShieldController` does before it renders a name.
//!
//! # Identity
//!
//! Cached records are grouped by Swift's `OccurrenceKey`: provider, event, account, calendar
//! and `originalStartDate`. The date is kept exactly as stored (Swift reference seconds), so a
//! payload that [`crate::import::cache`] accepts is never rejected here because whole-second
//! rounding made two records look alike. [`EventIdentity::original_start_unix`] gives the same
//! instant in whole seconds for joins against [`crate::calendar::NormalizedEvent`].
//!
//! Exact duplicates collapse with a [`DisplayNote::DuplicateEventCollapsed`]; records that
//! share an identity but disagree on a preserved field fail with
//! [`crate::import::ImportError::ConflictingOccurrence`], matching Swift's own cache load.
//! [`crate::import::cache`] drops these fields, so it cannot see such a conflict; the
//! migration path fails closed because it reads both.
//!
//! # Tolerances and limits
//!
//! * A missing `accounts` key is an empty account list, exactly as the Swift decoder treats a
//!   cache written before accounts were stored.
//! * `calendarDisplayName`, `accountDisplayName` and `isFromCache` are the cosmetic keys the
//!   cache importer tolerates. When a payload omits them this reader defaults the names to
//!   empty and the flag to false, so a migration never fails on a display-only key. Swift's
//!   decoder requires them; a label with neither name falls back to the calendar identifier.
//! * The cache stores `ConnectedCalendarAccount`, which has no email; `AccountDisplay::id` is
//!   the account identifier and, in practice, the address.
//! * `UserCalendar::isSelected` is the provider's visibility as fetched. It is not the person's
//!   app selection, which lives in [`crate::Preferences`].
//! * Fixtures live in `engine/tests/fixtures/display/` and are embedded at compile time.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::Deserialize;

use crate::import::{unix_seconds, ImportError};

/// The display-facing content of a Swift cache envelope.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayMetadata {
    /// Unix seconds when the Swift app fetched the payload; the same value
    /// [`crate::import::cache`] returns.
    pub cached_at: i64,
    /// Cached occurrences, in payload order, with exact duplicates collapsed.
    pub events: Vec<EventDisplay>,
    /// Accounts in identifier order.
    pub accounts: Vec<AccountDisplay>,
    /// Adaptations the caller may want to show.
    pub notes: Vec<DisplayNote>,
}

impl DisplayMetadata {
    /// The account with this identifier, if the cache carried one.
    pub fn account(&self, account_id: &str) -> Option<&AccountDisplay> {
        self.accounts
            .iter()
            .find(|account| account.id == account_id)
    }

    /// Every calendar the cache carried, across all accounts.
    pub fn calendars(&self) -> impl Iterator<Item = &CalendarDisplay> {
        self.accounts.iter().flat_map(|account| &account.calendars)
    }

    /// The name to show for an account, without the person's settings nickname.
    ///
    /// Falls back from the cached account to the name its calendars carry, then to `None`,
    /// which means the caller shows the identifier. This mirrors Swift's settings fallback,
    /// where calendars supply an account name the cache entry does not have. The caller
    /// applies [`crate::Preferences::account_nickname`] first.
    pub fn account_name(&self, account_id: &str) -> Option<&str> {
        if let Some(account) = self.account(account_id) {
            return Some(account.display_name.as_str());
        }
        self.calendars()
            .find(|calendar| calendar.account == account_id)
            .and_then(|calendar| calendar.account_display_name.as_deref())
    }
}

/// One cached occurrence's identity, as Swift's `OccurrenceKey` defines it.
#[derive(Clone, Debug, PartialEq)]
pub struct EventIdentity {
    /// The calendar provider, usually `google`.
    pub provider: String,
    /// The provider's event id.
    pub event: String,
    /// The account the calendar belongs to.
    pub account: String,
    /// The account-scoped calendar id.
    pub calendar: String,
    /// `originalStartDate` exactly as stored, in Swift reference seconds since 2001-01-01.
    pub original_start_reference: Option<f64>,
}

impl EventIdentity {
    /// Join with `NormalizedEvent.id` without losing fractional recurrence origins.
    pub fn scheduled_id(&self) -> String {
        crate::migration::scheduled_id(&self.event, self.original_start_reference)
    }

    /// The same instant in whole Unix seconds, or `None` when the record is not an instance.
    pub fn original_start_unix(&self) -> Option<i64> {
        self.original_start_reference.map(unix_seconds)
    }
}

impl fmt::Display for EventIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}::{}::{}",
            self.account, self.calendar, self.event
        )?;
        if let Some(original) = self.original_start_unix() {
            write!(formatter, "@{original}")?;
        }
        Ok(())
    }
}

/// One cached event's display fields.
#[derive(Clone, Debug, PartialEq)]
pub struct EventDisplay {
    /// The occurrence this metadata belongs to.
    pub identity: EventIdentity,
    /// The calendar name as fetched, untrimmed.
    pub calendar_display_name: String,
    /// The account name as fetched, untrimmed.
    pub account_display_name: String,
    /// Whether the record came from the cache rather than the provider.
    pub is_from_cache: bool,
}

impl EventDisplay {
    /// The label Swift's alert shows for this event's calendar.
    ///
    /// The calendar name is trimmed; when it is blank the account name is used instead,
    /// exactly as `MeetingAlertView.calendarLabel` does. A payload that omitted both names,
    /// which Swift would not write, falls back to the calendar identifier so the label is
    /// never blank.
    pub fn calendar_label(&self) -> &str {
        let trimmed = self.calendar_display_name.trim();
        if !trimmed.is_empty() {
            return trimmed;
        }
        if !self.account_display_name.trim().is_empty() {
            return &self.account_display_name;
        }
        &self.identity.calendar
    }
}

/// One cached account and its calendars.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountDisplay {
    /// The dictionary key, which Swift uses for lookups.
    pub id: String,
    /// The account's own display name.
    pub display_name: String,
    /// Unix seconds when the account's calendars were fetched.
    pub fetched_at: Option<i64>,
    /// What the fetch covered, when the Swift version stored it.
    pub coverage: Option<Coverage>,
    /// The account's calendars, in payload order.
    pub calendars: Vec<CalendarDisplay>,
}

/// The calendars one account fetch covered, and when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coverage {
    /// The covered calendar identifiers.
    pub calendar_ids: BTreeSet<String>,
    /// The fetch window.
    pub window: FetchWindow,
}

/// A Swift `CalendarFetchWindow`, in Unix seconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchWindow {
    /// Window start.
    pub start: i64,
    /// Window end.
    pub end: i64,
}

/// One cached calendar's display metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarDisplay {
    /// The account-scoped calendar id.
    pub id: String,
    /// The provider's own calendar id, when it differs from [`Self::id`].
    pub source_calendar_id: Option<String>,
    /// The account the calendar belongs to.
    pub account: String,
    /// The account name the calendar carried, when it did.
    pub account_display_name: Option<String>,
    /// The calendar name.
    pub display_name: String,
    /// Whether the provider marks this as the account's primary calendar.
    pub is_primary: bool,
    /// The provider's visibility flag, not the person's app selection.
    pub is_selected: bool,
    /// The swatch colour as stored, such as `#1a73e8`.
    pub color_hex: Option<String>,
    /// The Google access role, such as `owner` or `freeBusyReader`.
    pub access_role: Option<String>,
}

impl CalendarDisplay {
    /// The identifier the provider API expects.
    pub fn api_calendar_id(&self) -> &str {
        self.source_calendar_id.as_deref().unwrap_or(&self.id)
    }

    /// The warning Swift shows for this calendar's access role, if any.
    pub fn access_warning(&self) -> Option<&'static str> {
        match self.access_role.as_deref() {
            None
            | Some("reader")
            | Some("writer")
            | Some("writerWithoutPrivateAccess")
            | Some("owner") => None,
            Some("freeBusyReader") => Some("Limited access: some meeting details are unavailable."),
            Some("none") => Some("Calendar access is unavailable. Ask its owner for access."),
            Some(_) => Some("Calendar access could not be verified."),
        }
    }
}

/// A tolerated difference between the Swift payload and this reader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayNote {
    /// A cache account entry is keyed differently from its own `account.id`.
    AccountEntryMismatch {
        /// The dictionary key, which Swift uses for lookups.
        key: String,
        /// The `account.id` the value carries.
        account: String,
    },
    /// An exact duplicate cached event collapsed onto the first copy.
    DuplicateEventCollapsed {
        /// The occurrence, in readable form.
        occurrence: String,
    },
}

impl fmt::Display for DisplayNote {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DisplayNote::AccountEntryMismatch { key, account } => write!(
                formatter,
                "the cache account entry {key} carries the account id {account}"
            ),
            DisplayNote::DuplicateEventCollapsed { occurrence } => write!(
                formatter,
                "an exact duplicate cached event for {occurrence} collapsed onto the first copy"
            ),
        }
    }
}

/// Read the display metadata from a Swift `event-cache.json` payload.
///
/// The payload is the JSON envelope `JSONEncoder` wrote. Records that share a Swift
/// occurrence but disagree on a preserved field are rejected; exact duplicates collapse.
pub fn display(bytes: &[u8]) -> Result<DisplayMetadata, ImportError> {
    let RawCache {
        cached_at,
        events: raw_events,
        accounts: raw_accounts,
    } = serde_json::from_slice(bytes)?;

    let mut notes = Vec::new();
    let mut seen: BTreeMap<RawIdentity, EventDisplay> = BTreeMap::new();
    let mut events = Vec::with_capacity(raw_events.len());
    for raw_event in raw_events {
        let identity = raw_event.identity();
        let shown = raw_event.into_display();
        if let Some(existing) = seen.get(&identity) {
            if existing != &shown {
                return Err(ImportError::ConflictingOccurrence {
                    occurrence: identity.to_string(),
                });
            }
            notes.push(DisplayNote::DuplicateEventCollapsed {
                occurrence: identity.to_string(),
            });
            continue;
        }
        seen.insert(identity, shown.clone());
        events.push(shown);
    }

    let mut accounts = Vec::with_capacity(raw_accounts.len());
    for (key, entry) in raw_accounts {
        let RawAccountEntry {
            account,
            calendars,
            fetched_at,
            coverage,
        } = entry;
        if account.id != key {
            notes.push(DisplayNote::AccountEntryMismatch {
                key: key.clone(),
                account: account.id,
            });
        }
        accounts.push(AccountDisplay {
            id: key,
            display_name: account.display_name,
            fetched_at: fetched_at.map(SwiftDate::unix_seconds),
            coverage: coverage.map(|coverage| Coverage {
                calendar_ids: coverage.calendar_ids.into_iter().collect(),
                window: FetchWindow {
                    start: coverage.window.start.unix_seconds(),
                    end: coverage.window.end.unix_seconds(),
                },
            }),
            calendars: calendars.into_iter().map(CalendarDisplay::from).collect(),
        });
    }

    Ok(DisplayMetadata {
        cached_at: cached_at.unix_seconds(),
        events,
        accounts,
        notes,
    })
}

#[derive(Deserialize)]
struct RawCache {
    #[serde(rename = "cachedAt")]
    cached_at: SwiftDate,
    events: Vec<RawEventDisplay>,
    #[serde(default)]
    accounts: BTreeMap<String, RawAccountEntry>,
}

#[derive(Deserialize)]
struct RawEventDisplay {
    #[serde(rename = "providerID")]
    provider: String,
    #[serde(rename = "eventID")]
    event: String,
    #[serde(rename = "accountID")]
    account: String,
    #[serde(rename = "calendarID")]
    calendar: String,
    /// Cosmetic: defaults to empty when the payload omits it. See the module tolerance note.
    #[serde(rename = "calendarDisplayName", default)]
    calendar_display_name: String,
    /// Cosmetic: defaults to empty when the payload omits it.
    #[serde(rename = "accountDisplayName", default)]
    account_display_name: String,
    #[serde(rename = "originalStartDate")]
    original_start: Option<SwiftDate>,
    /// Cosmetic provenance flag: defaults to false when the payload omits it.
    #[serde(rename = "isFromCache", default)]
    is_from_cache: bool,
}

impl RawEventDisplay {
    fn identity(&self) -> RawIdentity {
        RawIdentity {
            provider: self.provider.clone(),
            event: self.event.clone(),
            account: self.account.clone(),
            calendar: self.calendar.clone(),
            original_start: self.original_start,
        }
    }

    fn into_display(self) -> EventDisplay {
        EventDisplay {
            identity: EventIdentity {
                provider: self.provider,
                event: self.event,
                account: self.account,
                calendar: self.calendar,
                original_start_reference: self.original_start.map(SwiftDate::raw),
            },
            calendar_display_name: self.calendar_display_name,
            account_display_name: self.account_display_name,
            is_from_cache: self.is_from_cache,
        }
    }
}

#[derive(Deserialize)]
struct RawAccountEntry {
    account: RawAccount,
    calendars: Vec<RawCalendar>,
    #[serde(rename = "fetchedAt")]
    fetched_at: Option<SwiftDate>,
    coverage: Option<RawCoverage>,
}

#[derive(Deserialize)]
struct RawAccount {
    id: String,
    #[serde(rename = "displayName")]
    display_name: String,
}

#[derive(Deserialize)]
struct RawCalendar {
    id: String,
    #[serde(rename = "sourceCalendarID")]
    source_calendar_id: Option<String>,
    #[serde(rename = "accountID")]
    account: String,
    #[serde(rename = "accountDisplayName")]
    account_display_name: Option<String>,
    #[serde(rename = "displayName")]
    display_name: String,
    #[serde(rename = "isPrimary")]
    is_primary: bool,
    #[serde(rename = "isSelected")]
    is_selected: bool,
    #[serde(rename = "colorHex")]
    color_hex: Option<String>,
    #[serde(rename = "accessRole")]
    access_role: Option<String>,
}

impl From<RawCalendar> for CalendarDisplay {
    fn from(raw: RawCalendar) -> Self {
        CalendarDisplay {
            id: raw.id,
            source_calendar_id: raw.source_calendar_id,
            account: raw.account,
            account_display_name: raw.account_display_name,
            display_name: raw.display_name,
            is_primary: raw.is_primary,
            is_selected: raw.is_selected,
            color_hex: raw.color_hex,
            access_role: raw.access_role,
        }
    }
}

#[derive(Deserialize)]
struct RawCoverage {
    #[serde(rename = "calendarIDs")]
    calendar_ids: Vec<String>,
    window: RawFetchWindow,
}

#[derive(Deserialize)]
struct RawFetchWindow {
    start: SwiftDate,
    end: SwiftDate,
}

/// A Swift `Date` exactly as stored, before conversion to Unix seconds.
///
/// The raw value is kept for occurrence identity, matching
/// [`crate::import::cache`] and Swift's `OccurrenceKey`: two records are one occurrence when
/// the stored doubles are equal, and `-0.0` equals `0.0`.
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

/// One cached occurrence's identity with the stored date, used to group records.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RawIdentity {
    provider: String,
    event: String,
    account: String,
    calendar: String,
    original_start: Option<SwiftDate>,
}

impl fmt::Display for RawIdentity {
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

#[cfg(test)]
mod tests {
    use super::*;

    const HAPPY: &[u8] = include_bytes!("../tests/fixtures/display/swift-cache.json");
    const LEGACY: &[u8] = include_bytes!("../tests/fixtures/display/legacy-cache.json");
    const CONFLICTING: &[u8] = include_bytes!("../tests/fixtures/display/conflicting-display.json");
    const DUPLICATE: &[u8] = include_bytes!("../tests/fixtures/display/duplicate-display.json");
    const SPARSE: &[u8] = include_bytes!("../tests/fixtures/display/sparse-display.json");
    const TWINS: &[u8] = include_bytes!("../tests/fixtures/display/sub-second-twins.json");
    const WRONG_TYPE: &[u8] = include_bytes!("../tests/fixtures/display/wrong-display-type.json");
    const MINIMAL_IMPORT_SHAPE: &[u8] =
        include_bytes!("../tests/fixtures/display/minimal-import-shape.json");
    const SWIFT_IMPORT_CACHE: &[u8] =
        include_bytes!("../tests/fixtures/import/swift-event-cache.json");
    const SWIFT_IMPORT_LEGACY: &[u8] =
        include_bytes!("../tests/fixtures/import/swift-event-cache-legacy.json");
    const CORRUPT_IMPORT_CACHE: &[u8] =
        include_bytes!("../tests/fixtures/import/corrupt-event-cache.json");

    fn calendar_with_role(access_role: Option<&str>) -> CalendarDisplay {
        CalendarDisplay {
            id: "a@example.com::calendar".to_string(),
            source_calendar_id: None,
            account: "a@example.com".to_string(),
            account_display_name: None,
            display_name: "Calendar".to_string(),
            is_primary: false,
            is_selected: true,
            color_hex: None,
            access_role: access_role.map(str::to_string),
        }
    }

    #[test]
    fn the_swift_cache_shape_preserves_every_display_field() {
        let metadata = display(HAPPY).expect("the Swift cache shape is readable");

        assert_eq!(metadata.cached_at, 1_800_000_000);
        assert_eq!(metadata.events.len(), 2);
        assert!(
            metadata.notes.is_empty(),
            "a Swift-written cache needs no note"
        );

        let standup = &metadata.events[0];
        assert_eq!(
            standup.identity,
            EventIdentity {
                provider: "google".to_string(),
                event: "synthetic-standup".to_string(),
                account: "a@example.com".to_string(),
                calendar: "a@example.com::primary".to_string(),
                original_start_reference: Some(821_696_400.0),
            }
        );
        assert_eq!(standup.identity.original_start_unix(), Some(1_800_003_600));
        assert_eq!(standup.calendar_display_name, "Work");
        assert_eq!(standup.account_display_name, "A Example");
        assert!(standup.is_from_cache);
        assert_eq!(standup.calendar_label(), "Work");

        let review = &metadata.events[1];
        assert_eq!(review.identity.original_start_reference, None);
        assert_eq!(review.identity.original_start_unix(), None);
        assert_eq!(review.calendar_display_name, "  Team calendar  ");
        assert_eq!(review.calendar_label(), "Team calendar");
        assert_eq!(review.account_display_name, "B Example");

        assert_eq!(
            metadata
                .accounts
                .iter()
                .map(|account| account.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a@example.com", "b@example.com"]
        );

        let first = metadata.account("a@example.com").expect("account a");
        assert_eq!(first.display_name, "A Example");
        assert_eq!(first.fetched_at, Some(1_799_996_400));
        let coverage = first.coverage.as_ref().expect("coverage");
        assert_eq!(
            coverage.calendar_ids,
            BTreeSet::from([
                "a@example.com::primary".to_string(),
                "a@example.com::shared".to_string(),
            ])
        );
        assert_eq!(
            coverage.window,
            FetchWindow {
                start: 1_799_992_800,
                end: 1_800_088_800,
            }
        );

        assert_eq!(first.calendars.len(), 2);
        let primary = &first.calendars[0];
        assert_eq!(primary.id, "a@example.com::primary");
        assert_eq!(primary.source_calendar_id.as_deref(), Some("primary"));
        assert_eq!(primary.account, "a@example.com");
        assert_eq!(primary.account_display_name.as_deref(), Some("A Example"));
        assert_eq!(primary.display_name, "Work");
        assert!(primary.is_primary);
        assert!(primary.is_selected);
        assert_eq!(primary.color_hex.as_deref(), Some("#1a73e8"));
        assert_eq!(primary.access_role.as_deref(), Some("owner"));
        assert_eq!(primary.access_warning(), None);
        assert_eq!(primary.api_calendar_id(), "primary");

        let shared = &first.calendars[1];
        assert_eq!(shared.source_calendar_id.as_deref(), Some("shared"));
        assert_eq!(shared.account_display_name, None);
        assert_eq!(shared.display_name, "Shared read-only");
        assert!(!shared.is_primary);
        assert!(shared.is_selected);
        assert_eq!(shared.color_hex.as_deref(), Some("#e8710a"));
        assert_eq!(shared.access_role.as_deref(), Some("freeBusyReader"));
        assert_eq!(
            shared.access_warning(),
            Some("Limited access: some meeting details are unavailable.")
        );
        assert_eq!(shared.api_calendar_id(), "shared");

        let second = metadata.account("b@example.com").expect("account b");
        assert_eq!(second.display_name, "B Example");
        assert_eq!(second.fetched_at, None);
        assert_eq!(second.coverage, None);
        assert_eq!(second.calendars.len(), 1);
        let team = &second.calendars[0];
        assert_eq!(team.source_calendar_id, None);
        assert_eq!(team.account_display_name.as_deref(), Some("B Example"));
        assert_eq!(team.display_name, "Team calendar");
        assert!(!team.is_primary);
        assert!(!team.is_selected);
        assert_eq!(team.color_hex, None);
        assert_eq!(team.access_role.as_deref(), Some("none"));
        assert_eq!(
            team.access_warning(),
            Some("Calendar access is unavailable. Ask its owner for access.")
        );
        assert_eq!(team.api_calendar_id(), "b@example.com::team");

        assert_eq!(
            metadata
                .calendars()
                .map(|calendar| calendar.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "a@example.com::primary",
                "a@example.com::shared",
                "b@example.com::team"
            ]
        );
        assert_eq!(metadata.account_name("a@example.com"), Some("A Example"));
        assert_eq!(metadata.account_name("b@example.com"), Some("B Example"));
        assert_eq!(metadata.account_name("missing@example.com"), None);
    }

    #[test]
    fn a_legacy_envelope_without_accounts_still_yields_event_display() {
        let metadata = display(LEGACY).expect("a legacy envelope is readable");

        assert_eq!(metadata.cached_at, 1_800_000_000);
        assert_eq!(metadata.events.len(), 1);
        assert_eq!(metadata.events[0].calendar_display_name, "Work");
        assert_eq!(metadata.events[0].calendar_label(), "Work");
        assert!(metadata.accounts.is_empty());
        assert!(metadata.notes.is_empty());
        assert_eq!(metadata.account_name("a@example.com"), None);
    }

    #[test]
    fn optional_calendar_display_fields_default_to_absent() {
        let metadata = display(SPARSE).expect("a sparse cache is readable");

        let account = metadata.account("c@example.com").expect("keyed account");
        assert_eq!(account.display_name, "C Example");
        let calendar = &account.calendars[0];
        assert_eq!(calendar.source_calendar_id, None);
        assert_eq!(calendar.account_display_name, None);
        assert_eq!(calendar.color_hex, None);
        assert_eq!(calendar.access_role, None);
        assert_eq!(calendar.access_warning(), None);
        assert_eq!(calendar.api_calendar_id(), "c@example.com::sparse");
        assert!(!calendar.is_primary);
        assert!(calendar.is_selected);

        let coverage = account.coverage.as_ref().expect("coverage");
        assert!(coverage.calendar_ids.is_empty());
        assert_eq!(coverage.window.start, 1_799_992_800);

        assert_eq!(metadata.events[0].calendar_display_name, "");
        assert_eq!(metadata.events[0].calendar_label(), "C Example");
    }

    #[test]
    fn an_account_entry_key_that_differs_from_its_id_is_reported() {
        let metadata = display(SPARSE).expect("a sparse cache is readable");

        assert_eq!(
            metadata.notes,
            vec![DisplayNote::AccountEntryMismatch {
                key: "c@example.com".to_string(),
                account: "other@example.com".to_string(),
            }]
        );
        assert!(metadata.account("c@example.com").is_some());
        assert!(metadata.account("other@example.com").is_none());
    }

    #[test]
    fn two_records_with_the_same_identity_and_different_display_are_rejected() {
        let error = display(CONFLICTING).expect_err("a display conflict is rejected");

        match error {
            ImportError::ConflictingOccurrence { occurrence } => assert_eq!(
                occurrence,
                "a@example.com::a@example.com::primary::synthetic-conflict@1800003600"
            ),
            other => panic!("expected a conflicting occurrence, got {other:?}"),
        }
    }

    #[test]
    fn an_exact_duplicate_collapses_with_a_note() {
        let metadata = display(DUPLICATE).expect("an exact duplicate is tolerated");

        assert_eq!(metadata.events.len(), 1);
        assert_eq!(
            metadata.notes,
            vec![DisplayNote::DuplicateEventCollapsed {
                occurrence: "a@example.com::a@example.com::primary::synthetic-conflict@1800003600"
                    .to_string(),
            }]
        );
    }

    #[test]
    fn a_wrongly_typed_display_field_is_a_decode_error() {
        let error = display(WRONG_TYPE).expect_err("a number is not a display name");

        assert!(
            matches!(error, ImportError::Decode(_)),
            "expected a decode error, got {error:?}"
        );
    }

    #[test]
    fn a_sub_second_difference_in_original_start_keeps_both_records() {
        let metadata = display(TWINS).expect("two distinct Swift identities stay readable");

        assert_eq!(metadata.events.len(), 2);
        assert!(metadata.notes.is_empty());
        let first = &metadata.events[0];
        let second = &metadata.events[1];
        assert_eq!(first.identity.original_start_reference, Some(821_696_400.0));
        assert_eq!(
            second.identity.original_start_reference,
            Some(821_696_400.25)
        );
        assert_eq!(first.identity.original_start_unix(), Some(1_800_003_600));
        assert_eq!(second.identity.original_start_unix(), Some(1_800_003_600));
        assert_eq!(first.calendar_display_name, "Work");
        assert_eq!(second.calendar_display_name, "Work (moved)");
    }

    #[test]
    fn a_payload_the_importer_accepts_without_display_fields_is_readable() {
        let imported = crate::import::cache(MINIMAL_IMPORT_SHAPE)
            .expect("the importer accepts the minimal cache shape");
        assert_eq!(imported.events.len(), 1);

        let metadata =
            display(MINIMAL_IMPORT_SHAPE).expect("a cosmetic field must not block a migration");

        assert_eq!(metadata.events.len(), 1);
        let event = &metadata.events[0];
        assert_eq!(event.identity.account, "a");
        assert_eq!(event.calendar_display_name, "");
        assert_eq!(event.account_display_name, "");
        assert!(!event.is_from_cache);
        assert_eq!(event.calendar_label(), "a::p");
        assert!(metadata.accounts.is_empty());
        assert!(metadata.notes.is_empty());
    }

    #[test]
    fn the_access_warning_matches_the_swift_roles() {
        for role in [
            None,
            Some("reader"),
            Some("writer"),
            Some("writerWithoutPrivateAccess"),
            Some("owner"),
        ] {
            assert_eq!(calendar_with_role(role).access_warning(), None, "{role:?}");
        }
        assert_eq!(
            calendar_with_role(Some("freeBusyReader")).access_warning(),
            Some("Limited access: some meeting details are unavailable.")
        );
        assert_eq!(
            calendar_with_role(Some("none")).access_warning(),
            Some("Calendar access is unavailable. Ask its owner for access.")
        );
        assert_eq!(
            calendar_with_role(Some("futureRole")).access_warning(),
            Some("Calendar access could not be verified.")
        );
    }

    #[test]
    fn the_display_reader_is_never_stricter_than_the_cache_importer() {
        let fixtures: &[(&str, &[u8])] = &[
            ("display/swift-cache.json", HAPPY),
            ("display/legacy-cache.json", LEGACY),
            ("display/conflicting-display.json", CONFLICTING),
            ("display/duplicate-display.json", DUPLICATE),
            ("display/sparse-display.json", SPARSE),
            ("display/sub-second-twins.json", TWINS),
            ("display/minimal-import-shape.json", MINIMAL_IMPORT_SHAPE),
            ("import/swift-event-cache.json", SWIFT_IMPORT_CACHE),
            ("import/swift-event-cache-legacy.json", SWIFT_IMPORT_LEGACY),
            ("import/corrupt-event-cache.json", CORRUPT_IMPORT_CACHE),
        ];

        for (name, bytes) in fixtures {
            let Ok(imported) = crate::import::cache(bytes) else {
                continue;
            };
            let shown = match display(bytes) {
                Ok(shown) => shown,
                Err(ImportError::ConflictingOccurrence { .. }) => {
                    // The importer drops display fields, so it cannot see a conflict that is
                    // visible only in them. Swift's own cache load does reject such a file.
                    continue;
                }
                Err(other) => panic!(
                    "{name}: the importer parsed the payload but display failed on its shape: {other:?}"
                ),
            };

            let mut imported_identities = imported
                .events
                .iter()
                .map(|event| {
                    (
                        event.account.clone(),
                        event.calendar.clone(),
                        event.id.clone(),
                        event.original_start,
                    )
                })
                .collect::<Vec<_>>();
            imported_identities.sort();
            let mut shown_identities = shown
                .events
                .iter()
                .map(|event| {
                    (
                        event.identity.account.clone(),
                        event.identity.calendar.clone(),
                        event.identity.scheduled_id(),
                        event.identity.original_start_unix(),
                    )
                })
                .collect::<Vec<_>>();
            shown_identities.sort();

            assert_eq!(
                shown_identities, imported_identities,
                "{name}: display and import disagree about the cached occurrences"
            );
        }
    }

    #[test]
    fn the_swift_cache_keys_are_read_or_documented_as_ignored() {
        // Freezes the classification: a key a later Swift version adds fails this check
        // instead of being dropped without a decision.
        let read_event = [
            "providerID",
            "eventID",
            "accountID",
            "calendarID",
            "calendarDisplayName",
            "accountDisplayName",
            "originalStartDate",
            "isFromCache",
        ];
        let ignored_event = [
            "iCalUID",
            "recurringEventID",
            "title",
            "startDate",
            "endDate",
            "timeZoneIdentifier",
            "eventType",
            "status",
            "rsvpStatus",
            "busyState",
            "isAllDay",
            "organizerDomain",
            "attendeeDomains",
            "location",
            "meetingRoom",
            "eventDescription",
            "conferenceLinks",
            "htmlLink",
            "updatedAt",
        ];
        let read_account = ["account", "calendars", "fetchedAt", "coverage"];
        let read_account_value = ["id", "displayName"];
        let read_calendar = [
            "id",
            "sourceCalendarID",
            "accountID",
            "accountDisplayName",
            "displayName",
            "isPrimary",
            "isSelected",
            "colorHex",
            "accessRole",
        ];
        let read_coverage = ["calendarIDs", "window"];
        let read_window = ["start", "end"];

        let payload: serde_json::Value = serde_json::from_slice(HAPPY).expect("fixture json");
        let event = payload["events"][0].as_object().expect("event object");
        for key in event.keys() {
            assert!(
                read_event.contains(&key.as_str()) || ignored_event.contains(&key.as_str()),
                "event key {key} is neither read nor documented as ignored"
            );
        }
        let account_entry = payload["accounts"]["a@example.com"]
            .as_object()
            .expect("account object");
        for key in account_entry.keys() {
            assert!(
                read_account.contains(&key.as_str()),
                "account key {key} is not read"
            );
        }
        for key in account_entry["account"]
            .as_object()
            .expect("account value")
            .keys()
        {
            assert!(
                read_account_value.contains(&key.as_str()),
                "account value key {key} is not read"
            );
        }
        for key in account_entry["calendars"][0]
            .as_object()
            .expect("calendar object")
            .keys()
        {
            assert!(
                read_calendar.contains(&key.as_str()),
                "calendar key {key} is not read"
            );
        }
        let coverage = account_entry["coverage"].as_object().expect("coverage");
        for key in coverage.keys() {
            assert!(
                read_coverage.contains(&key.as_str()),
                "coverage key {key} is not read"
            );
        }
        for key in coverage["window"].as_object().expect("window").keys() {
            assert!(
                read_window.contains(&key.as_str()),
                "window key {key} is not read"
            );
        }
        assert_eq!(
            read_event.len() + ignored_event.len(),
            27,
            "Swift's CalendarEventOccurrence has 27 stored properties"
        );
    }
}
