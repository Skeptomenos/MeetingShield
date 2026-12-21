//! User preferences: defaults, normalization, calendar and account isolation, and a
//! recovery-guarded settings file.
//!
//! Swift reference: `AppSettingsSnapshot`, `AppSettingsStore`, `SettingsPreferences` and
//! `SettingsRecoveryEdits`. `CoreFoundation` preferences are replaced by one JSON file
//! written atomically by [`crate::storage`].
//!
//! Payload keys are snake_case. Only the legacy `visibleWindowDays` key is still read from
//! an older payload; migrating a real Swift-written preferences domain is a separate,
//! approval-gated task and is not attempted here.
//!
//! A settings file that exists but does not decode is never replaced by an ordinary
//! update. The in-memory snapshot keeps the user's edits, the failure is reported, and
//! [`PreferencesStore::retry_persistence`] merges those edits into a repaired file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::storage::{JsonFile, StorageError};
use crate::Meeting;

/// Browser identifier for "let the system decide".
pub const SYSTEM_DEFAULT_BROWSER: &str = "systemDefault";
/// Visibility kinds, matching the Swift raw values.
pub const VISIBILITY_NEXT_MEETING_ONLY: &str = "nextMeetingOnly";
/// Visibility kinds, matching the Swift raw values.
pub const VISIBILITY_NEXT_HOURS: &str = "nextHours";
/// Visibility kinds, matching the Swift raw values.
pub const VISIBILITY_TODAY: &str = "today";
/// Visibility kinds, matching the Swift raw values.
pub const VISIBILITY_NEXT_DAYS: &str = "nextDays";

/// Smallest lead time in seconds.
pub const MIN_LEAD_TIME: i64 = 30;
/// Largest lead time in seconds.
pub const MAX_LEAD_TIME: i64 = 900;
/// Lead and snooze values move in thirty second steps.
pub const LEAD_TIME_STEP: i64 = 30;
/// Smallest snooze duration in seconds.
pub const MIN_SNOOZE_DURATION: i64 = 30;
/// Largest snooze duration in seconds.
pub const MAX_SNOOZE_DURATION: i64 = 15 * 60;
/// Snooze durations move in thirty second steps.
pub const SNOOZE_STEP: i64 = 30;
/// Orbit's initial snooze. Existing choices and Swift imports keep their durations.
pub const DEFAULT_SNOOZE_DURATION: i64 = 60;
/// Smallest menu visibility window in hours.
pub const MIN_VISIBILITY_HOURS: i32 = 1;
/// Largest menu visibility window in hours.
pub const MAX_VISIBILITY_HOURS: i32 = 12;
/// Smallest menu visibility window in days.
pub const MIN_VISIBILITY_DAYS: i32 = 1;
/// Largest menu visibility window in days.
pub const MAX_VISIBILITY_DAYS: i32 = 7;

/// Which browser and profile a meeting link opens in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserSelection {
    /// Browser identifier; [`SYSTEM_DEFAULT_BROWSER`] hands the choice to macOS.
    #[serde(default = "default_browser_kind")]
    pub browser: String,
    /// Profile identifier for browsers that support profiles.
    #[serde(default)]
    pub profile_id: Option<String>,
}

impl Default for BrowserSelection {
    fn default() -> Self {
        Self {
            browser: SYSTEM_DEFAULT_BROWSER.to_string(),
            profile_id: None,
        }
    }
}

impl BrowserSelection {
    /// The system default browser without a profile.
    pub fn system_default() -> Self {
        Self::default()
    }

    /// Whether this browser can open a named profile.
    pub fn supports_profile_selection(&self) -> bool {
        matches!(self.browser.as_str(), "chrome" | "arc" | "chromium")
    }
}

/// The menu bar visibility window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibilityWindow {
    /// One of the `VISIBILITY_*` kinds.
    #[serde(default = "default_visibility_kind")]
    pub kind: String,
    /// Hours used by [`VISIBILITY_NEXT_HOURS`].
    #[serde(default = "default_visibility_hours")]
    pub hours: i32,
    /// Days used by [`VISIBILITY_NEXT_DAYS`].
    #[serde(default = "default_visibility_days")]
    pub days: i32,
}

impl Default for VisibilityWindow {
    fn default() -> Self {
        Self {
            kind: VISIBILITY_TODAY.to_string(),
            hours: 4,
            days: 1,
        }
    }
}

/// Per-calendar overrides. Enum-valued sets keep the Swift raw values so the filtering
/// module can map them to its own types.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarPreference {
    /// Calendar identifier. The key in [`Preferences::calendar_settings`] is authoritative.
    #[serde(default)]
    pub calendar: String,
    /// Whether alerts fire for this calendar.
    #[serde(default = "default_true")]
    pub alerts_enabled: bool,
    /// Browser override for this calendar.
    #[serde(default)]
    pub browser: Option<BrowserSelection>,
    /// Lead time override in seconds.
    #[serde(default)]
    pub lead_time_override: Option<i64>,
    /// Included event type raw values.
    #[serde(default)]
    pub event_types: BTreeSet<String>,
    /// Included RSVP raw values.
    #[serde(default)]
    pub rsvp_statuses: BTreeSet<String>,
    /// Included busy-state raw values.
    #[serde(default)]
    pub busy_states: BTreeSet<String>,
    /// Whether all-day events are included.
    #[serde(default)]
    pub include_all_day: bool,
}

impl CalendarPreference {
    /// The same defaults as `CalendarSettings.defaults` in Swift.
    pub fn defaults(calendar: &str) -> Self {
        Self {
            calendar: calendar.to_string(),
            alerts_enabled: true,
            browser: None,
            lead_time_override: None,
            event_types: BTreeSet::from(["default".to_string()]),
            rsvp_statuses: BTreeSet::from([
                "accepted".to_string(),
                "tentative".to_string(),
                "needsAction".to_string(),
                "unknown".to_string(),
            ]),
            busy_states: BTreeSet::from(["busy".to_string()]),
            include_all_day: false,
        }
    }
}

/// Everything the app remembers about its owner's choices.
///
/// Selection rules: an explicit selection (including an explicit empty one) is final. Until
/// the first explicit edit, the provider's remembered defaults decide, and with no
/// remembered defaults every calendar is selected. Account disabling always wins over
/// calendar selection.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Preferences {
    /// Browser used when a calendar has no override.
    pub default_browser: BrowserSelection,
    /// Lead time in seconds before a meeting start.
    pub default_lead_time: i64,
    /// Snooze duration in seconds.
    pub global_snooze_duration: i64,
    /// Menu bar visibility window.
    pub visibility_window: VisibilityWindow,
    /// Whether meeting titles appear in the menu bar.
    pub show_event_titles_in_menu_bar: bool,
    /// Whether alert sounds are enabled.
    pub sound_enabled: bool,
    /// Whether the urgent reminder repeats its sound.
    pub urgent_repeat_sound_enabled: bool,
    /// Whether presentation mode is on by default.
    pub presentation_mode_default: bool,
    /// Whether the app starts at login.
    pub launch_at_login_enabled: bool,
    /// Whether a wake grace period protects a meeting that started during sleep.
    pub wake_grace_enabled: bool,
    selected_calendar_ids: BTreeSet<String>,
    has_explicit_calendar_selection: bool,
    /// The provider's calendar visibility, remembered for offline filtering.
    pub provider_default_calendar_ids: Option<BTreeSet<String>>,
    /// Accounts the owner disabled. Disabling wins over calendar selection.
    pub disabled_google_account_ids: BTreeSet<String>,
    /// Display names for accounts.
    pub account_nicknames: BTreeMap<String, String>,
    /// Display names for calendars.
    pub calendar_aliases: BTreeMap<String, String>,
    /// Per-calendar overrides.
    pub calendar_settings: BTreeMap<String, CalendarPreference>,
    /// Rule payloads, kept verbatim until the rule engine owns their shape.
    pub rules: Vec<serde_json::Value>,
    /// Google OAuth client identifier.
    pub google_oauth_client_id: String,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            default_browser: BrowserSelection::system_default(),
            default_lead_time: 120,
            global_snooze_duration: DEFAULT_SNOOZE_DURATION,
            visibility_window: VisibilityWindow::default(),
            show_event_titles_in_menu_bar: true,
            sound_enabled: false,
            urgent_repeat_sound_enabled: false,
            presentation_mode_default: false,
            launch_at_login_enabled: false,
            wake_grace_enabled: true,
            selected_calendar_ids: BTreeSet::new(),
            has_explicit_calendar_selection: false,
            provider_default_calendar_ids: None,
            disabled_google_account_ids: BTreeSet::new(),
            account_nicknames: BTreeMap::new(),
            calendar_aliases: BTreeMap::new(),
            calendar_settings: BTreeMap::new(),
            rules: Vec::new(),
            google_oauth_client_id: String::new(),
        }
    }
}

/// Fields that may be absent in older payloads, plus the legacy menu-days key.
#[derive(Deserialize)]
struct RawPreferences {
    #[serde(default)]
    default_browser: Option<BrowserSelection>,
    #[serde(default)]
    default_lead_time: Option<i64>,
    #[serde(default)]
    global_snooze_duration: Option<i64>,
    #[serde(default)]
    visibility_window: Option<VisibilityWindow>,
    #[serde(default, alias = "visibleWindowDays")]
    visible_window_days: Option<i32>,
    #[serde(default)]
    show_event_titles_in_menu_bar: Option<bool>,
    #[serde(default)]
    sound_enabled: Option<bool>,
    #[serde(default)]
    urgent_repeat_sound_enabled: Option<bool>,
    #[serde(default)]
    presentation_mode_default: Option<bool>,
    #[serde(default)]
    launch_at_login_enabled: Option<bool>,
    #[serde(default)]
    wake_grace_enabled: Option<bool>,
    #[serde(default)]
    selected_calendar_ids: Option<BTreeSet<String>>,
    #[serde(default)]
    has_explicit_calendar_selection: Option<bool>,
    #[serde(default)]
    provider_default_calendar_ids: Option<BTreeSet<String>>,
    #[serde(default)]
    disabled_google_account_ids: Option<BTreeSet<String>>,
    #[serde(default)]
    account_nicknames: Option<BTreeMap<String, String>>,
    #[serde(default)]
    calendar_aliases: Option<BTreeMap<String, String>>,
    #[serde(default)]
    calendar_settings: Option<BTreeMap<String, CalendarPreference>>,
    #[serde(default)]
    rules: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    google_oauth_client_id: Option<String>,
}

impl<'de> Deserialize<'de> for Preferences {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawPreferences::deserialize(deserializer)?;
        let defaults = Preferences::default();
        let selected_calendar_ids = raw.selected_calendar_ids.unwrap_or_default();
        let has_explicit_calendar_selection = raw
            .has_explicit_calendar_selection
            .unwrap_or(!selected_calendar_ids.is_empty());
        let visibility_window = match raw.visibility_window {
            Some(saved) => saved,
            None => {
                let mut window = defaults.visibility_window;
                if let Some(days) = raw.visible_window_days {
                    window.days = days;
                }
                window
            }
        };
        Ok(Preferences {
            default_browser: raw.default_browser.unwrap_or(defaults.default_browser),
            default_lead_time: raw.default_lead_time.unwrap_or(defaults.default_lead_time),
            global_snooze_duration: raw
                .global_snooze_duration
                .unwrap_or(defaults.global_snooze_duration),
            visibility_window,
            show_event_titles_in_menu_bar: raw
                .show_event_titles_in_menu_bar
                .unwrap_or(defaults.show_event_titles_in_menu_bar),
            sound_enabled: raw.sound_enabled.unwrap_or(defaults.sound_enabled),
            urgent_repeat_sound_enabled: raw
                .urgent_repeat_sound_enabled
                .unwrap_or(defaults.urgent_repeat_sound_enabled),
            presentation_mode_default: raw
                .presentation_mode_default
                .unwrap_or(defaults.presentation_mode_default),
            launch_at_login_enabled: raw
                .launch_at_login_enabled
                .unwrap_or(defaults.launch_at_login_enabled),
            wake_grace_enabled: raw
                .wake_grace_enabled
                .unwrap_or(defaults.wake_grace_enabled),
            selected_calendar_ids,
            has_explicit_calendar_selection,
            provider_default_calendar_ids: raw.provider_default_calendar_ids,
            disabled_google_account_ids: raw.disabled_google_account_ids.unwrap_or_default(),
            account_nicknames: raw.account_nicknames.unwrap_or_default(),
            calendar_aliases: raw.calendar_aliases.unwrap_or_default(),
            calendar_settings: raw.calendar_settings.unwrap_or_default(),
            rules: raw.rules.unwrap_or_default(),
            google_oauth_client_id: raw.google_oauth_client_id.unwrap_or_default(),
        })
    }
}

impl Preferences {
    /// The calendars the owner explicitly selected.
    pub fn selected_calendar_ids(&self) -> &BTreeSet<String> {
        &self.selected_calendar_ids
    }

    /// Whether the owner has made an explicit calendar choice, including an empty one.
    pub fn has_explicit_calendar_selection(&self) -> bool {
        self.has_explicit_calendar_selection
    }

    /// Replace the selection and mark it explicit. An empty input is a valid explicit
    /// "no calendars".
    pub fn select_calendars<I: IntoIterator<Item = String>>(&mut self, calendar_ids: I) {
        self.selected_calendar_ids = calendar_ids.into_iter().collect();
        self.has_explicit_calendar_selection = true;
    }

    /// Tick or untick one calendar.
    ///
    /// The first edit starts from the calendars the provider shows as visible and then
    /// marks the selection explicit, so later provider changes cannot resurrect an
    /// unchecked calendar. `provider_visible` holds the calendar IDs the provider marks
    /// visible right now.
    pub fn set_calendar_selected(
        &mut self,
        selected: bool,
        calendar_id: &str,
        provider_visible: &BTreeSet<String>,
    ) {
        if !self.has_explicit_calendar_selection {
            self.selected_calendar_ids = provider_visible.clone();
            self.has_explicit_calendar_selection = true;
        }
        if selected {
            self.selected_calendar_ids.insert(calendar_id.to_string());
        } else {
            self.selected_calendar_ids.remove(calendar_id);
        }
    }

    /// Remember the provider's current calendar visibility for offline filtering.
    pub fn record_provider_default_calendar_ids(&mut self, calendar_ids: BTreeSet<String>) {
        self.provider_default_calendar_ids = Some(calendar_ids);
    }

    /// Copy another snapshot's selection, including its explicit flag.
    pub fn restore_calendar_selection(&mut self, from: &Preferences) {
        self.selected_calendar_ids = from.selected_calendar_ids.clone();
        self.has_explicit_calendar_selection = from.has_explicit_calendar_selection;
    }

    /// Whether a calendar takes part in protection.
    ///
    /// An explicit selection decides. Before that, remembered provider defaults decide,
    /// and with none remembered every calendar is selected.
    pub fn is_calendar_selected(&self, calendar_id: &str) -> bool {
        if self.has_explicit_calendar_selection {
            return self.selected_calendar_ids.contains(calendar_id);
        }
        match &self.provider_default_calendar_ids {
            Some(calendar_ids) => calendar_ids.contains(calendar_id),
            None => true,
        }
    }

    /// Whether an account's calendars take part in protection.
    pub fn is_account_enabled(&self, account_id: &str) -> bool {
        !self.disabled_google_account_ids.contains(account_id)
    }

    /// Whether a meeting is protected: account enabled and calendar selected.
    pub fn protects(&self, meeting: &Meeting) -> bool {
        self.is_account_enabled(&meeting.account) && self.is_calendar_selected(&meeting.calendar)
    }

    /// The overrides for one calendar, or the defaults when none are stored.
    pub fn calendar_preference(&self, calendar_id: &str) -> CalendarPreference {
        self.calendar_settings
            .get(calendar_id)
            .cloned()
            .unwrap_or_else(|| CalendarPreference::defaults(calendar_id))
    }

    /// The stored nickname for an account, ignoring blank values.
    pub fn account_nickname(&self, account_id: &str) -> Option<&str> {
        non_empty_alias(self.account_nicknames.get(account_id))
    }

    /// The stored alias for a calendar, ignoring blank values.
    pub fn calendar_alias(&self, calendar_id: &str) -> Option<&str> {
        non_empty_alias(self.calendar_aliases.get(calendar_id))
    }

    /// Clamp and round every value into its supported range.
    pub fn normalize(&mut self) {
        self.default_lead_time = Self::normalized_lead_time(self.default_lead_time);
        self.global_snooze_duration = Self::normalized_snooze_duration(self.global_snooze_duration);
        self.visibility_window.hours = self
            .visibility_window
            .hours
            .clamp(MIN_VISIBILITY_HOURS, MAX_VISIBILITY_HOURS);
        self.visibility_window.days = self
            .visibility_window
            .days
            .clamp(MIN_VISIBILITY_DAYS, MAX_VISIBILITY_DAYS);
        if self.default_browser.browser == SYSTEM_DEFAULT_BROWSER {
            self.default_browser.profile_id = None;
        }
        self.account_nicknames = normalized_aliases(&self.account_nicknames);
        self.calendar_aliases = normalized_aliases(&self.calendar_aliases);
    }

    /// A normalized copy.
    pub fn normalized(&self) -> Preferences {
        let mut copy = self.clone();
        copy.normalize();
        copy
    }

    /// Clamp a lead time to `30...900` and round it to the nearest thirty seconds, with
    /// halves away from zero.
    pub fn normalized_lead_time(value: i64) -> i64 {
        round_to_step(value, MIN_LEAD_TIME, MAX_LEAD_TIME, LEAD_TIME_STEP)
    }

    /// Clamp a snooze duration to `30...900` and round it to the nearest thirty seconds.
    pub fn normalized_snooze_duration(value: i64) -> i64 {
        round_to_step(value, MIN_SNOOZE_DURATION, MAX_SNOOZE_DURATION, SNOOZE_STEP)
    }
}

/// Clamp into the range, then round to the nearest step, halves away from zero.
fn round_to_step(value: i64, minimum: i64, maximum: i64, step: i64) -> i64 {
    let clamped = value.clamp(minimum, maximum);
    ((clamped as f64 / step as f64).round() as i64) * step
}

fn normalized_aliases(aliases: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    aliases
        .iter()
        .filter_map(|(key, value)| {
            let key = key.trim();
            let value = value.trim();
            if key.is_empty() || value.is_empty() {
                None
            } else {
                Some((key.to_string(), value.to_string()))
            }
        })
        .collect()
}

fn non_empty_alias(value: Option<&String>) -> Option<&str> {
    let trimmed = value.map(|value| value.trim()).unwrap_or("");
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn default_true() -> bool {
    true
}

fn default_browser_kind() -> String {
    SYSTEM_DEFAULT_BROWSER.to_string()
}

fn default_visibility_kind() -> String {
    VISIBILITY_TODAY.to_string()
}

fn default_visibility_hours() -> i32 {
    VisibilityWindow::default().hours
}

fn default_visibility_days() -> i32 {
    VisibilityWindow::default().days
}

/// The settings file plus the recovery decision that guards it.
pub struct PreferencesStore {
    file: JsonFile<Preferences>,
    snapshot: Preferences,
    needs_recovery: bool,
    failure: Option<StorageError>,
    edits: RecoveryEdits,
}

impl PreferencesStore {
    /// Open the store at `path`, reading the saved snapshot once.
    ///
    /// A missing file is a fresh install: the defaults apply and the first update persists.
    /// A file that cannot be read keeps the defaults in memory, reports the failure and
    /// blocks writes until [`Self::retry_persistence`] succeeds or the owner chooses
    /// [`Self::restore_defaults`].
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let mut store = Self {
            file: JsonFile::new(path),
            snapshot: Preferences::default(),
            needs_recovery: false,
            failure: None,
            edits: RecoveryEdits::default(),
        };
        match store.file.load() {
            Ok(Some(saved)) => store.snapshot = saved.normalized(),
            Ok(None) => {}
            Err(error) => {
                store.needs_recovery = true;
                store.failure = Some(error);
            }
        }
        store
    }

    /// The settings file.
    pub fn path(&self) -> &Path {
        self.file.path()
    }

    /// The current snapshot. It is always normalized.
    pub fn snapshot(&self) -> &Preferences {
        &self.snapshot
    }

    /// The last persistence problem, cleared by a successful write.
    pub fn persistence_failure(&self) -> Option<StorageError> {
        self.failure
    }

    /// Whether the saved file still has to be repaired before writes resume.
    pub fn is_recovery_pending(&self) -> bool {
        self.needs_recovery
    }

    /// Apply one change, normalize it, keep it in memory and persist it.
    ///
    /// While recovery is pending the change stays in memory only, and is remembered so
    /// [`Self::retry_persistence`] can merge it into the repaired file.
    pub fn update(&mut self, change: impl FnOnce(&mut Preferences)) {
        let previous = self.snapshot.clone();
        let mut updated = previous.clone();
        change(&mut updated);
        updated.normalize();
        if self.needs_recovery {
            self.edits.record(&previous, &updated);
        }
        self.snapshot = updated;
        self.persist();
    }

    /// Replace the file with the defaults. This is the owner's explicit choice and the only
    /// path that overwrites an unreadable file.
    pub fn restore_defaults(&mut self) {
        self.needs_recovery = false;
        self.edits = RecoveryEdits::default();
        self.snapshot = Preferences::default();
        self.persist();
    }

    /// Retry after a failed read or write.
    ///
    /// A repaired file is re-read, the in-memory edits are merged into it, and the result is
    /// normalized and written. Returns whether persistence succeeded.
    pub fn retry_persistence(&mut self) -> bool {
        if self.needs_recovery {
            match self.file.load() {
                Ok(saved) => {
                    let mut recovered = saved.unwrap_or_default();
                    self.edits.apply(&mut recovered);
                    self.snapshot = recovered.normalized();
                    self.needs_recovery = false;
                }
                Err(error) => {
                    self.failure = Some(error);
                    return false;
                }
            }
        }
        self.persist();
        self.failure.is_none()
    }

    fn persist(&mut self) {
        if self.needs_recovery {
            return;
        }
        match self.file.save(&self.snapshot) {
            Ok(()) => {
                self.failure = None;
                self.edits = RecoveryEdits::default();
            }
            Err(error) => self.failure = Some(error),
        }
    }
}

/// The changes made since the unreadable file was loaded, ready to merge into a repaired
/// copy.
///
/// Scalar fields are copied whole. Maps and per-calendar overrides are recorded per key so
/// unrelated repaired entries survive.
#[derive(Clone, Debug, Default)]
struct RecoveryEdits {
    target: Preferences,
    fields: BTreeSet<&'static str>,
    disabled_accounts: BTreeMap<String, bool>,
    nicknames: BTreeMap<String, Option<String>>,
    aliases: BTreeMap<String, Option<String>>,
    calendars: BTreeMap<String, Option<CalendarPreference>>,
}

impl RecoveryEdits {
    fn record(&mut self, previous: &Preferences, current: &Preferences) {
        self.target = current.clone();
        if previous.default_browser != current.default_browser {
            self.fields.insert("default_browser");
        }
        if previous.default_lead_time != current.default_lead_time {
            self.fields.insert("default_lead_time");
        }
        if previous.global_snooze_duration != current.global_snooze_duration {
            self.fields.insert("global_snooze_duration");
        }
        if previous.visibility_window != current.visibility_window {
            self.fields.insert("visibility_window");
        }
        if previous.show_event_titles_in_menu_bar != current.show_event_titles_in_menu_bar {
            self.fields.insert("show_event_titles_in_menu_bar");
        }
        if previous.sound_enabled != current.sound_enabled {
            self.fields.insert("sound_enabled");
        }
        if previous.urgent_repeat_sound_enabled != current.urgent_repeat_sound_enabled {
            self.fields.insert("urgent_repeat_sound_enabled");
        }
        if previous.presentation_mode_default != current.presentation_mode_default {
            self.fields.insert("presentation_mode_default");
        }
        if previous.launch_at_login_enabled != current.launch_at_login_enabled {
            self.fields.insert("launch_at_login_enabled");
        }
        if previous.wake_grace_enabled != current.wake_grace_enabled {
            self.fields.insert("wake_grace_enabled");
        }
        if previous.selected_calendar_ids != current.selected_calendar_ids
            || previous.has_explicit_calendar_selection != current.has_explicit_calendar_selection
        {
            self.fields.insert("selection");
        }
        if previous.provider_default_calendar_ids != current.provider_default_calendar_ids {
            self.fields.insert("provider_default_calendar_ids");
        }
        if previous.rules != current.rules {
            self.fields.insert("rules");
        }
        if previous.google_oauth_client_id != current.google_oauth_client_id {
            self.fields.insert("google_oauth_client_id");
        }
        for account_id in previous
            .disabled_google_account_ids
            .union(&current.disabled_google_account_ids)
        {
            let was_disabled = previous.disabled_google_account_ids.contains(account_id);
            let is_disabled = current.disabled_google_account_ids.contains(account_id);
            if was_disabled != is_disabled {
                self.disabled_accounts
                    .insert(account_id.clone(), is_disabled);
            }
        }
        record_map(
            &mut self.nicknames,
            &previous.account_nicknames,
            &current.account_nicknames,
        );
        record_map(
            &mut self.aliases,
            &previous.calendar_aliases,
            &current.calendar_aliases,
        );
        for calendar_id in previous
            .calendar_settings
            .keys()
            .chain(current.calendar_settings.keys())
            .collect::<BTreeSet<_>>()
        {
            if previous.calendar_settings.get(calendar_id)
                != current.calendar_settings.get(calendar_id)
            {
                self.calendars.insert(
                    calendar_id.clone(),
                    current.calendar_settings.get(calendar_id).cloned(),
                );
            }
        }
    }

    fn apply(&self, saved: &mut Preferences) {
        if self.fields.contains("default_browser") {
            saved.default_browser = self.target.default_browser.clone();
        }
        if self.fields.contains("default_lead_time") {
            saved.default_lead_time = self.target.default_lead_time;
        }
        if self.fields.contains("global_snooze_duration") {
            saved.global_snooze_duration = self.target.global_snooze_duration;
        }
        if self.fields.contains("visibility_window") {
            saved.visibility_window = self.target.visibility_window.clone();
        }
        if self.fields.contains("show_event_titles_in_menu_bar") {
            saved.show_event_titles_in_menu_bar = self.target.show_event_titles_in_menu_bar;
        }
        if self.fields.contains("sound_enabled") {
            saved.sound_enabled = self.target.sound_enabled;
        }
        if self.fields.contains("urgent_repeat_sound_enabled") {
            saved.urgent_repeat_sound_enabled = self.target.urgent_repeat_sound_enabled;
        }
        if self.fields.contains("presentation_mode_default") {
            saved.presentation_mode_default = self.target.presentation_mode_default;
        }
        if self.fields.contains("launch_at_login_enabled") {
            saved.launch_at_login_enabled = self.target.launch_at_login_enabled;
        }
        if self.fields.contains("wake_grace_enabled") {
            saved.wake_grace_enabled = self.target.wake_grace_enabled;
        }
        if self.fields.contains("selection") {
            saved.selected_calendar_ids = self.target.selected_calendar_ids.clone();
            saved.has_explicit_calendar_selection = self.target.has_explicit_calendar_selection;
        }
        if self.fields.contains("provider_default_calendar_ids") {
            saved.provider_default_calendar_ids = self.target.provider_default_calendar_ids.clone();
        }
        if self.fields.contains("rules") {
            saved.rules = self.target.rules.clone();
        }
        if self.fields.contains("google_oauth_client_id") {
            saved.google_oauth_client_id = self.target.google_oauth_client_id.clone();
        }
        for (account_id, is_disabled) in &self.disabled_accounts {
            if *is_disabled {
                saved.disabled_google_account_ids.insert(account_id.clone());
            } else {
                saved.disabled_google_account_ids.remove(account_id);
            }
        }
        apply_map(&mut saved.account_nicknames, &self.nicknames);
        apply_map(&mut saved.calendar_aliases, &self.aliases);
        for (calendar_id, preference) in &self.calendars {
            match preference {
                Some(preference) => {
                    saved
                        .calendar_settings
                        .insert(calendar_id.clone(), preference.clone());
                }
                None => {
                    saved.calendar_settings.remove(calendar_id);
                }
            }
        }
    }
}

fn record_map(
    edits: &mut BTreeMap<String, Option<String>>,
    previous: &BTreeMap<String, String>,
    current: &BTreeMap<String, String>,
) {
    for key in previous
        .keys()
        .chain(current.keys())
        .collect::<BTreeSet<_>>()
    {
        if previous.get(key) != current.get(key) {
            edits.insert(key.clone(), current.get(key).cloned());
        }
    }
}

fn apply_map(target: &mut BTreeMap<String, String>, edits: &BTreeMap<String, Option<String>>) {
    for (key, value) in edits {
        match value {
            Some(value) => {
                target.insert(key.clone(), value.clone());
            }
            None => {
                target.remove(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "shield-engine-preferences-{label}-{}-{counter}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("temporary directory");
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn decode(payload: &str) -> Preferences {
        serde_json::from_str(payload).expect("decode settings")
    }

    fn round_trip(settings: &Preferences) -> Preferences {
        let encoded = serde_json::to_string(settings).expect("encode settings");
        serde_json::from_str(&encoded).expect("decode settings")
    }

    fn calendar(account: &str, name: &str) -> String {
        format!("{account}::{name}")
    }

    fn meeting(calendar_id: &str) -> Meeting {
        let mut parts = calendar_id.split("::");
        let account = parts.next().unwrap_or_default().to_string();
        Meeting {
            id: format!("synthetic-{calendar_id}"),
            account,
            calendar: calendar_id.to_string(),
            title: "Synthetic meeting".into(),
            start: 1_000,
            end: 1_600,
            join_url: None,
        }
    }

    #[test]
    fn fresh_orbit_defaults_keep_the_lead_and_snooze_one_minute() {
        let settings = Preferences::default();

        assert_eq!(settings.default_lead_time, 120);
        assert_eq!(settings.global_snooze_duration, 60);
        assert!(!settings.launch_at_login_enabled);
        assert!(settings.show_event_titles_in_menu_bar);
        assert!(!settings.sound_enabled);
        assert!(settings.wake_grace_enabled);
        assert_eq!(settings.default_browser.browser, SYSTEM_DEFAULT_BROWSER);
        assert_eq!(settings.visibility_window.kind, VISIBILITY_TODAY);
        assert_eq!(settings.visibility_window.hours, 4);
        assert_eq!(settings.visibility_window.days, 1);
        assert!(!settings.has_explicit_calendar_selection());
        assert!(settings.provider_default_calendar_ids.is_none());
        // Before any explicit or remembered choice, every calendar is selected.
        assert!(settings.is_calendar_selected("anything"));

        let preference = settings.calendar_preference("primary");
        assert_eq!(
            preference.event_types,
            BTreeSet::from(["default".to_string()])
        );
        assert!(preference.rsvp_statuses.contains("needsAction"));
        assert_eq!(preference.busy_states, BTreeSet::from(["busy".to_string()]));
    }

    #[test]
    fn timing_values_clamp_to_bounds_and_round_to_thirty_seconds() {
        let settings = Preferences {
            default_lead_time: 17,
            global_snooze_duration: 77,
            visibility_window: VisibilityWindow {
                hours: 99,
                days: 99,
                ..VisibilityWindow::default()
            },
            ..Preferences::default()
        };

        let normalized = settings.normalized();

        assert_eq!(normalized.default_lead_time, 30);
        assert_eq!(normalized.global_snooze_duration, 90);
        assert_eq!(normalized.visibility_window.hours, 12);
        assert_eq!(normalized.visibility_window.days, 7);
        assert_eq!(Preferences::normalized_lead_time(45), 60);
        assert_eq!(Preferences::normalized_lead_time(905), 900);
        assert_eq!(Preferences::normalized_snooze_duration(15), 30);
        assert_eq!(Preferences::normalized_snooze_duration(10_000), 900);
        assert_eq!(Preferences::normalized_snooze_duration(100), 90);

        let mut zero = Preferences::default();
        zero.visibility_window.hours = 0;
        zero.visibility_window.days = 0;
        let normalized = zero.normalized();
        assert_eq!(normalized.visibility_window.hours, 1);
        assert_eq!(normalized.visibility_window.days, 1);
    }

    #[test]
    fn system_default_browser_cannot_keep_a_profile() {
        let decoded = decode(
            "{\"default_browser\":{\"browser\":\"systemDefault\",\"profile_id\":\"Profile 1\"}}",
        );

        assert_eq!(decoded.normalized().default_browser.profile_id, None);

        let chrome =
            decode("{\"default_browser\":{\"browser\":\"chrome\",\"profile_id\":\"Profile 1\"}}");
        assert_eq!(
            chrome.normalized().default_browser.profile_id.as_deref(),
            Some("Profile 1")
        );
        assert!(chrome.default_browser.supports_profile_selection());
    }

    #[test]
    fn aliases_are_trimmed_and_blank_entries_dropped() {
        let decoded = decode(
            "{\"account_nicknames\":{\" a \":\" Work \",\"\":\"x\",\"b\":\"  \"},\
              \"calendar_aliases\":{\"c\":\" Team \"}}",
        );

        let normalized = decoded.normalized();

        assert_eq!(
            normalized.account_nicknames,
            BTreeMap::from([("a".to_string(), "Work".to_string())])
        );
        assert_eq!(normalized.account_nickname("a"), Some("Work"));
        assert_eq!(normalized.account_nickname("b"), None);
        assert_eq!(normalized.calendar_alias("c"), Some("Team"));
        assert_eq!(normalized.calendar_alias("missing"), None);
    }

    #[test]
    fn older_payloads_keep_new_defaults_and_ignore_removed_keys() {
        let decoded = decode(
            "{\"default_lead_time\":180,\"google_oauth_client_id\":\"legacy-client\",\
              \"googleOAuthRedirectURI\":\"http://127.0.0.1:9004/oauth2redirect\",\
              \"selected_calendar_ids\":[\"primary\"]}",
        );

        assert_eq!(decoded.default_lead_time, 180);
        assert_eq!(decoded.google_oauth_client_id, "legacy-client");
        assert_eq!(
            decoded.selected_calendar_ids(),
            &BTreeSet::from(["primary".to_string()])
        );
        assert!(decoded.has_explicit_calendar_selection());
        assert!(decoded.disabled_google_account_ids.is_empty());
        assert!(decoded.account_nicknames.is_empty());
        assert_eq!(decoded.default_browser, BrowserSelection::system_default());
        assert_eq!(decoded.visibility_window, VisibilityWindow::default());
    }

    #[test]
    fn legacy_menu_days_migrate_only_without_a_canonical_window() {
        let migrated = decode("{\"visibleWindowDays\":6}").normalized();
        assert_eq!(migrated.visibility_window.days, 6);

        let canonical = decode(
            "{\"visibility_window\":{\"kind\":\"nextDays\",\"hours\":4,\"days\":3},\
              \"visibleWindowDays\":7}",
        )
        .normalized();
        let encoded = serde_json::to_value(&canonical).expect("encode");
        assert_eq!(canonical.visibility_window.days, 3);
        assert!(encoded.get("visibleWindowDays").is_none());
        assert!(encoded.get("visible_window_days").is_none());
    }

    #[test]
    fn explicit_none_survives_a_round_trip() {
        let calendars = [calendar("a", "primary"), calendar("b", "secondary")];
        let decoded =
            decode("{\"has_explicit_calendar_selection\":true,\"selected_calendar_ids\":[]}");
        let reloaded = round_trip(&decoded);

        for settings in [decoded, reloaded] {
            assert!(settings.has_explicit_calendar_selection());
            assert!(settings.selected_calendar_ids().is_empty());
            for calendar_id in &calendars {
                assert!(!settings.is_calendar_selected(calendar_id));
                assert!(!settings.protects(&meeting(calendar_id)));
            }
            assert!(!settings.is_calendar_selected("synthetic-undiscovered"));
        }
    }

    #[test]
    fn removing_the_last_selected_calendar_keeps_an_explicit_empty_selection() {
        let primary = calendar("a", "primary");
        let secondary = calendar("b", "secondary");
        let mut settings = Preferences::default();
        settings.select_calendars([primary.clone(), secondary.clone()]);

        settings.set_calendar_selected(false, &primary, &BTreeSet::new());
        assert!(settings.protects(&meeting(&secondary)));
        settings.set_calendar_selected(false, &secondary, &BTreeSet::new());

        for current in [settings.clone(), round_trip(&settings)] {
            assert!(current.has_explicit_calendar_selection());
            assert!(current.selected_calendar_ids().is_empty());
            for calendar_id in [&primary, &secondary] {
                assert!(!current.is_calendar_selected(calendar_id));
                assert!(!current.protects(&meeting(calendar_id)));
            }
        }
    }

    #[test]
    fn legacy_empty_selection_follows_provider_defaults() {
        let primary = calendar("a", "primary");
        let hidden = calendar("a", "hidden");
        let discovered = calendar("b", "discovered");

        for payload in ["{}", "{\"selected_calendar_ids\":[]}"] {
            let decoded = decode(payload);
            let reloaded = round_trip(&decoded);
            for settings in [decoded, reloaded] {
                assert!(!settings.has_explicit_calendar_selection());
                assert!(settings.protects(&meeting(&primary)));
                assert!(settings.protects(&meeting(&hidden)));
                assert!(settings.protects(&meeting(&discovered)));
            }
        }

        let remembered = decode(
            "{\"has_explicit_calendar_selection\":false,\"selected_calendar_ids\":[],\
              \"provider_default_calendar_ids\":[\"a::primary\"]}",
        );
        for settings in [remembered.clone(), round_trip(&remembered)] {
            assert!(settings.protects(&meeting(&primary)));
            assert!(!settings.protects(&meeting(&hidden)));
            assert!(!settings.is_calendar_selected("synthetic-undiscovered"));
        }

        let none_visible = decode(
            "{\"has_explicit_calendar_selection\":false,\"provider_default_calendar_ids\":[]}",
        );
        assert!(!none_visible.protects(&meeting(&primary)));
        assert!(!none_visible.protects(&meeting(&discovered)));
    }

    #[test]
    fn explicit_selection_overrides_provider_visibility_but_not_account_disabling() {
        let hidden = calendar("a", "hidden");
        let selected_by_provider = calendar("a", "primary");
        let mut settings = decode("{\"selected_calendar_ids\":[\"a::hidden\"]}");

        for current in [settings.clone(), round_trip(&settings)] {
            assert!(current.protects(&meeting(&hidden)));
            assert!(!current.protects(&meeting(&selected_by_provider)));
        }

        settings.disabled_google_account_ids.insert("a".to_string());

        assert!(!settings.protects(&meeting(&hidden)));
        assert!(!settings.protects(&meeting(&selected_by_provider)));
        assert_eq!(settings.selected_calendar_ids(), &BTreeSet::from([hidden]));
    }

    #[test]
    fn explicit_subset_survives_discovery_and_account_toggle() {
        let primary = calendar("a", "primary");
        let secondary = calendar("b", "secondary");
        let discovered = calendar("b", "discovered");
        let mut settings = Preferences::default();
        settings.select_calendars([primary.clone(), secondary.clone()]);

        assert!(settings.protects(&meeting(&primary)));
        assert!(settings.protects(&meeting(&secondary)));
        assert!(!settings.protects(&meeting(&discovered)));

        settings.disabled_google_account_ids.insert("b".to_string());
        settings = round_trip(&settings);
        assert!(settings.protects(&meeting(&primary)));
        assert!(!settings.protects(&meeting(&secondary)));
        assert_eq!(
            settings.selected_calendar_ids(),
            &BTreeSet::from([primary.clone(), secondary.clone()])
        );

        settings.disabled_google_account_ids.remove("b");
        settings = round_trip(&settings);
        assert!(settings.protects(&meeting(&primary)));
        assert!(settings.protects(&meeting(&secondary)));
        assert!(!settings.protects(&meeting(&discovered)));
    }

    #[test]
    fn the_first_checkbox_edit_preserves_other_provider_visible_calendars() {
        let primary = calendar("a", "primary");
        let disabled = calendar("b", "secondary");
        let hidden = calendar("a", "hidden");
        let provider_visible = BTreeSet::from([primary.clone(), disabled.clone()]);
        let mut settings = Preferences::default();
        settings.disabled_google_account_ids.insert("b".to_string());
        assert!(!provider_visible.contains(&hidden));

        settings.set_calendar_selected(false, &primary, &provider_visible);
        settings = round_trip(&settings);

        assert!(settings.has_explicit_calendar_selection());
        assert_eq!(
            settings.selected_calendar_ids(),
            &BTreeSet::from([disabled.clone()])
        );
        assert!(!settings.protects(&meeting(&primary)));
        assert!(!settings.protects(&meeting(&disabled)));

        settings.disabled_google_account_ids.remove("b");
        assert!(settings.protects(&meeting(&disabled)));

        settings.set_calendar_selected(false, &disabled, &provider_visible);
        settings.set_calendar_selected(true, &hidden, &provider_visible);
        assert_eq!(settings.selected_calendar_ids(), &BTreeSet::from([hidden]));
    }

    #[test]
    fn a_missing_settings_file_persists_the_first_update_and_survives_restart() {
        let directory = TempDir::new("first-save");
        let path = directory.join("settings.json");
        assert!(!path.exists());

        let mut store = PreferencesStore::new(&path);
        assert_eq!(store.snapshot(), &Preferences::default());
        assert_eq!(store.persistence_failure(), None);

        store.update(|settings| settings.default_lead_time = 180);
        store.update(|settings| {
            settings
                .record_provider_default_calendar_ids(BTreeSet::from(["a::primary".to_string()]))
        });

        assert_eq!(store.persistence_failure(), None);
        let restarted = PreferencesStore::new(&path);
        assert_eq!(restarted.snapshot(), store.snapshot());
        assert_eq!(restarted.snapshot().default_lead_time, 180);
        assert_eq!(
            restarted.snapshot().provider_default_calendar_ids,
            Some(BTreeSet::from(["a::primary".to_string()]))
        );
        assert!(!restarted.is_recovery_pending());
    }

    #[test]
    fn an_unreadable_settings_file_is_never_replaced_by_an_update() {
        let directory = TempDir::new("corrupt-settings");
        let path = directory.join("settings.json");
        let corrupt = b"{\"default_lead_time\":";
        fs::write(&path, corrupt).expect("seed corrupt file");

        let mut store = PreferencesStore::new(&path);

        assert_eq!(store.snapshot(), &Preferences::default());
        assert_eq!(store.persistence_failure(), Some(StorageError::InvalidData));
        assert!(store.is_recovery_pending());

        store.update(|settings| settings.default_lead_time = 180);
        store.update(|settings| {
            settings
                .record_provider_default_calendar_ids(BTreeSet::from(["a::primary".to_string()]))
        });

        assert_eq!(store.snapshot().default_lead_time, 180);
        assert_eq!(fs::read(&path).expect("bytes"), corrupt);
        assert!(!store.retry_persistence());
        assert_eq!(store.persistence_failure(), Some(StorageError::InvalidData));
        assert_eq!(fs::read(&path).expect("bytes"), corrupt);
    }

    #[cfg(unix)]
    #[test]
    fn a_permission_denied_settings_file_is_never_replaced() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TempDir::new("denied-read");
        let path = directory.join("settings.json");
        let original = b"{\"default_lead_time\":180}".to_vec();
        fs::write(&path, &original).expect("seed");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("deny reads");
        if fs::read(&path).is_ok() {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("restore");
            return; // Privileges that ignore file modes make this probe meaningless.
        }

        let mut store = PreferencesStore::new(&path);
        assert_eq!(store.persistence_failure(), Some(StorageError::ReadFailed));
        store.update(|settings| settings.default_lead_time = 300);
        assert!(store.is_recovery_pending());
        assert_eq!(store.snapshot().default_lead_time, 300);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("restore");
        assert_eq!(fs::read(&path).expect("bytes"), original);
        assert!(store.retry_persistence());
        assert_eq!(
            PreferencesStore::new(&path).snapshot().default_lead_time,
            300
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_settings_write_keeps_the_previous_file_and_retries() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TempDir::new("read-only-directory");
        let path = directory.join("settings.json");
        let original = b"{\"default_lead_time\":120}".to_vec();
        fs::write(&path, &original).expect("seed");
        let mut store = PreferencesStore::new(&path);

        fs::set_permissions(&directory.path, fs::Permissions::from_mode(0o500))
            .expect("deny writes");
        let probe = directory.join("probe");
        if fs::write(&probe, b"probe").is_ok() {
            let _ = fs::remove_file(&probe);
            fs::set_permissions(&directory.path, fs::Permissions::from_mode(0o700))
                .expect("restore");
            return; // Privileges that ignore directory modes make this probe meaningless.
        }

        store.update(|settings| settings.default_lead_time = 300);

        assert_eq!(store.persistence_failure(), Some(StorageError::WriteFailed));
        assert_eq!(store.snapshot().default_lead_time, 300);
        assert_eq!(fs::read(&path).expect("bytes"), original);

        fs::set_permissions(&directory.path, fs::Permissions::from_mode(0o700)).expect("restore");
        assert!(store.retry_persistence());
        assert_eq!(store.persistence_failure(), None);
        assert_eq!(
            PreferencesStore::new(&path).snapshot().default_lead_time,
            300
        );
    }

    #[test]
    fn retry_merges_local_edits_into_a_repaired_file() {
        let directory = TempDir::new("repaired");
        let path = directory.join("settings.json");
        fs::write(&path, b"{\"default_lead_time\":").expect("seed corrupt file");
        let mut store = PreferencesStore::new(&path);
        store.update(|settings| settings.default_lead_time = 180);
        store.update(|settings| {
            settings
                .account_nicknames
                .insert("a".to_string(), "Work".to_string());
        });

        let repaired = serde_json::to_vec(&Preferences {
            default_lead_time: 300,
            account_nicknames: BTreeMap::from([("b".to_string(), "Side".to_string())]),
            ..Preferences::default()
        })
        .expect("encode repair");
        fs::write(&path, &repaired).expect("repair file");

        assert!(store.retry_persistence());
        assert!(!store.is_recovery_pending());
        assert_eq!(store.persistence_failure(), None);
        assert_eq!(store.snapshot().default_lead_time, 180);
        assert_eq!(store.snapshot().account_nickname("a"), Some("Work"));
        assert_eq!(store.snapshot().account_nickname("b"), Some("Side"));

        let reloaded = PreferencesStore::new(&path);
        assert_eq!(reloaded.snapshot(), store.snapshot());
    }

    #[test]
    fn an_explicit_empty_selection_stays_empty_through_the_store() {
        let directory = TempDir::new("explicit-none");
        let path = directory.join("settings.json");
        fs::write(
            &path,
            b"{\"has_explicit_calendar_selection\":true,\"selected_calendar_ids\":[]}",
        )
        .expect("seed");
        let mut store = PreferencesStore::new(&path);

        store.update(|settings| settings.default_lead_time = 180);
        store.update(|settings| {
            settings
                .record_provider_default_calendar_ids(BTreeSet::from(["a::primary".to_string()]))
        });

        let restarted = PreferencesStore::new(&path);
        for settings in [store.snapshot().clone(), restarted.snapshot().clone()] {
            assert!(settings.has_explicit_calendar_selection());
            assert!(settings.selected_calendar_ids().is_empty());
            assert!(!settings.protects(&meeting("a::primary")));
        }
    }

    #[test]
    fn loading_normalizes_in_memory_without_rewriting_the_file() {
        let directory = TempDir::new("normalize-on-read");
        let path = directory.join("settings.json");
        fs::write(&path, b"{\"default_lead_time\":1000,\"visibility_window\":{\"kind\":\"today\",\"hours\":0,\"days\":99}}")
            .expect("seed");
        let original = fs::read(&path).expect("bytes");

        let store = PreferencesStore::new(&path);

        assert_eq!(store.snapshot().default_lead_time, 900);
        assert_eq!(store.snapshot().visibility_window.hours, 1);
        assert_eq!(store.snapshot().visibility_window.days, 7);
        assert_eq!(store.persistence_failure(), None);
        assert_eq!(fs::read(&path).expect("bytes"), original);
    }

    #[test]
    fn restore_defaults_is_the_deliberate_way_past_a_corrupt_file() {
        let directory = TempDir::new("restore");
        let path = directory.join("settings.json");
        fs::write(&path, b"not settings at all").expect("seed corrupt file");
        let mut store = PreferencesStore::new(&path);
        store.update(|settings| settings.default_lead_time = 180);

        store.restore_defaults();

        assert_eq!(store.snapshot(), &Preferences::default());
        assert_eq!(store.persistence_failure(), None);
        assert!(!store.is_recovery_pending());
        let restarted = PreferencesStore::new(&path);
        assert_eq!(restarted.snapshot(), &Preferences::default());
    }

    #[test]
    fn rules_round_trip_verbatim_until_the_rule_engine_owns_their_shape() {
        let payload = "{\"rules\":[{\"synthetic\":true,\"lead_time\":300}]}";
        let decoded = decode(payload);

        assert_eq!(decoded.rules.len(), 1);
        assert_eq!(round_trip(&decoded).rules, decoded.rules);
    }
}
