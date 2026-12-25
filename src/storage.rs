//! Local persistence under the Rune bundle's own Application Support namespace.
//!
//! Ownership: storage owns this file and `src/storage/`.
//!
//! # What is stored
//!
//! Three files in `~/Library/Application Support/com.skeptomenos.meetingshield.rune`:
//!
//! - `settings.json`: the settings snapshot, the ordered Google desktop client list with its
//!   explicit account bindings, and the account and calendar catalogues.
//! - `reminders.json`: the engine scheduler's durable state and the shell's explicit
//!   re-arm list.
//! - `event-cache.json`: the engine's [`shield_engine::sync::SyncCache`]. It is the one
//!   owner of per-account fetch times and coverage. The production coordinator writes it
//!   through [`Store::cache_path`]; storage only reads it.
//!
//! # Freshness and coverage
//!
//! A save that is not a successful calendar fetch never writes the cache. [`save`] writes
//! settings and reminders only, so a preference edit, an offline period or a reminder
//! change cannot make an old cache look fresh or claim an account or calendar that was
//! never fetched. Restoring goes through [`shield_engine::sync::cache::fallback`], which
//! refuses a snapshot whose coverage window has expired, whose selected calendars were
//! never covered, or whose account was never fetched.
//!
//! Every write goes through [`shield_engine::storage::write_json_atomic`]: the payload is
//! encoded first, written to a private temporary file in the target's directory, synced
//! and renamed over the target. A reader sees the previous payload or the new one, never
//! a partial write.
//!
//! # What is never stored
//!
//! No credential: no OAuth token, refresh token, access token, client secret, password or
//! key. `google_client_id` is the public OAuth client identifier the settings surface
//! edits, not a credential. The same holds for every entry of the ordered client list and
//! for each account's client binding: public identifiers and ownership only, never a secret
//! or the contents of a desktop client JSON file.
//!
//! # Client inventory and migration
//!
//! A file written before multiple clients existed carries one public client id and no
//! per-account bindings. [`Store::load`] migrates exactly that shape: the saved id becomes
//! the one client, and every saved account keeps the owner it already had. The same file
//! with no saved id is an unconfigured legacy fixture: its accounts are kept and stay
//! unowned, and adding a client later never binds them. Once an inventory is settled the
//! file says so, so an intentionally empty list is not read as a pending migration.
//!
//! An inventory this app cannot vouch for fails closed. A blank or repeated client id
//! rejects the whole list, because two rows with one id would share one credential
//! namespace. A binding to an unknown account or client, or a second owner claimed for one
//! account, leaves that account unbound. The accounts, calendars, aliases and cache are
//! still restored, and nothing is written back by a load. The saved original owner is kept
//! even when its own client row is gone: it reserves a credential namespace, it binds
//! nothing.
//!
//! The inventory is additive, so [`FORMAT_VERSION`] stays at 1: a file written without it
//! decodes as the single-client era, and an older build ignores the fields it does not know.
//!
//! # Failure rules
//!
//! - A missing file is normal; the in-memory defaults stay.
//! - A settings or reminders file that exists but does not decode is reported as an error
//!   and left untouched, so a later save cannot silently erase what the user had.
//! - A cache file that does not decode is ignored: the engine's cache is disposable and a
//!   refresh replaces it.
//! - Nothing is restored from a snapshot the engine will not vouch for.
//!
//! # Isolation
//!
//! [`load`] and [`save`] use the system root. Tests and headless tooling use
//! [`Store::new`] with an explicit temporary root and never touch the host.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use shield_engine::Scheduler;
use shield_engine::storage::{StorageError, read_json, write_json_atomic};
use shield_engine::sync::{self, SyncCache};

use crate::state::{
    Account, BrowserKind, BrowserProfile, BrowserSelection, Busy, Calendar, CalendarAccess,
    CalendarOptions, EventType, Rsvp, Settings, State, VisibilityKind, VisibilityWindow,
};

/// The bundle namespace this app owns inside Application Support.
pub const NAMESPACE: &str = "com.skeptomenos.meetingshield.rune";
/// Settings, account and calendar snapshot.
pub const SETTINGS_FILE: &str = "settings.json";
/// Engine reminder state plus the explicit re-arm list.
pub const REMINDERS_FILE: &str = "reminders.json";
/// The engine's refresh cache file. Written by the production coordinator.
pub const CACHE_FILE: &str = "event-cache.json";
/// Payload format version. A file from a newer format is refused, not guessed at.
pub const FORMAT_VERSION: u32 = 1;

/// The directory the app owns on this host.
///
/// macOS keeps application state under `~/Library/Application Support`. The path is
/// computed only; nothing is created or read.
pub fn root() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| "no home directory in the environment".to_string())?;
    Ok(PathBuf::from(home)
        .join("Library")
        .join("Application Support")
        .join(NAMESPACE))
}

/// The store rooted at the system Application Support directory.
pub fn store() -> Result<Store, String> {
    Ok(Store::new(root()?))
}

/// Restores settings, the catalogue, the cache and reminder state into `state`.
///
/// A missing file leaves that part of the state as it was. Any error is reported and
/// marks [`crate::state::Warnings::persistence`], so the surfaces can say so without
/// inventing a reason.
pub fn load(state: &mut State) -> Result<(), String> {
    let result = store().and_then(|store| store.load(state));
    if result.is_err() {
        state.warnings.persistence = true;
    }
    result
}

/// Writes settings, the catalogue, reminder state and the cache.
pub fn save(state: &State) -> Result<(), String> {
    store()?.save(state)
}

/// A store bound to one root directory.
///
/// The root is explicit so tests and headless tooling can use a throwaway directory.
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Binds the store to `root`. Nothing is read or written yet.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The bound root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The settings file path.
    pub fn settings_path(&self) -> PathBuf {
        self.root.join(SETTINGS_FILE)
    }

    /// The reminders file path.
    pub fn reminders_path(&self) -> PathBuf {
        self.root.join(REMINDERS_FILE)
    }

    /// The engine cache file. The production coordinator saves its [`SyncCache`] here and
    /// storage only reads it, so this is the one cache in the app.
    pub fn cache_path(&self) -> PathBuf {
        self.root.join(CACHE_FILE)
    }

    /// Reads every file that exists and applies it to `state`.
    ///
    /// Settings and the catalogue come first, then the cache (its filter is built from
    /// the restored settings), then reminder state. The derived view is rebuilt at the
    /// end so the agenda, alert list and next meeting match the restored data.
    ///
    /// The Google client inventory is resolved against the saved accounts before the cache
    /// is read, and its runtime rows are rebuilt from the result. A load never writes: an
    /// inventory it had to reject stays on disk until the next save.
    pub fn load(&self, state: &mut State) -> Result<(), String> {
        if let Some(file) = self.read_settings()? {
            let accounts: Vec<Account> = file
                .accounts
                .into_iter()
                .map(AccountRecord::into_account)
                .collect();
            state.settings = file.settings.into_settings(&accounts);
            state.accounts = accounts;
            state.calendars = file
                .calendars
                .into_iter()
                .map(CalendarRecord::into_calendar)
                .collect();
            // Rows come from the restored inventory, so a restart cannot render a saved
            // client without its row. A restored client is not ready: only a finished
            // recovery may start a sign-in.
            state.sync_google_clients();
        }
        self.load_cache(state);
        if let Some(file) = self.read_reminders()?
            && let Some(scheduler) = file.scheduler
        {
            state.engine.restore_scheduler(scheduler);
        }
        state.refresh();
        Ok(())
    }

    /// Writes settings and reminder state.
    ///
    /// The cache is not written here. Only a successful calendar fetch may replace it,
    /// and the production coordinator owns that write through [`Store::cache_path`], so
    /// a preference edit, an offline period or a reminder change cannot invent freshness
    /// or coverage.
    pub fn save(&self, state: &State) -> Result<(), String> {
        let settings = SettingsFile {
            version: FORMAT_VERSION,
            settings: SettingsRecord::from(&state.settings),
            accounts: state.accounts.iter().map(AccountRecord::from).collect(),
            calendars: state.calendars.iter().map(CalendarRecord::from).collect(),
        };
        write_json_atomic(&self.settings_path(), &settings)
            .map_err(|error| failure(&self.settings_path(), error))?;

        let reminders = RemindersFile {
            version: FORMAT_VERSION,
            scheduler: Some(state.engine.scheduler().clone()),
        };
        write_json_atomic(&self.reminders_path(), &reminders)
            .map_err(|error| failure(&self.reminders_path(), error))
    }

    fn read_settings(&self) -> Result<Option<SettingsFile>, String> {
        let path = self.settings_path();
        let file: Option<SettingsFile> = read_json(&path).map_err(|error| failure(&path, error))?;
        if let Some(file) = &file
            && file.version > FORMAT_VERSION
        {
            return Err(format!(
                "{}: format version {} is newer than {}",
                path.display(),
                file.version,
                FORMAT_VERSION
            ));
        }
        Ok(file)
    }

    fn read_reminders(&self) -> Result<Option<RemindersFile>, String> {
        let path = self.reminders_path();
        let file: Option<RemindersFile> =
            read_json(&path).map_err(|error| failure(&path, error))?;
        if let Some(file) = &file
            && file.version > FORMAT_VERSION
        {
            return Err(format!(
                "{}: format version {} is newer than {}",
                path.display(),
                file.version,
                FORMAT_VERSION
            ));
        }
        Ok(file)
    }

    /// Restores the cached events the engine's sync cache may still back.
    ///
    /// The cache is the engine's one source of freshness and coverage. Storage reads it
    /// and asks [`shield_engine::sync::cache::fallback`] per account, which refuses a
    /// snapshot whose window expired, whose selected calendars were never covered, or
    /// whose account was never fetched. A cache that does not decode is ignored. When no
    /// snapshot is usable, the in-memory events are left as they were.
    fn load_cache(&self, state: &mut State) {
        let Ok(cache) = SyncCache::load(&self.cache_path()) else {
            return;
        };
        let preferences = state.engine.preferences(state);
        let now = state.now.timestamp();
        let Some(window) = sync::timing::protective_window(now, &preferences.visibility_window)
        else {
            return;
        };
        let mut restored = Vec::new();
        let mut usable = false;
        for account in &state.accounts {
            if !account.enabled {
                continue;
            }
            let Some(snapshot) = cache.get(&account.id) else {
                continue;
            };
            let Some(backed) =
                sync::cache::fallback(snapshot, &account.id, &preferences, window, now)
            else {
                continue;
            };
            usable = true;
            // One conversion from a cached engine occurrence to a view event, shared
            // with the live refresh path so the two can never disagree.
            restored.extend(
                backed
                    .events
                    .iter()
                    .map(|event| crate::production::sync::view_event(event, true)),
            );
        }
        if !usable {
            return;
        }
        restored.sort_by(|first, second| {
            first
                .start
                .cmp(&second.start)
                .then_with(|| first.title.to_lowercase().cmp(&second.title.to_lowercase()))
                .then_with(|| first.id.cmp(&second.id))
        });
        state.events = restored;
    }
}

/// One path-scoped error line. Paths only: never a title, link or address.
fn failure(path: &Path, error: StorageError) -> String {
    format!("{}: {error}", path.display())
}

fn format_version() -> u32 {
    FORMAT_VERSION
}

// ---- Stored shapes -------------------------------------------------------
//
// Each record mirrors the view type field by field. A new view field forces a change
// here, so a state change cannot be persisted silently wrong.

/// `settings.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SettingsFile {
    #[serde(default = "format_version")]
    version: u32,
    settings: SettingsRecord,
    #[serde(default)]
    accounts: Vec<AccountRecord>,
    #[serde(default)]
    calendars: Vec<CalendarRecord>,
}

/// `reminders.json`.
///
/// The engine's scheduler is the only record. The old shell-level re-arm list is gone:
/// an acknowledgement is a confirmed engine fact, and clearing it is the only re-arm.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct RemindersFile {
    version: u32,
    scheduler: Option<Scheduler>,
}

impl Default for RemindersFile {
    fn default() -> Self {
        Self {
            version: FORMAT_VERSION,
            scheduler: None,
        }
    }
}

/// The persisted [`Settings`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct SettingsRecord {
    default_lead: i64,
    default_snooze: i64,
    visibility_kind: VisibilityKindRecord,
    visibility_hours: i32,
    visibility_days: i32,
    show_event_titles: bool,
    sound_enabled: bool,
    urgent_repeat_sound: bool,
    sound_pulse: bool,
    sound_repeat_seconds: Option<u32>,
    ask_on_browser_failure: bool,
    presentation_default: bool,
    launch_at_login: bool,
    wake_grace: bool,
    browser: BrowserKindRecord,
    browser_profile: Option<String>,
    profiles: Vec<ProfileRecord>,
    /// The single public client id the settings surface shows, kept for compatibility.
    google_client_id: String,
    /// Every public desktop client, in the order the person saved them.
    google_client_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_secret_deletions: Vec<String>,
    /// Explicit account → client bindings. One account has one owner.
    google_account_clients: Vec<(String, String)>,
    /// The original unscoped store owner, when this inventory came from the single-client era.
    legacy_google_client: Option<String>,
    /// True once the saved inventory is settled. A pre-multi-client file decodes as false.
    google_clients_migrated: bool,
    has_client_configuration: bool,
    account_nicknames: Vec<(String, String)>,
    calendar_aliases: Vec<(String, String)>,
}

impl Default for SettingsRecord {
    fn default() -> Self {
        Self::from(&Settings::default())
    }
}

/// The persisted [`Account`].
#[derive(Clone, Debug, Serialize, Deserialize)]
struct AccountRecord {
    id: String,
    display_name: String,
    email: String,
    enabled: bool,
}

/// The persisted [`BrowserProfile`].
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ProfileRecord {
    id: String,
    display_name: String,
    browser: BrowserKindRecord,
}

/// The persisted [`Calendar`], with the options flattened.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CalendarRecord {
    id: String,
    account_id: String,
    display_name: String,
    primary: bool,
    selected: bool,
    alert_enabled: bool,
    lead_override: Option<i64>,
    color: Option<String>,
    access: CalendarAccessRecord,
    event_types: Vec<EventTypeRecord>,
    rsvp: Vec<RsvpRecord>,
    busy: Vec<BusyRecord>,
    include_all_day: bool,
}

/// [`VisibilityKind`] on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum VisibilityKindRecord {
    NextMeetingOnly,
    NextHours,
    Today,
    NextDays,
}

/// [`BrowserKind`] on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BrowserKindRecord {
    SystemDefault,
    Safari,
    Chrome,
    Arc,
    Chromium,
}

/// [`CalendarAccess`] on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CalendarAccessRecord {
    Full,
    Limited,
    None,
}

/// [`EventType`] on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EventTypeRecord {
    Default,
    FocusTime,
    OutOfOffice,
    WorkingLocation,
    Birthday,
    FromGmail,
    Unknown,
}

/// [`Rsvp`] on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RsvpRecord {
    Accepted,
    Tentative,
    NeedsAction,
    Declined,
    Unknown,
}

/// [`Busy`] on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BusyRecord {
    Busy,
    Free,
    Unknown,
}

// ---- View <-> stored conversions -----------------------------------------

impl From<&Settings> for SettingsRecord {
    fn from(settings: &Settings) -> Self {
        Self {
            default_lead: settings.default_lead,
            default_snooze: settings.default_snooze,
            visibility_kind: settings.visibility.kind.into(),
            visibility_hours: settings.visibility.hours,
            visibility_days: settings.visibility.days,
            show_event_titles: settings.show_event_titles,
            sound_enabled: settings.sound_enabled,
            urgent_repeat_sound: settings.urgent_repeat_sound,
            sound_pulse: settings.sound_pulse,
            sound_repeat_seconds: settings.sound_repeat_seconds,
            ask_on_browser_failure: settings.ask_on_browser_failure,
            presentation_default: settings.presentation_default,
            launch_at_login: settings.launch_at_login,
            wake_grace: settings.wake_grace,
            browser: settings.browser.browser.into(),
            browser_profile: settings.browser.profile.clone(),
            profiles: settings.profiles.iter().map(ProfileRecord::from).collect(),
            google_client_id: settings.google_client_id.clone(),
            google_client_ids: settings.google_client_ids.clone(),
            pending_secret_deletions: settings
                .pending_secret_deletions
                .iter()
                .chain(&settings.staged_secret_imports)
                .cloned()
                .collect(),
            google_account_clients: settings.google_account_clients.clone(),
            legacy_google_client: settings.legacy_google_client.clone(),
            google_clients_migrated: settings.google_clients_migrated,
            has_client_configuration: settings.has_client_configuration,
            account_nicknames: settings.account_nicknames.clone(),
            calendar_aliases: settings.calendar_aliases.clone(),
        }
    }
}

impl SettingsRecord {
    /// The restored settings, with the Google client inventory resolved against the saved
    /// accounts.
    ///
    /// The inventory is settled by this call: a pre-multi-client file is migrated once, and
    /// every later restart reads the explicit list instead of re-deriving it.
    fn into_settings(self, accounts: &[Account]) -> Settings {
        let clients = resolve_clients(
            self.google_client_ids,
            self.google_account_clients,
            self.legacy_google_client,
            self.google_clients_migrated,
            &self.google_client_id,
            accounts,
        );
        Settings {
            default_lead: self.default_lead,
            default_snooze: self.default_snooze,
            visibility: VisibilityWindow {
                kind: self.visibility_kind.into(),
                hours: self.visibility_hours,
                days: self.visibility_days,
            },
            show_event_titles: self.show_event_titles,
            sound_enabled: self.sound_enabled,
            urgent_repeat_sound: self.urgent_repeat_sound,
            sound_pulse: self.sound_pulse,
            sound_repeat_seconds: self.sound_repeat_seconds.filter(|v| matches!(v, 15 | 30)),
            ask_on_browser_failure: self.ask_on_browser_failure,
            presentation_default: self.presentation_default,
            launch_at_login: self.launch_at_login,
            wake_grace: self.wake_grace,
            browser: BrowserSelection {
                browser: self.browser.into(),
                profile: self.browser_profile,
            },
            profiles: self
                .profiles
                .into_iter()
                .map(ProfileRecord::into_profile)
                .collect(),
            google_client_id: self.google_client_id.trim().to_string(),
            google_client_ids: clients.ids,
            pending_secret_deletions: self.pending_secret_deletions,
            staged_secret_imports: Vec::new(),
            google_account_clients: clients.bindings,
            legacy_google_client: clients.legacy,
            google_clients_migrated: true,
            has_client_configuration: self.has_client_configuration,
            account_nicknames: self.account_nicknames,
            calendar_aliases: self.calendar_aliases,
        }
    }
}

/// The saved Google client inventory after migration and validation.
struct ClientInventory {
    ids: Vec<String>,
    bindings: Vec<(String, String)>,
    legacy: Option<String>,
}

fn has_duplicates(values: &[String]) -> bool {
    values
        .iter()
        .enumerate()
        .any(|(index, value)| values[..index].contains(value))
}

/// Resolves the saved client list, its account bindings and the original owner.
///
/// `ids`, `bindings` and `legacy` are what the file holds; `migrated` says whether the file
/// already carries a settled inventory; `saved_single` is the compatibility client id a
/// pre-multi-client file stored; `accounts` are the accounts the same file saved.
fn resolve_clients(
    ids: Vec<String>,
    bindings: Vec<(String, String)>,
    legacy: Option<String>,
    migrated: bool,
    saved_single: &str,
    accounts: &[Account],
) -> ClientInventory {
    let saved_single = saved_single.trim();
    let mut legacy = legacy
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty());
    let mut ids: Vec<String> = ids.into_iter().map(|id| id.trim().to_string()).collect();
    // A blank or repeated id cannot name one client: two rows would share one credential
    // namespace and one identity. Reject the list rather than pick a winner. The saved
    // original owner is kept anyway: it reserves a credential namespace, it binds nothing.
    if ids.iter().any(String::is_empty) || has_duplicates(&ids) {
        return ClientInventory {
            ids: Vec::new(),
            bindings: Vec::new(),
            legacy,
        };
    }

    // A file from the single-client era names one public client and no bindings. Every
    // account it saved was scoped to that client, so the migration makes exactly that
    // binding. This is the same migration the state performs when it runs first. A file with
    // no saved id is an unconfigured legacy fixture: its accounts are kept and stay unowned,
    // now and after any later client is added.
    let mut original_owner = None;
    if !migrated && !saved_single.is_empty() {
        if !ids.iter().any(|id| id == saved_single) {
            ids.insert(0, saved_single.to_string());
        }
        if legacy.is_none() {
            legacy = Some(saved_single.to_string());
        }
        original_owner = Some(saved_single.to_string());
    }

    // The original owner is a guard on the original credential namespace, never a binding by
    // itself: it is kept even when its own client row is gone, so a later addition cannot
    // inherit that namespace.
    let mut bindings = verified_bindings(bindings, &ids, accounts);
    if let Some(owner) = original_owner {
        for account in accounts {
            if !bindings.iter().any(|(bound, _)| bound == &account.id) {
                bindings.push((account.id.clone(), owner.clone()));
            }
        }
    }
    ClientInventory {
        ids,
        bindings,
        legacy,
    }
}

/// The bindings the file can vouch for: one known account, one kept client, one claim each.
///
/// A repeated claim for one account is ambiguous, and both claims stay out. An unknown
/// account or a client the list does not keep is stale evidence, not a pointer.
fn verified_bindings(
    bindings: Vec<(String, String)>,
    ids: &[String],
    accounts: &[Account],
) -> Vec<(String, String)> {
    let candidates: Vec<(String, String)> = bindings
        .into_iter()
        .map(|(account, client)| (account, client.trim().to_string()))
        .filter(|(account, client)| {
            !account.trim().is_empty()
                && accounts.iter().any(|known| &known.id == account)
                && ids.iter().any(|id| id == client)
        })
        .collect();
    let mut verified = Vec::new();
    for (index, (account, client)) in candidates.iter().enumerate() {
        let claimed_again = candidates
            .iter()
            .enumerate()
            .any(|(other, (id, _))| other != index && id == account);
        if !claimed_again {
            verified.push((account.clone(), client.clone()));
        }
    }
    verified
}

impl From<&Account> for AccountRecord {
    fn from(account: &Account) -> Self {
        Self {
            id: account.id.clone(),
            display_name: account.display_name.clone(),
            email: account.email.clone(),
            enabled: account.enabled,
        }
    }
}

impl AccountRecord {
    fn into_account(self) -> Account {
        Account {
            id: self.id,
            display_name: self.display_name,
            email: self.email,
            enabled: self.enabled,
        }
    }
}

impl From<&BrowserProfile> for ProfileRecord {
    fn from(profile: &BrowserProfile) -> Self {
        Self {
            id: profile.id.clone(),
            display_name: profile.display_name.clone(),
            browser: profile.browser.into(),
        }
    }
}

impl ProfileRecord {
    fn into_profile(self) -> BrowserProfile {
        BrowserProfile {
            id: self.id,
            display_name: self.display_name,
            browser: self.browser.into(),
        }
    }
}

impl From<&Calendar> for CalendarRecord {
    fn from(calendar: &Calendar) -> Self {
        Self {
            id: calendar.id.clone(),
            account_id: calendar.account_id.clone(),
            display_name: calendar.display_name.clone(),
            primary: calendar.primary,
            selected: calendar.selected,
            alert_enabled: calendar.alert_enabled,
            lead_override: calendar.lead_override,
            color: calendar.color.clone(),
            access: calendar.access.into(),
            event_types: calendar
                .options
                .event_types
                .iter()
                .map(|kind| (*kind).into())
                .collect(),
            rsvp: calendar
                .options
                .rsvp
                .iter()
                .map(|rsvp| (*rsvp).into())
                .collect(),
            busy: calendar
                .options
                .busy
                .iter()
                .map(|busy| (*busy).into())
                .collect(),
            include_all_day: calendar.options.include_all_day,
        }
    }
}

impl CalendarRecord {
    fn into_calendar(self) -> Calendar {
        Calendar {
            id: self.id,
            account_id: self.account_id,
            display_name: self.display_name,
            primary: self.primary,
            selected: self.selected,
            alert_enabled: self.alert_enabled,
            lead_override: self.lead_override,
            color: self.color,
            access: self.access.into(),
            options: CalendarOptions {
                event_types: self.event_types.into_iter().map(Into::into).collect(),
                rsvp: self.rsvp.into_iter().map(Into::into).collect(),
                busy: self.busy.into_iter().map(Into::into).collect(),
                include_all_day: self.include_all_day,
            },
        }
    }
}

impl From<VisibilityKind> for VisibilityKindRecord {
    fn from(kind: VisibilityKind) -> Self {
        match kind {
            VisibilityKind::NextMeetingOnly => Self::NextMeetingOnly,
            VisibilityKind::NextHours => Self::NextHours,
            VisibilityKind::Today => Self::Today,
            VisibilityKind::NextDays => Self::NextDays,
        }
    }
}

impl From<VisibilityKindRecord> for VisibilityKind {
    fn from(kind: VisibilityKindRecord) -> Self {
        match kind {
            VisibilityKindRecord::NextMeetingOnly => Self::NextMeetingOnly,
            VisibilityKindRecord::NextHours => Self::NextHours,
            VisibilityKindRecord::Today => Self::Today,
            VisibilityKindRecord::NextDays => Self::NextDays,
        }
    }
}

impl From<BrowserKind> for BrowserKindRecord {
    fn from(kind: BrowserKind) -> Self {
        match kind {
            BrowserKind::SystemDefault => Self::SystemDefault,
            BrowserKind::Safari => Self::Safari,
            BrowserKind::Chrome => Self::Chrome,
            BrowserKind::Arc => Self::Arc,
            BrowserKind::Chromium => Self::Chromium,
        }
    }
}

impl From<BrowserKindRecord> for BrowserKind {
    fn from(kind: BrowserKindRecord) -> Self {
        match kind {
            BrowserKindRecord::SystemDefault => Self::SystemDefault,
            BrowserKindRecord::Safari => Self::Safari,
            BrowserKindRecord::Chrome => Self::Chrome,
            BrowserKindRecord::Arc => Self::Arc,
            BrowserKindRecord::Chromium => Self::Chromium,
        }
    }
}

impl From<CalendarAccess> for CalendarAccessRecord {
    fn from(access: CalendarAccess) -> Self {
        match access {
            CalendarAccess::Full => Self::Full,
            CalendarAccess::Limited => Self::Limited,
            CalendarAccess::None => Self::None,
        }
    }
}

impl From<CalendarAccessRecord> for CalendarAccess {
    fn from(access: CalendarAccessRecord) -> Self {
        match access {
            CalendarAccessRecord::Full => Self::Full,
            CalendarAccessRecord::Limited => Self::Limited,
            CalendarAccessRecord::None => Self::None,
        }
    }
}

impl From<EventType> for EventTypeRecord {
    fn from(kind: EventType) -> Self {
        match kind {
            EventType::Default => Self::Default,
            EventType::FocusTime => Self::FocusTime,
            EventType::OutOfOffice => Self::OutOfOffice,
            EventType::WorkingLocation => Self::WorkingLocation,
            EventType::Birthday => Self::Birthday,
            EventType::FromGmail => Self::FromGmail,
            EventType::Unknown => Self::Unknown,
        }
    }
}

impl From<EventTypeRecord> for EventType {
    fn from(kind: EventTypeRecord) -> Self {
        match kind {
            EventTypeRecord::Default => Self::Default,
            EventTypeRecord::FocusTime => Self::FocusTime,
            EventTypeRecord::OutOfOffice => Self::OutOfOffice,
            EventTypeRecord::WorkingLocation => Self::WorkingLocation,
            EventTypeRecord::Birthday => Self::Birthday,
            EventTypeRecord::FromGmail => Self::FromGmail,
            EventTypeRecord::Unknown => Self::Unknown,
        }
    }
}

impl From<Rsvp> for RsvpRecord {
    fn from(rsvp: Rsvp) -> Self {
        match rsvp {
            Rsvp::Accepted => Self::Accepted,
            Rsvp::Tentative => Self::Tentative,
            Rsvp::NeedsAction => Self::NeedsAction,
            Rsvp::Declined => Self::Declined,
            Rsvp::Unknown => Self::Unknown,
        }
    }
}

impl From<RsvpRecord> for Rsvp {
    fn from(rsvp: RsvpRecord) -> Self {
        match rsvp {
            RsvpRecord::Accepted => Self::Accepted,
            RsvpRecord::Tentative => Self::Tentative,
            RsvpRecord::NeedsAction => Self::NeedsAction,
            RsvpRecord::Declined => Self::Declined,
            RsvpRecord::Unknown => Self::Unknown,
        }
    }
}

impl From<Busy> for BusyRecord {
    fn from(busy: Busy) -> Self {
        match busy {
            Busy::Busy => Self::Busy,
            Busy::Free => Self::Free,
            Busy::Unknown => Self::Unknown,
        }
    }
}

impl From<BusyRecord> for Busy {
    fn from(busy: BusyRecord) -> Self {
        match busy {
            BusyRecord::Busy => Self::Busy,
            BusyRecord::Free => Self::Free,
            BusyRecord::Unknown => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use chrono::{Duration, Local, TimeZone};
    use shield_engine::calendar::{
        Busy as EngineBusy, EventStatus, EventType as EngineEventType, GoogleCalendarSummary,
        NormalizedEvent, Rsvp as EngineRsvp,
    };
    use shield_engine::links::{LinkKind as EngineLinkKind, LinkSource, MeetingLink as EngineLink};
    use shield_engine::sync::{Snapshot, SyncCache, Window};

    use crate::state::{Action, Effect, LinkKind, OccurrenceKey, SettingsPane};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(label: &str) -> Self {
            let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "meeting-shield-storage-{label}-{}-{counter}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("temporary root");
            Self { path }
        }

        fn store(&self) -> Store {
            Store::new(&self.path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn state() -> State {
        // Keep the five-hour personal offset inside Today on both sides of a restart.
        let morning = Local
            .with_ymd_and_hms(2026, 9, 14, 9, 0, 0)
            .single()
            .unwrap();
        crate::demo::state_at(morning)
    }

    const WORK_KNOWN: &[&str] = &["work-primary", "work-focus"];

    fn window(now: i64) -> Window {
        Window {
            start: now - 7_200,
            end: now + 86_400,
        }
    }

    fn calendar_summary(account: &str, calendar: &str) -> GoogleCalendarSummary {
        GoogleCalendarSummary {
            id: format!("{account}::{calendar}"),
            source_calendar_id: calendar.to_string(),
            account: account.to_string(),
            account_display_name: "Synthetic".to_string(),
            display_name: calendar.to_string(),
            is_primary: true,
            is_selected: true,
            color_hex: None,
            access_role: None,
        }
    }

    /// One synthetic source occurrence, with a recurrence identity and a join link.
    fn seeded_event(
        account: &str,
        calendar: &str,
        id: &str,
        start: i64,
        title: &str,
    ) -> NormalizedEvent {
        NormalizedEvent {
            id: id.to_string(),
            account: account.to_string(),
            calendar: format!("{account}::{calendar}"),
            title: title.to_string(),
            start,
            end: start + 1_800,
            time_zone: None,
            is_all_day: false,
            event_type: EngineEventType::Default,
            status: EventStatus::Confirmed,
            rsvp: EngineRsvp::Accepted,
            busy: EngineBusy::Busy,
            recurring_event_id: Some("series-synthetic".to_string()),
            ical_uid: Some("uid-synthetic@example.test".to_string()),
            original_start: Some(start - 86_400),
            meeting_room: Some("Room 4".to_string()),
            location: None,
            description: None,
            conference_links: vec![
                EngineLink::new(
                    "https://meet.google.com/abc-defg-hij",
                    EngineLinkKind::GoogleMeet,
                    LinkSource::ConferenceMetadata,
                )
                .expect("synthetic link"),
            ],
            html_link: None,
            updated_at: None,
            organizer_domain: None,
            attendee_domains: Vec::new(),
        }
    }

    fn snapshot(
        account: &str,
        known: &[&str],
        covered: &[&str],
        events: Vec<NormalizedEvent>,
        fetched_at: i64,
        window: Window,
    ) -> Snapshot {
        Snapshot {
            calendars: known
                .iter()
                .map(|calendar| calendar_summary(account, calendar))
                .collect(),
            events,
            fetched_at,
            covered: covered
                .iter()
                .map(|calendar| format!("{account}::{calendar}"))
                .collect(),
            window,
        }
    }

    /// Writes a synthetic engine cache and returns what was written.
    fn seed(store: &Store, entries: Vec<(&str, Snapshot)>) -> SyncCache {
        let mut cache = SyncCache::default();
        for (account, snapshot) in entries {
            cache.insert(account.to_string(), snapshot);
        }
        cache.save(&store.cache_path()).expect("seed the cache");
        cache
    }

    #[test]
    fn the_system_root_is_inside_the_rune_namespace() {
        let root = root().expect("a home directory");
        assert!(
            root.ends_with(
                Path::new("Library")
                    .join("Application Support")
                    .join(NAMESPACE)
            )
        );
    }

    #[test]
    fn orbit_sound_and_browser_choices_survive_restart() {
        let root = TempRoot::new("orbit-sound-browser");
        let store = root.store();
        let mut original = State::default();
        original.dispatch(Action::SetSoundPulse(true));
        original.dispatch(Action::SetSoundRepeatSeconds(Some(30)));
        original.dispatch(Action::SetAskOnBrowserFailure(false));
        store.save(&original).unwrap();
        let mut restored = State::default();
        store.load(&mut restored).unwrap();
        assert!(restored.settings.sound_enabled && restored.settings.sound_pulse);
        assert!(restored.settings.urgent_repeat_sound);
        assert_eq!(restored.settings.sound_repeat_seconds, Some(30));
        assert!(!restored.settings.ask_on_browser_failure);
    }

    #[test]
    fn fresh_snooze_and_explicit_saved_choices_are_distinct() {
        let temp = TempRoot::new("orbit-snooze");
        let store = temp.store();
        let mut fresh = State::default();
        store.load(&mut fresh).unwrap();
        assert_eq!(fresh.settings.default_snooze, 60);
        for seconds in [30, 60, 120, 900] {
            fresh.settings.default_snooze = seconds;
            store.save(&fresh).unwrap();
            let mut restored = State::default();
            store.load(&mut restored).unwrap();
            assert_eq!(restored.settings.default_snooze, seconds);
        }
    }

    #[test]
    fn a_missing_root_loads_defaults_and_writes_nothing() {
        let temp = TempRoot::new("missing");
        let store = temp.store();

        let mut state = state();
        let default_lead = state.settings.default_lead;
        store.load(&mut state).expect("a missing store loads");

        assert_eq!(state.settings.default_lead, default_lead);
        assert_eq!(fs::read_dir(&temp.path).expect("read root").count(), 0);
    }

    // ---- Cache freshness and coverage (review regression) -----------------
    //
    // One defect class, not one call site: a save that is not a successful calendar
    // fetch must not change the cache's freshness or coverage. The engine's `SyncCache`
    // is the one owner of both, and only the production coordinator writes it. Every
    // local save path ends in `storage::save`, so the class is exercised through both
    // `Persisted` paths the reducer can produce.

    #[test]
    fn a_settings_save_before_any_fetch_creates_no_cache() {
        let temp = TempRoot::new("no-cache-before-fetch");
        let store = temp.store();

        let mut original = state();
        original.settings.default_lead = 300;
        store.save(&original).expect("save settings");

        assert!(
            !store.cache_path().exists(),
            "a cache needs a successful fetch before it may exist"
        );
        assert!(store.settings_path().exists());
        assert!(store.reminders_path().exists());
    }

    #[test]
    fn both_persisted_save_paths_keep_cache_freshness_and_coverage() {
        let actions = [
            Action::SetLead(300),
            Action::SetSnooze(300),
            Action::SetShowEventTitles(false),
            Action::SetSound(true),
            Action::ConfirmDismiss,
        ];

        for action in actions {
            let temp = TempRoot::new("save-paths");
            let store = temp.store();
            let original = state();
            let now = original.now.timestamp();
            let seeded = seed(
                &store,
                vec![(
                    "acct-work",
                    snapshot(
                        "acct-work",
                        WORK_KNOWN,
                        &["work-primary"],
                        vec![seeded_event(
                            "acct-work",
                            "work-primary",
                            "one",
                            now + 600,
                            "One",
                        )],
                        now,
                        window(now),
                    ),
                )],
            );
            let bytes = fs::read(store.cache_path()).expect("cache bytes");

            let mut later = original.clone();
            later.now = original.now + Duration::seconds(30);
            if action == Action::ConfirmDismiss {
                later.dispatch(Action::RequestDismiss);
            }
            later.dispatch(action.clone());
            assert!(
                later
                    .effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::SaveSettings | Effect::SaveReminders)),
                "{action:?} must exercise a persisted save path"
            );
            store.save(&later).expect("save after the action");

            let after = SyncCache::load(&store.cache_path()).expect("cache loads");
            assert_eq!(after, seeded, "{action:?} changed the engine cache");
            assert_eq!(
                fs::read(store.cache_path()).expect("bytes"),
                bytes,
                "{action:?} rewrote the cache file"
            );
        }
    }

    #[test]
    fn an_offline_save_keeps_a_stale_cache_stale() {
        let temp = TempRoot::new("stale-save");
        let store = temp.store();
        let original = state();
        let now = original.now.timestamp();
        let seeded = seed(
            &store,
            vec![(
                "acct-work",
                snapshot(
                    "acct-work",
                    WORK_KNOWN,
                    &["work-primary"],
                    vec![seeded_event(
                        "acct-work",
                        "work-primary",
                        "one",
                        now + 600,
                        "One",
                    )],
                    now,
                    window(now),
                ),
            )],
        );

        let mut later = state();
        later.now = original.now + Duration::days(2);
        later.settings.default_lead = 300;
        store.save(&later).expect("save while offline");

        let after = SyncCache::load(&store.cache_path()).expect("cache loads");
        assert_eq!(after, seeded, "an offline save must not renew the fetch");

        let mut reloaded = state();
        reloaded.now = later.now;
        reloaded.events.clear();
        store.load(&mut reloaded).expect("load");
        assert!(
            reloaded.events.is_empty(),
            "the cache is still too old to present as current"
        );
    }

    // ---- Scoped selection, naming and browser restart class ----------------
    //
    // Two accounts can each report a calendar with the same raw id, as Studio and Privat do
    // with "Team". Every one of these facts belongs to one account's calendar or to one
    // browser profile, so a restart must restore them one by one: selection independent,
    // "all off" kept as a choice, aliases on their own scope, profile mappings intact, and a
    // confirmed removal still gone. The fixture below is that shape.

    /// Two accounts, each reporting a calendar whose raw id is `team`.
    fn shared_team() -> State {
        let mut state = state();
        for account in &mut state.accounts {
            account.display_name = match account.id.as_str() {
                crate::demo::WORK_ACCOUNT => "Studio".to_string(),
                crate::demo::PERSONAL_ACCOUNT => "Privat".to_string(),
                other => other.to_string(),
            };
        }
        for calendar in &mut state.calendars {
            if calendar.primary
                && matches!(
                    calendar.account_id.as_str(),
                    crate::demo::WORK_ACCOUNT | crate::demo::PERSONAL_ACCOUNT
                )
            {
                calendar.id = "team".to_string();
                calendar.display_name = "Team".to_string();
            }
        }
        state.calendars.retain(|calendar| calendar.id == "team");
        for event in &mut state.events {
            event.calendar_id = "team".to_string();
        }
        state.settings.calendar_aliases.clear();
        state.refresh();
        state.effects.clear();
        state
    }

    fn team_scope(account: &str) -> String {
        format!("{account}::team")
    }

    fn team_calendar<'a>(state: &'a State, account: &str) -> &'a Calendar {
        state
            .calendars
            .iter()
            .find(|calendar| calendar.account_id == account && calendar.id == "team")
            .expect("the fixture has one team calendar per account")
    }

    #[test]
    fn independent_scoped_selections_survive_a_restart() {
        let temp = TempRoot::new("scoped-selection");
        let store = temp.store();
        let studio = team_scope(crate::demo::WORK_ACCOUNT);

        let mut original = shared_team();
        assert!(
            original
                .agenda()
                .iter()
                .any(|event| event.account_id == crate::demo::WORK_ACCOUNT)
                && original
                    .agenda()
                    .iter()
                    .any(|event| event.account_id == crate::demo::PERSONAL_ACCOUNT),
            "the fixture's combined agenda carries both accounts"
        );
        let effects = original.dispatch(Action::SetCalendarSelected {
            calendar: studio.clone(),
            selected: false,
        });
        assert!(
            effects.contains(&Effect::SaveSettings),
            "a selection is a persisted preference"
        );

        store.save(&original).expect("save");
        let mut restored = shared_team();
        store.load(&mut restored).expect("load");

        assert!(
            !team_calendar(&restored, crate::demo::WORK_ACCOUNT).selected,
            "Studio's Team stays off"
        );
        assert!(
            team_calendar(&restored, crate::demo::PERSONAL_ACCOUNT).selected,
            "Privat's Team did not follow it"
        );
        // The shared raw id names neither calendar, so no control can reach both with one
        // switch after the restart.
        assert!(restored.calendar_by_selector("team").is_none());
        // The combined agenda follows the restored switch, per account.
        assert!(
            !restored
                .agenda()
                .iter()
                .any(|event| event.account_id == crate::demo::WORK_ACCOUNT),
            "Studio's meetings are suppressed by its own off switch"
        );
        assert!(
            restored
                .agenda()
                .iter()
                .any(|event| event.account_id == crate::demo::PERSONAL_ACCOUNT),
            "Privat's meetings are independent of Studio's switch"
        );
    }

    #[test]
    fn an_all_off_selection_survives_a_restart() {
        let temp = TempRoot::new("all-off");
        let store = temp.store();

        let mut original = shared_team();
        assert!(
            !original.agenda().is_empty(),
            "the fixture starts with meetings to suppress"
        );
        for account in [crate::demo::WORK_ACCOUNT, crate::demo::PERSONAL_ACCOUNT] {
            original.dispatch(Action::SetCalendarSelected {
                calendar: team_scope(account),
                selected: false,
            });
        }
        assert!(original.calendars.iter().all(|calendar| !calendar.selected));
        store.save(&original).expect("save");

        let mut restored = shared_team();
        store.load(&mut restored).expect("load");

        assert!(
            restored.calendars.iter().all(|calendar| !calendar.selected),
            "all-off is a saved choice, not a missing value to default back on"
        );
        assert_eq!(restored.calendars.len(), 2, "no calendar was invented");
        assert!(
            restored.agenda().is_empty(),
            "nothing reaches the agenda while every calendar is off"
        );
    }

    #[test]
    fn scoped_aliases_survive_a_restart() {
        let temp = TempRoot::new("scoped-alias");
        let store = temp.store();
        let studio = team_scope(crate::demo::WORK_ACCOUNT);
        let privat = team_scope(crate::demo::PERSONAL_ACCOUNT);

        let mut original = shared_team();
        for (scope, alias) in [(&studio, "Studio-Team"), (&privat, "Familien-Team")] {
            let effects = original.dispatch(Action::BeginCalendarAlias(scope.clone()));
            assert!(
                effects.is_empty(),
                "opening the alias editor changes nothing durable"
            );
            original.dispatch(Action::CommitCalendarAlias(alias.to_string()));
        }
        store.save(&original).expect("save");

        let mut restored = shared_team();
        store.load(&mut restored).expect("load");

        assert_eq!(
            restored.settings.calendar_aliases,
            vec![
                (studio, "Studio-Team".to_string()),
                (privat, "Familien-Team".to_string()),
            ],
            "each alias keeps its own account scope"
        );
        assert_eq!(
            restored.calendar_display_name(team_calendar(&restored, crate::demo::WORK_ACCOUNT)),
            "Studio-Team"
        );
        assert_eq!(
            restored.calendar_display_name(team_calendar(&restored, crate::demo::PERSONAL_ACCOUNT)),
            "Familien-Team"
        );
    }

    #[test]
    fn an_alias_saved_before_the_id_was_shared_never_reaches_the_wrong_account() {
        let temp = TempRoot::new("single-to-shared");
        let store = temp.store();

        // The shape saved before a second account existed: one calendar, alias keyed by the
        // raw id because it was unambiguous when it was written.
        let mut single = shared_team();
        single
            .accounts
            .retain(|account| account.id == crate::demo::WORK_ACCOUNT);
        single
            .calendars
            .retain(|calendar| calendar.account_id == crate::demo::WORK_ACCOUNT);
        single
            .events
            .retain(|event| event.account_id == crate::demo::WORK_ACCOUNT);
        single.settings.calendar_aliases = vec![("team".to_string(), "Studio-Team".to_string())];
        single.refresh();
        store.save(&single).expect("save");

        // Restart: while the raw id is unique the saved alias still resolves.
        let mut first = shared_team();
        store.load(&mut first).expect("first load");
        assert_eq!(
            first.calendar_display_name(team_calendar(&first, crate::demo::WORK_ACCOUNT)),
            "Studio-Team"
        );

        // The provider confirms a second account that reports the same raw id. Its calendar
        // enters the inventory and the session persists the widened inventory.
        let accounts: Vec<Account> = shared_team().accounts;
        let mut copy = team_calendar(&first, crate::demo::WORK_ACCOUNT).clone();
        copy.account_id = crate::demo::PERSONAL_ACCOUNT.to_string();
        copy.display_name = "Team".to_string();
        first.publish_accounts(accounts);
        first.calendars.push(copy);
        first.refresh();
        store.save(&first).expect("save the widened inventory");

        // Restart again: the shared raw id names neither calendar, so it cannot show one
        // account's saved name on the other.
        let mut restored = shared_team();
        store.load(&mut restored).expect("second load");
        for account in [crate::demo::WORK_ACCOUNT, crate::demo::PERSONAL_ACCOUNT] {
            assert_eq!(
                restored.calendar_display_name(team_calendar(&restored, account)),
                "Team",
                "a shared raw id must never show another account's saved name"
            );
        }
    }

    #[test]
    fn a_confirmed_removal_stays_removed_after_a_restart() {
        let temp = TempRoot::new("removal");
        let store = temp.store();
        let privat = team_scope(crate::demo::PERSONAL_ACCOUNT);

        let mut original = shared_team();
        original.dispatch(Action::BeginCalendarAlias(privat.clone()));
        original.dispatch(Action::CommitCalendarAlias("Familien-Team".to_string()));
        original.settings.account_nicknames.push((
            crate::demo::PERSONAL_ACCOUNT.to_string(),
            "Privat".to_string(),
        ));

        let kept: Vec<Account> = original
            .accounts
            .iter()
            .filter(|account| account.id == crate::demo::WORK_ACCOUNT)
            .cloned()
            .collect();
        original.publish_accounts(kept);
        assert!(
            original.effects.contains(&Effect::SaveSettings),
            "the session persists the inventory the provider confirmed"
        );
        store.save(&original).expect("save");

        let mut restored = shared_team();
        store.load(&mut restored).expect("load");

        assert!(
            restored.account(crate::demo::PERSONAL_ACCOUNT).is_none(),
            "the removed account does not come back from the file"
        );
        assert!(
            restored
                .calendars
                .iter()
                .all(|calendar| calendar.account_id == crate::demo::WORK_ACCOUNT),
            "the removed account's calendar is gone with it"
        );
        assert!(
            restored.settings.account_nicknames.is_empty(),
            "the removed account's name is gone with it"
        );
        assert!(
            !restored
                .settings
                .calendar_aliases
                .iter()
                .any(|(id, _)| id == &privat),
            "the removed calendar's alias is gone with it"
        );
        assert!(
            team_calendar(&restored, crate::demo::WORK_ACCOUNT).selected,
            "the surviving account keeps its own selection"
        );
    }

    #[test]
    fn browser_and_profile_mappings_survive_a_restart() {
        let temp = TempRoot::new("browser-map");
        let store = temp.store();

        let mut original = state();
        original.settings.profiles = vec![
            BrowserProfile {
                id: "profile-studio".to_string(),
                display_name: "Studio".to_string(),
                browser: BrowserKind::Chrome,
            },
            BrowserProfile {
                id: "profile-privat".to_string(),
                display_name: "Privat".to_string(),
                browser: BrowserKind::Arc,
            },
        ];
        original.dispatch(Action::SetBrowser(BrowserKind::Chrome));
        original.dispatch(Action::SetBrowserProfile(Some(
            "profile-studio".to_string(),
        )));
        store.save(&original).expect("save");

        let mut restored = state();
        store.load(&mut restored).expect("load");

        assert_eq!(restored.settings.profiles, original.settings.profiles);
        assert_eq!(restored.settings.browser.browser, BrowserKind::Chrome);
        assert_eq!(
            restored.settings.browser.profile.as_deref(),
            Some("profile-studio")
        );
        assert_eq!(
            restored
                .settings
                .selected_profile()
                .map(|profile| (profile.id.as_str(), profile.browser)),
            Some(("profile-studio", BrowserKind::Chrome)),
            "the active profile still resolves to its own browser"
        );
        let privat = restored
            .settings
            .profiles
            .iter()
            .find(|profile| profile.id == "profile-privat")
            .expect("the inactive profile is restored too");
        assert_eq!(
            privat.browser,
            BrowserKind::Arc,
            "a stored mapping is not flattened to the active browser"
        );
    }

    #[test]
    fn a_round_trip_restores_settings_accounts_and_calendars() {
        let temp = TempRoot::new("settings");
        let store = temp.store();

        let mut original = state();
        original.settings.default_lead = 300;
        original.settings.default_snooze = 90;
        original.settings.visibility.kind = VisibilityKind::NextDays;
        original.settings.visibility.days = 3;
        original.settings.show_event_titles = false;
        original.settings.sound_enabled = true;
        original.settings.browser.browser = BrowserKind::Chrome;
        original.settings.browser.profile = Some("profile-work".to_string());
        original.settings.profiles.push(BrowserProfile {
            id: "profile-work".to_string(),
            display_name: "Work".to_string(),
            browser: BrowserKind::Chrome,
        });
        original
            .settings
            .account_nicknames
            .push((crate::demo::WORK_ACCOUNT.to_string(), "Work".to_string()));
        original
            .settings
            .calendar_aliases
            .push((crate::demo::WORK_CALENDAR.to_string(), "Team".to_string()));
        original.pane = SettingsPane::Alerts;
        store.save(&original).expect("save");

        let mut restored = state();
        restored.pane = SettingsPane::General;
        store.load(&mut restored).expect("load");

        assert_eq!(restored.settings.default_lead, 300);
        assert_eq!(restored.settings.default_snooze, 90);
        assert_eq!(restored.settings.visibility.kind, VisibilityKind::NextDays);
        assert_eq!(restored.settings.visibility.days, 3);
        assert!(!restored.settings.show_event_titles);
        assert!(restored.settings.sound_enabled);
        assert_eq!(restored.settings.browser.browser, BrowserKind::Chrome);
        assert_eq!(
            restored.settings.browser.profile.as_deref(),
            Some("profile-work")
        );
        assert_eq!(restored.settings.profiles, original.settings.profiles);
        assert_eq!(
            restored.settings.account_nicknames,
            original.settings.account_nicknames
        );
        assert_eq!(
            restored.settings.calendar_aliases,
            original.settings.calendar_aliases
        );
        assert_eq!(restored.accounts, original.accounts);
        assert_eq!(restored.calendars, original.calendars);
        // The surface the app is showing is session state, not durable settings.
        assert_eq!(restored.pane, SettingsPane::General);
    }

    #[test]
    fn a_round_trip_keeps_a_dismissal_and_the_alert_list() {
        let temp = TempRoot::new("dismiss");
        let store = temp.store();

        let mut original = state();
        let dismissed = original
            .alert
            .selected_reminder()
            .expect("the demo opens with an alert")
            .event
            .id
            .clone();
        original.dispatch(Action::RequestDismiss);
        original.dispatch(Action::ConfirmDismiss);
        assert!(!original.derived.due.contains(&dismissed));
        store.save(&original).expect("save");

        let mut restored = state();
        restored.now = original.now;
        restored.events = original.events.clone();
        store.load(&mut restored).expect("load");

        assert!(!restored.derived.due.contains(&dismissed));
        assert!(
            restored.events.iter().any(|event| event.id == dismissed),
            "the dismissed meeting is still known, just not due"
        );
        assert!(
            restored
                .derived
                .due
                .contains(&"design-review-2026-09-14".to_string()),
            "the rest of the alert list still fires: {:?}",
            restored.derived.due
        );
    }

    #[test]
    fn a_round_trip_keeps_a_snooze() {
        let temp = TempRoot::new("snooze");
        let store = temp.store();

        let mut original = state();
        let snoozed = original
            .alert
            .selected_reminder()
            .expect("the demo opens with an alert")
            .event
            .id
            .clone();
        original.dispatch(Action::Snooze(None));
        assert!(original.derived.next_action_at.is_some(), "a wake is armed");
        store.save(&original).expect("save");

        let mut restored = state();
        restored.now = original.now;
        restored.events = original.events.clone();
        store.load(&mut restored).expect("load");

        assert!(!restored.derived.due.contains(&snoozed));
        assert!(
            restored
                .derived
                .due
                .contains(&"design-review-2026-09-14".to_string()),
            "the other meeting still fires: {:?}",
            restored.derived.due
        );
    }

    #[test]
    fn a_cleared_acknowledgement_keeps_the_meeting_due_after_a_round_trip() {
        let temp = TempRoot::new("acknowledgement");
        let store = temp.store();

        let mut original = state();
        let event = original
            .alert
            .selected_reminder()
            .expect("the demo opens with an alert")
            .event
            .clone();
        original.engine.acknowledge(&event);
        original.dispatch(Action::AlertAgain(event.id.clone()));
        assert!(
            original.derived.due.contains(&event.id),
            "the re-arm leaves the meeting due"
        );
        store.save(&original).expect("save");

        let mut restored = state();
        restored.now = original.now;
        restored.events = original.events.clone();
        store.load(&mut restored).expect("load");

        assert!(
            restored.derived.due.contains(&event.id),
            "a cleared acknowledgement must not come back as a suppression"
        );
    }

    #[test]
    fn a_seeded_fetch_restores_with_its_source_identity() {
        let temp = TempRoot::new("seed");
        let store = temp.store();

        let base = state();
        let now = base.now.timestamp();
        let start = now + 900;
        let seeded = seeded_event(
            "acct-work",
            "work-primary",
            "cached-standup",
            start,
            "Cached standup",
        );
        let expected_id = OccurrenceKey::from_event(&seeded).encode();
        seed(
            &store,
            vec![(
                "acct-work",
                snapshot(
                    "acct-work",
                    WORK_KNOWN,
                    &["work-primary"],
                    vec![seeded],
                    now,
                    window(now),
                ),
            )],
        );

        let mut restored = state();
        restored.now = base.now;
        restored.events.clear();
        store.load(&mut restored).expect("load");

        assert_eq!(
            restored.events.len(),
            1,
            "only the fetched account restores"
        );
        let event = &restored.events[0];
        assert_eq!(event.id, expected_id);
        assert_eq!(event.account_id, "acct-work");
        assert_eq!(event.calendar_id, "work-primary");
        assert_eq!(event.room.as_deref(), Some("Room 4"));
        assert_eq!(event.busy, Busy::Busy);
        assert_eq!(event.rsvp, Rsvp::Accepted);
        assert_eq!(event.kind, EventType::Default);
        assert_eq!(
            event.link().map(|link| link.kind),
            Some(LinkKind::GoogleMeet)
        );
        assert_eq!(
            event.ical_uid.as_deref(),
            Some("uid-synthetic@example.test")
        );
        assert_eq!(event.original_start, Some(start - 86_400));
        assert_eq!(
            event.recurring_event_id.as_deref(),
            Some("series-synthetic")
        );
        assert!(event.from_cache);
        assert!(
            restored.agenda().iter().any(|agenda| agenda.id == event.id),
            "the restored occurrence reaches the agenda"
        );
    }

    #[test]
    fn source_identity_survives_a_reload() {
        let temp = TempRoot::new("identity");
        let store = temp.store();

        let base = state();
        let now = base.now.timestamp();
        let seeded = seeded_event(
            "acct-work",
            "work-primary",
            "recurring-standup",
            now + 60,
            "Recurring standup",
        );
        let expected_id = OccurrenceKey::from_event(&seeded).encode();
        seed(
            &store,
            vec![(
                "acct-work",
                snapshot(
                    "acct-work",
                    WORK_KNOWN,
                    &["work-primary"],
                    vec![seeded],
                    now,
                    window(now),
                ),
            )],
        );

        let mut first = state();
        first.now = base.now;
        first.events.clear();
        store.load(&mut first).expect("first load");
        let id = first.events[0].id.clone();
        assert_eq!(
            id, expected_id,
            "the restored id is the scoped occurrence key"
        );
        assert!(first.derived.due.contains(&id), "the seeded meeting is due");
        first.dispatch(Action::RequestDismiss);
        first.dispatch(Action::ConfirmDismiss);
        store.save(&first).expect("save the dismissal");

        let mut second = state();
        second.now = base.now;
        second.events.clear();
        store.load(&mut second).expect("second load");

        assert!(
            !second.derived.due.contains(&id),
            "dropping recurrence identity would re-key the occurrence and alert again"
        );
    }

    #[test]
    fn an_account_without_a_snapshot_contributes_no_events() {
        let temp = TempRoot::new("missing-account");
        let store = temp.store();

        let base = state();
        let now = base.now.timestamp();
        seed(
            &store,
            vec![(
                "acct-work",
                snapshot(
                    "acct-work",
                    WORK_KNOWN,
                    &["work-primary"],
                    vec![seeded_event(
                        "acct-work",
                        "work-primary",
                        "work-one",
                        now + 600,
                        "Work",
                    )],
                    now,
                    window(now),
                ),
            )],
        );

        let mut restored = state();
        restored.now = base.now;
        restored.events.clear();
        store.load(&mut restored).expect("load");

        assert!(!restored.events.is_empty());
        assert!(
            restored
                .events
                .iter()
                .all(|event| event.account_id == "acct-work"),
            "an account with no snapshot must not borrow another account's data"
        );
    }

    #[test]
    fn incomplete_coverage_does_not_claim_unfetched_calendars() {
        let temp = TempRoot::new("coverage");
        let store = temp.store();

        let base = state();
        let now = base.now.timestamp();
        let covered = seeded_event("acct-work", "work-primary", "covered", now + 600, "Covered");
        let uncovered = seeded_event(
            "acct-work",
            "work-focus",
            "uncovered",
            now + 600,
            "Uncovered",
        );
        let covered_id = OccurrenceKey::from_event(&covered).encode();
        seed(
            &store,
            vec![(
                "acct-work",
                snapshot(
                    "acct-work",
                    &["work-primary", "work-focus"],
                    &["work-primary"],
                    vec![covered, uncovered],
                    now,
                    window(now),
                ),
            )],
        );

        let mut restored = state();
        restored.now = base.now;
        restored.events.clear();
        store.load(&mut restored).expect("load");

        let ids: Vec<&str> = restored
            .events
            .iter()
            .map(|event| event.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![covered_id.as_str()],
            "only covered calendars are claimed"
        );
    }

    #[test]
    fn a_mixed_refresh_keeps_each_accounts_own_fact() {
        let temp = TempRoot::new("mixed");
        let store = temp.store();

        let base = state();
        let now = base.now.timestamp();
        let work_old = seeded_event(
            "acct-work",
            "work-primary",
            "work-old",
            now + 600,
            "Work old",
        );
        let personal_old = seeded_event(
            "acct-personal",
            "personal-primary",
            "personal-old",
            now + 600,
            "Personal old",
        );
        let work_old_id = OccurrenceKey::from_event(&work_old).encode();
        let personal_old_id = OccurrenceKey::from_event(&personal_old).encode();
        let work_new = seeded_event(
            "acct-work",
            "work-primary",
            "work-new",
            now + 900,
            "Work new",
        );
        let work_new_id = OccurrenceKey::from_event(&work_new).encode();
        let first = seed(
            &store,
            vec![
                (
                    "acct-work",
                    snapshot(
                        "acct-work",
                        WORK_KNOWN,
                        &["work-primary"],
                        vec![work_old],
                        now,
                        window(now),
                    ),
                ),
                (
                    "acct-personal",
                    snapshot(
                        "acct-personal",
                        &["personal-primary"],
                        &["personal-primary"],
                        vec![personal_old],
                        now,
                        window(now),
                    ),
                ),
            ],
        );

        // The work account fetches again; the personal account fails and is not written.
        let mut second = first.clone();
        second.insert(
            "acct-work".to_string(),
            snapshot(
                "acct-work",
                WORK_KNOWN,
                &["work-primary"],
                vec![work_new],
                now + 60,
                window(now + 60),
            ),
        );
        second.save(&store.cache_path()).expect("save the refresh");
        let reloaded = SyncCache::load(&store.cache_path()).expect("load");

        let work = reloaded.get("acct-work").expect("work snapshot");
        assert_eq!(work.fetched_at, now + 60);
        assert_eq!(work.events[0].id, "work-new");
        let personal = reloaded.get("acct-personal").expect("personal snapshot");
        assert_eq!(
            personal.fetched_at, now,
            "a failed account keeps its own fetch time"
        );
        assert_eq!(personal.events[0].id, "personal-old");

        let mut restored = state();
        restored.now = base.now;
        restored.events.clear();
        store.load(&mut restored).expect("load");
        let ids: Vec<&str> = restored
            .events
            .iter()
            .map(|event| event.id.as_str())
            .collect();
        assert!(ids.contains(&work_new_id.as_str()));
        assert!(ids.contains(&personal_old_id.as_str()));
        assert!(!ids.contains(&work_old_id.as_str()));
    }

    #[test]
    fn a_corrupt_cache_is_ignored_and_does_not_block_settings() {
        let temp = TempRoot::new("corrupt-cache");
        let store = temp.store();
        let mut original = state();
        original.settings.default_lead = 480;
        store.save(&original).expect("save");
        let cache = store.cache_path();
        let corrupt = b"not json";
        fs::write(&cache, corrupt).expect("seed corrupt cache");

        let mut restored = state();
        let before: Vec<String> = restored
            .events
            .iter()
            .map(|event| event.id.clone())
            .collect();
        store.load(&mut restored).expect("the cache is disposable");

        assert_eq!(restored.settings.default_lead, 480);
        assert_eq!(
            restored
                .events
                .iter()
                .map(|event| event.id.clone())
                .collect::<Vec<_>>(),
            before,
            "a corrupt cache leaves the in-memory events alone"
        );
        assert_eq!(fs::read(&cache).expect("bytes"), corrupt);
    }

    #[test]
    fn a_corrupt_settings_file_is_reported_and_left_untouched() {
        let temp = TempRoot::new("corrupt-settings");
        let store = temp.store();
        let path = store.settings_path();
        let corrupt = b"{\"settings\":";
        fs::write(&path, corrupt).expect("seed corrupt file");

        let mut restored = state();
        let lead = restored.settings.default_lead;
        let error = store
            .load(&mut restored)
            .expect_err("corrupt settings fail");

        assert!(error.contains(SETTINGS_FILE), "{error}");
        assert_eq!(restored.settings.default_lead, lead);
        assert_eq!(fs::read(&path).expect("bytes"), corrupt);
    }

    #[test]
    fn a_newer_format_is_refused() {
        let temp = TempRoot::new("version");
        let store = temp.store();
        let path = store.settings_path();
        fs::write(&path, b"{\"version\":99,\"settings\":{}}").expect("seed new file");

        let mut restored = state();
        let error = store
            .load(&mut restored)
            .expect_err("a newer format is refused");
        assert!(error.contains("99"), "{error}");
    }

    #[test]
    fn writes_are_atomic_and_private() {
        let temp = TempRoot::new("atomic");
        let store = temp.store();
        let original = state();
        store.save(&original).expect("first save");
        store.save(&original).expect("second save");

        let mut names: Vec<String> = fs::read_dir(&temp.path)
            .expect("read root")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        let mut expected = vec![SETTINGS_FILE.to_string(), REMINDERS_FILE.to_string()];
        expected.sort();
        assert_eq!(
            names, expected,
            "settings and reminders only: a save never invents a cache"
        );

        let now = original.now.timestamp();
        seed(
            &store,
            vec![(
                "acct-work",
                snapshot(
                    "acct-work",
                    WORK_KNOWN,
                    &["work-primary"],
                    vec![seeded_event(
                        "acct-work",
                        "work-primary",
                        "one",
                        now + 600,
                        "One",
                    )],
                    now,
                    window(now),
                ),
            )],
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in [SETTINGS_FILE, REMINDERS_FILE, CACHE_FILE] {
                let mode = fs::metadata(temp.path.join(name))
                    .expect("metadata")
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o077, 0, "{name} must stay private");
            }
        }

        let mut names: Vec<String> = fs::read_dir(&temp.path)
            .expect("read root")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        let mut expected = vec![
            SETTINGS_FILE.to_string(),
            REMINDERS_FILE.to_string(),
            CACHE_FILE.to_string(),
        ];
        expected.sort();
        assert_eq!(names, expected, "no temporary file is left behind");
    }

    #[test]
    fn no_credentials_are_written() {
        let temp = TempRoot::new("credentials");
        let store = temp.store();
        let mut original = state();
        original.settings.google_client_id =
            "synthetic-client-id.apps.googleusercontent.com".to_string();
        original.settings.google_client_ids = vec![
            "synthetic-client-id.apps.googleusercontent.com".to_string(),
            "synthetic-second-client.apps.googleusercontent.com".to_string(),
        ];
        original.settings.google_account_clients = vec![(
            crate::demo::WORK_ACCOUNT.to_string(),
            "synthetic-client-id.apps.googleusercontent.com".to_string(),
        )];
        original.settings.legacy_google_client =
            Some("synthetic-client-id.apps.googleusercontent.com".to_string());
        store.save(&original).expect("save");
        let now = original.now.timestamp();
        seed(
            &store,
            vec![(
                "acct-work",
                snapshot(
                    "acct-work",
                    WORK_KNOWN,
                    &["work-primary"],
                    vec![seeded_event(
                        "acct-work",
                        "work-primary",
                        "one",
                        now + 600,
                        "One",
                    )],
                    now,
                    window(now),
                ),
            )],
        );

        for name in [SETTINGS_FILE, REMINDERS_FILE, CACHE_FILE] {
            let payload = fs::read_to_string(temp.path.join(name)).expect("read file");
            let lowered = payload.to_lowercase();
            for forbidden in [
                "access_token",
                "refresh_token",
                "id_token",
                "client_secret",
                "password",
                "\"secret\"",
            ] {
                assert!(
                    !lowered.contains(forbidden),
                    "{name} must not hold a credential: {forbidden}"
                );
            }
        }
    }

    // ---- Google client inventory across a restart ---------------------------
    //
    // One defect class, not one call site: what a restart believes about client ownership.
    // A saved inventory, its migration from the single-client era, and every damaged shape a
    // file can hold must either match the file's evidence or leave the account unbound. The
    // accounts, calendars, aliases and cache around it are never collateral.

    const LEGACY_CLIENT: &str = "legacy-client.apps.googleusercontent.com";

    /// The saved accounts and calendars the shared `team` fixture reports.
    fn saved_catalogue() -> serde_json::Value {
        serde_json::json!({
            "accounts": [
                {
                    "id": crate::demo::WORK_ACCOUNT,
                    "display_name": "Studio",
                    "email": "studio@example.test",
                    "enabled": true,
                },
                {
                    "id": crate::demo::PERSONAL_ACCOUNT,
                    "display_name": "Privat",
                    "email": "privat@example.test",
                    "enabled": true,
                },
            ],
            "calendars": [
                {
                    "id": "team",
                    "account_id": crate::demo::WORK_ACCOUNT,
                    "display_name": "Team",
                    "primary": true,
                    "selected": true,
                    "alert_enabled": true,
                    "lead_override": null,
                    "color": null,
                    "access": "full",
                    "event_types": [],
                    "rsvp": [],
                    "busy": [],
                    "include_all_day": true,
                },
                {
                    "id": "team",
                    "account_id": crate::demo::PERSONAL_ACCOUNT,
                    "display_name": "Team",
                    "primary": true,
                    "selected": true,
                    "alert_enabled": true,
                    "lead_override": null,
                    "color": null,
                    "access": "full",
                    "event_types": [],
                    "rsvp": [],
                    "busy": [],
                    "include_all_day": true,
                },
            ],
        })
    }

    fn saved_settings() -> serde_json::Value {
        serde_json::json!({
            "default_lead": 300,
            "visibility_kind": "today",
            "visibility_hours": 4,
            "visibility_days": 1,
            "account_nicknames": [[crate::demo::WORK_ACCOUNT, "Studio"]],
            "calendar_aliases": [[team_scope(crate::demo::WORK_ACCOUNT), "Studio-Team"]],
        })
    }

    /// The settings document a pre-multi-client build wrote: one public client id, no client
    /// list and no migration marker.
    fn legacy_settings_file(client: &str) -> String {
        let mut document = saved_catalogue();
        document["version"] = serde_json::json!(FORMAT_VERSION);
        let mut settings = saved_settings();
        settings["google_client_id"] = serde_json::json!(client);
        settings["has_client_configuration"] = serde_json::json!(!client.is_empty());
        document["settings"] = settings;
        document.to_string()
    }

    /// A settings document that carries the inventory explicitly, as the new build writes it.
    fn explicit_settings_file(
        single: &str,
        client_list: &[&str],
        bindings: &[(&str, &str)],
        legacy: Option<&str>,
        migrated: bool,
    ) -> String {
        let mut document = saved_catalogue();
        document["version"] = serde_json::json!(FORMAT_VERSION);
        let mut settings = saved_settings();
        settings["google_client_id"] = serde_json::json!(single);
        settings["google_client_ids"] = serde_json::json!(client_list);
        settings["google_account_clients"] = serde_json::json!(bindings);
        settings["legacy_google_client"] = serde_json::json!(legacy);
        settings["google_clients_migrated"] = serde_json::json!(migrated);
        document["settings"] = settings;
        document.to_string()
    }

    #[test]
    fn a_single_client_settings_file_migrates_its_one_client_and_accounts() {
        let temp = TempRoot::new("legacy-migration");
        let store = temp.store();
        fs::write(store.settings_path(), legacy_settings_file(LEGACY_CLIENT)).expect("seed file");

        // The cache the single-client era fetched still backs its own account.
        let base = state();
        let now = base.now.timestamp();
        let seeded = seeded_event(
            crate::demo::WORK_ACCOUNT,
            "team",
            "cached-standup",
            now + 900,
            "Cached standup",
        );
        let cached_id = OccurrenceKey::from_event(&seeded).encode();
        seed(
            &store,
            vec![(
                crate::demo::WORK_ACCOUNT,
                snapshot(
                    crate::demo::WORK_ACCOUNT,
                    &["team"],
                    &["team"],
                    vec![seeded],
                    now,
                    window(now),
                ),
            )],
        );

        let mut restored = state();
        restored.now = base.now;
        restored.events.clear();
        store.load(&mut restored).expect("load");

        assert_eq!(
            restored.settings.google_client_ids,
            vec![LEGACY_CLIENT.to_string()],
            "the saved id becomes the one client"
        );
        assert_eq!(
            restored.settings.google_account_clients,
            vec![
                (
                    crate::demo::WORK_ACCOUNT.to_string(),
                    LEGACY_CLIENT.to_string()
                ),
                (
                    crate::demo::PERSONAL_ACCOUNT.to_string(),
                    LEGACY_CLIENT.to_string()
                ),
            ],
            "every account the file saved keeps the owner it had"
        );
        assert_eq!(
            restored.settings.legacy_google_client.as_deref(),
            Some(LEGACY_CLIENT)
        );
        assert!(
            restored.settings.google_clients_migrated,
            "the migration is settled, not pending"
        );
        assert_eq!(
            restored.settings.google_client_id, LEGACY_CLIENT,
            "the public compatibility id is preserved"
        );
        assert_eq!(restored.accounts.len(), 2, "no account was dropped");
        assert_eq!(
            restored.settings.account_nicknames,
            vec![(crate::demo::WORK_ACCOUNT.to_string(), "Studio".to_string())],
            "a nickname is not part of the client migration"
        );
        assert_eq!(
            restored.settings.calendar_aliases,
            vec![(
                team_scope(crate::demo::WORK_ACCOUNT),
                "Studio-Team".to_string()
            )]
        );
        let clients = restored.google_clients();
        assert_eq!(
            clients
                .iter()
                .map(|client| client.id.as_str())
                .collect::<Vec<_>>(),
            vec![LEGACY_CLIENT],
            "a restart renders the saved client"
        );
        assert!(
            clients.iter().all(|client| !client.ready),
            "a restored client waits for its recovery before it can sign in"
        );
        assert_eq!(
            restored
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            vec![cached_id.as_str()],
            "the migrated inventory still lets the cache restore"
        );

        // A second restart reads the settled inventory instead of migrating again.
        store.save(&restored).expect("save");
        let mut again = state();
        again.now = base.now;
        again.events.clear();
        store.load(&mut again).expect("second load");
        assert_eq!(
            again.settings.google_client_ids,
            restored.settings.google_client_ids
        );
        assert_eq!(
            again.settings.google_account_clients,
            restored.settings.google_account_clients
        );
        assert_eq!(
            again.settings.legacy_google_client,
            restored.settings.legacy_google_client
        );
        assert!(again.settings.google_clients_migrated);
        assert_eq!(again.accounts, restored.accounts);
    }

    #[test]
    fn an_unconfigured_legacy_fixture_never_binds_its_accounts_later() {
        let temp = TempRoot::new("legacy-unconfigured");
        let store = temp.store();
        fs::write(store.settings_path(), legacy_settings_file("")).expect("seed file");

        let mut restored = state();
        store.load(&mut restored).expect("load");

        assert!(
            restored.settings.google_client_ids.is_empty(),
            "no client is invented for a fixture that never had one"
        );
        assert!(
            restored.settings.google_account_clients.is_empty(),
            "no account gains an owner"
        );
        assert_eq!(restored.settings.legacy_google_client, None);
        assert!(restored.settings.google_clients_migrated);
        assert!(restored.google_clients().is_empty());
        assert_eq!(
            restored.accounts.len(),
            2,
            "the fixture's accounts are preserved"
        );

        // A client added afterwards is a new, empty client: it never adopts old accounts.
        restored
            .settings
            .google_client_ids
            .push("late-client".to_string());
        restored.settings.google_client_id = "late-client".to_string();
        store.save(&restored).expect("save the later client");
        let mut later = state();
        store.load(&mut later).expect("load after the addition");
        assert_eq!(
            later.settings.google_client_ids,
            vec!["late-client".to_string()]
        );
        assert!(
            later.settings.google_account_clients.is_empty(),
            "a later addition must not inherit the unowned fixture accounts"
        );
        assert_eq!(later.settings.legacy_google_client, None);
        assert_eq!(later.google_clients().len(), 1);
        assert_eq!(later.accounts.len(), 2);
    }

    #[test]
    fn an_intentionally_empty_inventory_is_not_re_migrated() {
        let temp = TempRoot::new("empty-inventory");
        let store = temp.store();
        fs::write(
            store.settings_path(),
            // Every client was removed; the compatibility id outlived the removal.
            explicit_settings_file("removed-client", &[], &[], None, true),
        )
        .expect("seed file");

        let mut restored = state();
        store.load(&mut restored).expect("load");

        assert!(
            restored.settings.google_client_ids.is_empty(),
            "an empty settled inventory stays empty"
        );
        assert!(restored.settings.google_account_clients.is_empty());
        assert_eq!(restored.settings.legacy_google_client, None);
        assert!(restored.settings.google_clients_migrated);
        assert!(restored.google_clients().is_empty());
        assert_eq!(
            restored.settings.google_client_id, "removed-client",
            "the compatibility id is preserved, not promoted to a client"
        );
        assert_eq!(restored.accounts.len(), 2);
    }

    #[test]
    fn a_damaged_client_list_fails_closed_and_leaves_the_file_alone() {
        for (label, clients) in [
            ("duplicate", vec!["client-a", " client-a "]),
            ("blank", vec!["client-a", "   "]),
        ] {
            let temp = TempRoot::new(label);
            let store = temp.store();
            let document = explicit_settings_file(
                "client-a",
                &clients,
                &[(crate::demo::WORK_ACCOUNT, "client-a")],
                Some("client-a"),
                true,
            );
            let bytes = document.into_bytes();
            fs::write(store.settings_path(), bytes.clone()).expect("seed file");

            let mut restored = state();
            store
                .load(&mut restored)
                .expect("the document still decodes");

            assert!(
                restored.settings.google_client_ids.is_empty(),
                "{label}: one id cannot name two clients"
            );
            assert!(
                restored.settings.google_account_clients.is_empty(),
                "{label}: nothing is bound to an untrusted list"
            );
            assert_eq!(
                restored.settings.legacy_google_client.as_deref(),
                Some("client-a"),
                "{label}: the original namespace stays reserved"
            );
            assert!(restored.settings.google_clients_migrated, "{label}");
            assert!(restored.google_clients().is_empty(), "{label}");

            // Everything that is not the inventory is still restored.
            assert_eq!(restored.accounts.len(), 2, "{label}");
            assert_eq!(restored.calendars.len(), 2, "{label}");
            assert_eq!(
                restored.settings.calendar_aliases,
                vec![(
                    team_scope(crate::demo::WORK_ACCOUNT),
                    "Studio-Team".to_string()
                )],
                "{label}"
            );
            assert_eq!(
                fs::read(store.settings_path()).expect("bytes"),
                bytes,
                "{label}: a load never rewrites the file"
            );
        }
    }

    #[test]
    fn a_binding_without_evidence_stays_unbound_and_the_rest_survive() {
        let temp = TempRoot::new("unverified-binding");
        let store = temp.store();
        fs::write(
            store.settings_path(),
            explicit_settings_file(
                "client-a",
                &["client-a", "client-b"],
                &[
                    // Verified: one known account, one kept client.
                    (crate::demo::WORK_ACCOUNT, "client-a"),
                    // Ambiguous: Privat is claimed by two clients, so neither owns it.
                    (crate::demo::PERSONAL_ACCOUNT, "client-a"),
                    (crate::demo::PERSONAL_ACCOUNT, "client-b"),
                    // Stale: an account the file does not save.
                    ("acct-ghost", "client-a"),
                ],
                Some("client-a"),
                true,
            ),
        )
        .expect("seed file");

        let mut restored = state();
        store.load(&mut restored).expect("load");

        assert_eq!(
            restored.settings.google_client_ids,
            vec!["client-a".to_string(), "client-b".to_string()],
            "public ids are still shown"
        );
        assert_eq!(
            restored.settings.google_account_clients,
            vec![(
                crate::demo::WORK_ACCOUNT.to_string(),
                "client-a".to_string()
            )],
            "only the unopposed, verified binding survives"
        );
        assert_eq!(
            restored.settings.legacy_google_client.as_deref(),
            Some("client-a")
        );
        assert_eq!(restored.google_clients().len(), 2);
        assert_eq!(
            restored.account_client_id(crate::demo::PERSONAL_ACCOUNT),
            None,
            "an ambiguous account stays unbound"
        );

        // A client the list does not keep cannot own an account either.
        let other = TempRoot::new("unknown-client");
        let store = other.store();
        fs::write(
            store.settings_path(),
            explicit_settings_file(
                "",
                &["client-a"],
                &[(crate::demo::WORK_ACCOUNT, "client-z")],
                None,
                true,
            ),
        )
        .expect("seed file");
        let mut restored = state();
        store.load(&mut restored).expect("load");
        assert_eq!(
            restored.settings.google_client_ids,
            vec!["client-a".to_string()]
        );
        assert!(restored.settings.google_account_clients.is_empty());
        assert_eq!(restored.account_client_id(crate::demo::WORK_ACCOUNT), None);
    }

    #[test]
    fn a_file_with_both_shapes_keeps_one_row_per_client_and_fills_only_gaps() {
        let temp = TempRoot::new("both-shapes");
        let store = temp.store();
        fs::write(
            store.settings_path(),
            // The list exists but the migration marker does not: the saved single id is the
            // original owner, and only accounts without an owner gain one.
            explicit_settings_file(
                "client-a",
                &["client-a", "client-b"],
                &[(crate::demo::WORK_ACCOUNT, "client-b")],
                None,
                false,
            ),
        )
        .expect("seed file");

        let mut restored = state();
        store.load(&mut restored).expect("load");

        assert_eq!(
            restored.settings.google_client_ids,
            vec!["client-a".to_string(), "client-b".to_string()],
            "the original id is not repeated in the list"
        );
        assert_eq!(
            restored.settings.legacy_google_client.as_deref(),
            Some("client-a")
        );
        assert_eq!(
            restored.settings.google_account_clients,
            vec![
                (
                    crate::demo::WORK_ACCOUNT.to_string(),
                    "client-b".to_string()
                ),
                (
                    crate::demo::PERSONAL_ACCOUNT.to_string(),
                    "client-a".to_string()
                ),
            ],
            "an explicit binding is kept and an unowned account joins the original owner"
        );
        let clients = restored.google_clients();
        assert_eq!(clients.len(), 2, "one row per client, no duplicate");
        assert_ne!(clients[0].instance, clients[1].instance);
    }

    #[test]
    fn a_saved_original_owner_survives_its_own_client_removal() {
        let temp = TempRoot::new("stale-owner");
        let store = temp.store();
        fs::write(
            store.settings_path(),
            explicit_settings_file(
                "",
                &["client-b"],
                &[(crate::demo::WORK_ACCOUNT, "client-b")],
                // The client that owns the original unscoped credential store was removed.
                Some("client-a"),
                true,
            ),
        )
        .expect("seed file");

        let mut restored = state();
        store.load(&mut restored).expect("load");

        assert_eq!(
            restored.settings.legacy_google_client.as_deref(),
            Some("client-a"),
            "the original namespace stays reserved, so a later addition cannot inherit it"
        );
        assert_eq!(
            restored.settings.google_client_ids,
            vec!["client-b".to_string()]
        );
        assert_eq!(
            restored.settings.google_account_clients,
            vec![(
                crate::demo::WORK_ACCOUNT.to_string(),
                "client-b".to_string()
            )],
            "the accounts bind to the client the file still keeps"
        );
        assert_eq!(
            restored.account_client_id(crate::demo::PERSONAL_ACCOUNT),
            None,
            "the reserved owner binds nothing on its own"
        );
    }
}
