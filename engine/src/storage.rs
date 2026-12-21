//! Local persistence: atomic JSON files, the refresh cache, account isolation and staleness.
//!
//! Swift reference: `EventCacheStore`, `PersistenceFailure`. Times are Unix seconds.
//!
//! Every write goes to a temporary file in the target's own directory and is then renamed
//! over the target. A reader therefore sees either the previous payload or the new one,
//! never a partial write. A file that cannot be decoded is reported as
//! [`StorageError::InvalidData`] and is left untouched; choosing whether to replace it is
//! the caller's decision (see `preferences::PreferencesStore`).
//!
//! Retention counts calendar days: a day that starts or ends a daylight saving period spans
//! 23 or 25 hours. Windows are resolved in the host timezone by default; every method that
//! needs a window also has a variant that takes an explicit `TimeZone` so tests and callers
//! with a known zone are deterministic.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Days, Duration, Local, LocalResult, NaiveDateTime, TimeZone};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::preferences::Preferences;
use crate::Meeting;

/// Seconds in one nominal day.
pub const DAY_SECONDS: i64 = 24 * 60 * 60;
/// How far behind now the cache reaches so a just-ended meeting is still known.
pub const LOOKBACK_SECONDS: i64 = 2 * 60 * 60;
/// The cache always protects at least this far ahead.
pub const MINIMUM_PROTECTION_HORIZON: i64 = DAY_SECONDS;
/// A cache older than this is stale and must not be presented as current.
pub const STALE_AFTER_SECONDS: i64 = DAY_SECONDS;
/// Retention bounds, in days, matching the Swift store.
pub const MIN_RETENTION_DAYS: i64 = 1;
/// Retention bounds, in days, matching the Swift store.
pub const MAX_RETENTION_DAYS: i64 = 7;

/// Why a stored payload could not be read or written.
///
/// The serialized names match the Swift `PersistenceFailure` raw values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageError {
    /// The bytes exist but do not decode into the expected shape.
    InvalidData,
    /// The bytes exist but could not be read.
    ReadFailed,
    /// The payload could not be encoded or the file could not be replaced.
    WriteFailed,
}

impl StorageError {
    /// Stable identifier for logs and settings surfaces.
    pub fn as_str(self) -> &'static str {
        match self {
            StorageError::InvalidData => "invalid_data",
            StorageError::ReadFailed => "read_failed",
            StorageError::WriteFailed => "write_failed",
        }
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::error::Error for StorageError {}

static TEMPORARY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A JSON document at a fixed path.
///
/// `load` returns `Ok(None)` for a path that does not exist yet. Any other read problem is
/// [`StorageError::ReadFailed`]; undecodable bytes are [`StorageError::InvalidData`].
/// `save` leaves the existing file untouched when encoding fails.
#[derive(Clone, Debug)]
pub struct JsonFile<T> {
    path: PathBuf,
    marker: PhantomData<fn() -> T>,
}

impl<T> JsonFile<T> {
    /// Bind to `path`. Nothing is read or written yet.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            marker: PhantomData,
        }
    }

    /// The bound path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether a file exists at the bound path.
    pub fn exists(&self) -> bool {
        self.path.exists()
    }
}

impl<T> JsonFile<T>
where
    T: Serialize + DeserializeOwned,
{
    /// Read and decode the document. A missing file is `Ok(None)`.
    pub fn load(&self) -> Result<Option<T>, StorageError> {
        read_json(&self.path)
    }

    /// Encode and atomically replace the document, creating parent directories.
    pub fn save(&self, value: &T) -> Result<(), StorageError> {
        write_json_atomic(&self.path, value)
    }
}

/// Read and decode a JSON document. A missing file is `Ok(None)`.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, StorageError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| StorageError::InvalidData),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(StorageError::ReadFailed),
    }
}

/// Encode `value` and atomically replace `path` with it.
///
/// The payload is encoded before the file system is touched, so a value that cannot be
/// encoded never damages what is already stored.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), StorageError> {
    let bytes = serde_json::to_vec(value).map_err(|_| StorageError::WriteFailed)?;
    write_bytes_atomic(path, &bytes)
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let directory = parent_directory(path);
    fs::create_dir_all(&directory).map_err(|_| StorageError::WriteFailed)?;
    let temporary = directory.join(temporary_name(path));
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|_| StorageError::WriteFailed)?;

    let written = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        // Persist the rename itself where the platform allows it. Failure here does not
        // undo an already complete replacement.
        if let Ok(directory) = File::open(&directory) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();

    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written.map_err(|_| StorageError::WriteFailed)
}

/// Per-account cache coverage. The account and calendar catalogues are owned elsewhere.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountCache {
    /// When this account's calendars were last fetched.
    #[serde(default)]
    pub fetched_at: Option<i64>,
    /// Calendar IDs that the fetch covered.
    #[serde(default)]
    pub calendar_ids: BTreeSet<String>,
}

/// The whole refresh cache: when it was written, the meetings, and per-account coverage.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEnvelope {
    /// Unix seconds when the payload was fetched.
    pub cached_at: i64,
    /// Cached meetings. Duplicates collapse on load; conflicting duplicates are rejected.
    pub events: Vec<Meeting>,
    /// Per-account coverage. Absent in legacy files and then empty.
    #[serde(default)]
    pub accounts: BTreeMap<String, AccountCache>,
}

impl CacheEnvelope {
    /// Whether this payload is older than [`STALE_AFTER_SECONDS`]. A future timestamp is
    /// never stale.
    pub fn is_stale(&self, now: i64) -> bool {
        now.saturating_sub(self.cached_at) > STALE_AFTER_SECONDS
    }
}

/// The refresh cache file.
#[derive(Clone, Debug)]
pub struct CacheStore {
    file: JsonFile<CacheEnvelope>,
}

impl CacheStore {
    /// Bind the store to `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            file: JsonFile::new(path),
        }
    }

    /// The bound cache file.
    pub fn path(&self) -> &Path {
        self.file.path()
    }

    /// Whether a cache file exists.
    pub fn exists(&self) -> bool {
        self.file.exists()
    }

    /// Read the cache without filtering, after collapsing exact duplicates.
    ///
    /// Conflicting records that share one occurrence identity are rejected, in either
    /// order, so filtering can never conceal a corrupt cache.
    pub fn load_unfiltered(&self) -> Result<Option<CacheEnvelope>, StorageError> {
        let Some(mut envelope) = self.file.load()? else {
            return Ok(None);
        };
        envelope.events = resolved_events(&envelope.events)?;
        Ok(Some(envelope))
    }

    /// Read the cache as it may be used now: settings filters plus the retention window.
    ///
    /// Retention days are clamped to `1...7`; the window always protects the minimum
    /// horizon ahead and the lookback behind. The window is resolved in the host timezone.
    pub fn load(
        &self,
        now: i64,
        retention_days: i64,
        settings: Option<&Preferences>,
    ) -> Result<Option<CacheEnvelope>, StorageError> {
        self.load_in_timezone(now, retention_days, settings, &Local)
    }

    /// [`Self::load`] with an explicit timezone for the calendar-day window.
    pub fn load_in_timezone<Tz: TimeZone>(
        &self,
        now: i64,
        retention_days: i64,
        settings: Option<&Preferences>,
        timezone: &Tz,
    ) -> Result<Option<CacheEnvelope>, StorageError> {
        let Some(envelope) = self.load_unfiltered()? else {
            return Ok(None);
        };
        Ok(Some(Self::retained_snapshot_in_timezone(
            &envelope,
            now,
            retention_days,
            settings,
            timezone,
        )))
    }

    /// Apply settings filters and the retention window to an already loaded envelope.
    ///
    /// The window is resolved in the host timezone.
    pub fn retained_snapshot(
        envelope: &CacheEnvelope,
        now: i64,
        retention_days: i64,
        settings: Option<&Preferences>,
    ) -> CacheEnvelope {
        Self::retained_snapshot_in_timezone(envelope, now, retention_days, settings, &Local)
    }

    /// [`Self::retained_snapshot`] with an explicit timezone for the calendar-day window.
    pub fn retained_snapshot_in_timezone<Tz: TimeZone>(
        envelope: &CacheEnvelope,
        now: i64,
        retention_days: i64,
        settings: Option<&Preferences>,
        timezone: &Tz,
    ) -> CacheEnvelope {
        let mut retained = filtered_snapshot(envelope, settings);
        retained.events =
            retained_events_in_timezone(&retained.events, now, retention_days, timezone);
        retained
    }

    /// The retention window as `(start, end)` in Unix seconds, resolved in the host timezone.
    ///
    /// The end is `retention_days` calendar days after `now`, at least
    /// [`MINIMUM_PROTECTION_HORIZON`] ahead, so a small retention value cannot shrink
    /// protection. A spring-forward day spans 23 hours and an autumn day 25. Tests should
    /// pass a fixed zone to [`Self::retention_window_in_timezone`] so the result does not
    /// depend on the machine running them.
    pub fn retention_window(now: i64, retention_days: i64) -> (i64, i64) {
        Self::retention_window_in_timezone(now, retention_days, &Local)
    }

    /// [`Self::retention_window`] with an explicit timezone.
    ///
    /// The arithmetic is total: timestamps at the representable limits saturate instead of
    /// panicking or wrapping.
    pub fn retention_window_in_timezone<Tz: TimeZone>(
        now: i64,
        retention_days: i64,
        timezone: &Tz,
    ) -> (i64, i64) {
        let days = retention_days.clamp(MIN_RETENTION_DAYS, MAX_RETENTION_DAYS);
        let start = now.saturating_sub(LOOKBACK_SECONDS);
        let calendar_end = calendar_day_end(now, days, timezone)
            .unwrap_or_else(|| now.saturating_add(days * DAY_SECONDS));
        let end = calendar_end.max(now.saturating_add(MINIMUM_PROTECTION_HORIZON));
        (start, end)
    }

    /// Write the cache, filtered by settings and with exact duplicates collapsed.
    ///
    /// Writes are not blocked by a cache that fails to decode: the cache is disposable and
    /// a refresh replaces it. Preferences and reminder state do block (see
    /// `preferences::PreferencesStore`).
    pub fn save(
        &self,
        envelope: &CacheEnvelope,
        settings: Option<&Preferences>,
    ) -> Result<(), StorageError> {
        let mut stored = filtered_snapshot(envelope, settings);
        stored.events = resolved_events(&stored.events)?;
        self.file.save(&stored)
    }

    /// Write a fresh envelope stamped at `now`.
    pub fn save_events(
        &self,
        events: &[Meeting],
        accounts: &BTreeMap<String, AccountCache>,
        settings: Option<&Preferences>,
        now: i64,
    ) -> Result<(), StorageError> {
        self.save(
            &CacheEnvelope {
                cached_at: now,
                events: events.to_vec(),
                accounts: accounts.clone(),
            },
            settings,
        )
    }
}

/// Drop events outside the retention window, resolved in the host timezone.
///
/// A meeting is kept when it ends at or after `now - lookback` and starts at or before the
/// window end, so just-ended and boundary meetings stay visible. Tests should pass a fixed
/// zone to [`retained_events_in_timezone`].
pub fn retained_events(events: &[Meeting], now: i64, retention_days: i64) -> Vec<Meeting> {
    retained_events_in_timezone(events, now, retention_days, &Local)
}

/// [`retained_events`] with an explicit timezone for the calendar-day window.
pub fn retained_events_in_timezone<Tz: TimeZone>(
    events: &[Meeting],
    now: i64,
    retention_days: i64,
    timezone: &Tz,
) -> Vec<Meeting> {
    let (start, end) = CacheStore::retention_window_in_timezone(now, retention_days, timezone);
    events
        .iter()
        .filter(|event| event.end >= start && event.start <= end)
        .cloned()
        .collect()
}

/// Search back to the offset in use immediately before a spring-forward gap.
const MAX_GAP_SEARCH_MINUTES: i64 = 240;

/// The end of the retention window `days` calendar days after `now`, resolved in `timezone`.
///
/// Calendar arithmetic keeps the local wall-clock time, so a spring-forward day spans 23
/// hours and a fall-back day 25. Returns `None` when the instant cannot be represented, and
/// the caller then falls back to fixed 86 400-second days.
fn calendar_day_end<Tz: TimeZone>(now: i64, days: i64, timezone: &Tz) -> Option<i64> {
    let local = DateTime::from_timestamp(now, 0)?.with_timezone(timezone);
    let naive = local
        .naive_local()
        .checked_add_days(Days::new(days as u64))?;
    resolve_local(timezone, naive)
}

/// Turn an intended local wall-clock time into an instant.
///
/// Foundation uses the first occurrence of an ambiguous time and shifts nonexistent
/// times forward by the gap duration (02:30 becomes 03:30 in Berlin).
fn resolve_local<Tz: TimeZone>(timezone: &Tz, naive: NaiveDateTime) -> Option<i64> {
    if let LocalResult::Single(local) | LocalResult::Ambiguous(local, _) =
        timezone.from_local_datetime(&naive)
    {
        return Some(local.timestamp());
    }
    for minutes in 1..=MAX_GAP_SEARCH_MINUTES {
        let candidate = naive.checked_sub_signed(Duration::minutes(minutes))?;
        if let Some(local) = timezone.from_local_datetime(&candidate).earliest() {
            return local.timestamp().checked_add(minutes * 60);
        }
    }
    None
}

fn filtered_snapshot(envelope: &CacheEnvelope, settings: Option<&Preferences>) -> CacheEnvelope {
    let Some(settings) = settings else {
        return envelope.clone();
    };
    let mut filtered = envelope.clone();
    filtered.events.retain(|event| settings.protects(event));
    filtered
        .accounts
        .retain(|account, _| settings.is_account_enabled(account));
    for entry in filtered.accounts.values_mut() {
        entry
            .calendar_ids
            .retain(|calendar| settings.is_calendar_selected(calendar));
    }
    filtered
}

/// The identity one cached occurrence may appear under.
type OccurrenceIdentity = (String, String, String, i64);

fn occurrence_identity(event: &Meeting) -> OccurrenceIdentity {
    (
        event.account.clone(),
        event.calendar.clone(),
        event.id.clone(),
        event.start,
    )
}

/// Collapse exact duplicate occurrences and reject conflicting ones, keeping first-seen
/// order.
fn resolved_events(events: &[Meeting]) -> Result<Vec<Meeting>, StorageError> {
    let mut seen: BTreeMap<OccurrenceIdentity, usize> = BTreeMap::new();
    let mut resolved: Vec<Meeting> = Vec::with_capacity(events.len());
    for event in events {
        let identity = occurrence_identity(event);
        match seen.get(&identity) {
            Some(index) if resolved[*index] != *event => return Err(StorageError::InvalidData),
            Some(_) => {}
            None => {
                seen.insert(identity, resolved.len());
                resolved.push(event.clone());
            }
        }
    }
    Ok(resolved)
}

fn parent_directory(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn temporary_name(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("store");
    let counter = TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".{name}.{}-{counter}.tmp", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
    struct SchedulerState {
        scheduled: Vec<ScheduledSlot>,
        snoozed_until: BTreeMap<String, i64>,
        mode: Mode,
        restored_from_disk: bool,
    }

    #[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
    struct ScheduledSlot {
        id: String,
        fire_at: i64,
        is_snoozed: bool,
    }

    #[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
    #[serde(rename_all = "snake_case")]
    enum Mode {
        Idle,
        Armed,
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let counter = TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "shield-engine-storage-{label}-{}-{counter}",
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

    fn meeting(id: &str, account: &str, calendar: &str, start: i64, end: i64) -> Meeting {
        Meeting {
            id: id.to_string(),
            account: account.to_string(),
            calendar: calendar.to_string(),
            title: format!("Synthetic {id}"),
            start,
            end,
            join_url: None,
        }
    }

    fn local<Tz: TimeZone>(
        timezone: &Tz,
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
    ) -> i64 {
        timezone
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("unambiguous local time")
            .timestamp()
    }

    fn protected_settings() -> Preferences {
        let mut settings = Preferences::default();
        settings.select_calendars(["primary".to_string()]);
        settings
    }

    #[test]
    fn missing_file_reads_as_none() {
        let directory = TempDir::new("missing");
        let store = JsonFile::<CacheEnvelope>::new(directory.join("absent.json"));
        assert_eq!(store.load(), Ok(None));
    }

    #[test]
    fn round_trip_creates_parent_directories() {
        let directory = TempDir::new("round-trip");
        let path = directory.join("nested/deeper/state.json");
        let store = JsonFile::<SchedulerState>::new(&path);
        let state = SchedulerState {
            scheduled: vec![ScheduledSlot {
                id: "one".into(),
                fire_at: 1_000,
                is_snoozed: false,
            }],
            snoozed_until: BTreeMap::from([("one".to_string(), 1_100)]),
            mode: Mode::Armed,
            restored_from_disk: true,
        };

        store.save(&state).expect("save");

        assert!(path.exists());
        assert_eq!(store.load(), Ok(Some(state)));
    }

    #[test]
    #[cfg(unix)]
    fn new_and_replaced_snapshots_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let directory = TempDir::new("private");
        for name in ["preferences.json", "cache.json", "scheduler.json"] {
            let path = directory.join(name);
            for value in [1, 2] {
                write_json_atomic(&path, &value).unwrap();
                let mode = fs::metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o077, 0, "{name} save {value}");
            }
        }
    }

    #[test]
    fn save_replaces_previous_payload_and_leaves_no_temporary_file() {
        let directory = TempDir::new("replace");
        let path = directory.join("state.json");
        let store = JsonFile::<SchedulerState>::new(&path);
        let mut state = SchedulerState {
            scheduled: Vec::new(),
            snoozed_until: BTreeMap::new(),
            mode: Mode::Idle,
            restored_from_disk: false,
        };
        store.save(&state).expect("first save");

        state.mode = Mode::Armed;
        store.save(&state).expect("second save");

        assert_eq!(store.load(), Ok(Some(state)));
        let entries: Vec<_> = fs::read_dir(&directory.path)
            .expect("read directory")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("state.json")]);
    }

    #[test]
    fn corrupt_payload_is_reported_and_left_untouched() {
        let directory = TempDir::new("corrupt");
        let path = directory.join("settings.json");
        let corrupt = b"{\"default_lead_time\":";
        fs::write(&path, corrupt).expect("seed corrupt file");

        let store = JsonFile::<Preferences>::new(&path);

        assert_eq!(store.load(), Err(StorageError::InvalidData));
        assert_eq!(fs::read(&path).expect("file"), corrupt);
    }

    #[test]
    fn unreadable_source_is_a_read_failure() {
        let directory = TempDir::new("unreadable");
        let path = directory.join("directory-instead-of-file");
        fs::create_dir_all(&path).expect("directory");

        let store = JsonFile::<Preferences>::new(&path);

        assert_eq!(store.load(), Err(StorageError::ReadFailed));
    }

    #[test]
    fn unsupported_value_never_damages_the_stored_payload() {
        let directory = TempDir::new("encode-failure");
        let path = directory.join("state.json");
        let valid = SchedulerState {
            scheduled: Vec::new(),
            snoozed_until: BTreeMap::new(),
            mode: Mode::Idle,
            restored_from_disk: false,
        };
        JsonFile::new(&path).save(&valid).expect("valid save");
        let original = fs::read(&path).expect("original bytes");

        let unsupported = BTreeMap::from([((1_u8, 2_u8), 3_u8)]);
        let result = JsonFile::<BTreeMap<(u8, u8), u8>>::new(&path).save(&unsupported);

        assert_eq!(result, Err(StorageError::WriteFailed));
        assert_eq!(fs::read(&path).expect("unchanged bytes"), original);
        assert_eq!(
            JsonFile::<SchedulerState>::new(&path).load(),
            Ok(Some(valid))
        );
    }

    #[test]
    fn cache_retains_lookback_and_the_minimum_protection_horizon() {
        let now = 1_000_000;
        let events = [
            meeting("just-ended", "a", "primary", now - 7_300, now - 7_200),
            meeting("too-old", "a", "primary", now - 9_000, now - 7_201),
            meeting("horizon-edge", "a", "primary", now + 3_600, now + 86_400),
            meeting("beyond-horizon", "a", "primary", now + 86_401, now + 90_000),
        ];

        let retained = retained_events_in_timezone(&events, now, 1, &chrono::Utc);

        assert_eq!(
            retained
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            vec!["just-ended", "horizon-edge"]
        );
    }

    #[test]
    fn retention_days_are_clamped_to_the_supported_range() {
        let now = 1_000_000;
        let timezone = chrono::Utc;

        assert_eq!(
            CacheStore::retention_window_in_timezone(now, 0, &timezone),
            (now - LOOKBACK_SECONDS, now + DAY_SECONDS)
        );
        assert_eq!(
            CacheStore::retention_window_in_timezone(now, 3, &timezone),
            (now - LOOKBACK_SECONDS, now + 3 * DAY_SECONDS)
        );
        assert_eq!(
            CacheStore::retention_window_in_timezone(now, 99, &timezone),
            (now - LOOKBACK_SECONDS, now + 7 * DAY_SECONDS)
        );
    }

    #[test]
    fn the_default_window_is_resolved_in_the_host_timezone() {
        let now = 1_000_000;

        assert_eq!(
            CacheStore::retention_window(now, 3),
            CacheStore::retention_window_in_timezone(now, 3, &Local)
        );
        assert_eq!(
            retained_events(&[meeting("one", "a", "primary", now, now + 60)], now, 3),
            retained_events_in_timezone(
                &[meeting("one", "a", "primary", now, now + 60)],
                now,
                3,
                &Local
            )
        );
    }

    #[test]
    fn timestamp_arithmetic_is_total_at_the_representable_limits() {
        let timezone = chrono::Utc;
        let extremes = [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 1, i64::MAX];

        for now in extremes {
            let (start, end) = CacheStore::retention_window_in_timezone(now, 7, &timezone);
            assert!(start <= end, "window must be ordered for now={now}");
            assert!(
                end >= now.saturating_add(MINIMUM_PROTECTION_HORIZON),
                "window must keep the protection floor for now={now}"
            );

            let (local_start, local_end) = CacheStore::retention_window(now, 7);
            assert!(
                local_start <= local_end,
                "host window must be ordered for now={now}"
            );

            let events = [meeting("edge", "a", "primary", now, now.saturating_add(60))];
            let _ = retained_events_in_timezone(&events, now, 7, &timezone);
            let _ = retained_events(&events, now, 7);

            let envelope = CacheEnvelope {
                cached_at: now,
                ..CacheEnvelope::default()
            };
            let _ = envelope.is_stale(now);
        }
    }

    #[test]
    fn a_spring_forward_day_spans_twenty_three_hours() {
        let timezone = chrono_tz::Europe::Berlin;
        let now = local(&timezone, 2026, 3, 28, 12, 0);

        let (start, end) = CacheStore::retention_window_in_timezone(now, 2, &timezone);

        assert_eq!(start, now - LOOKBACK_SECONDS);
        assert_eq!(end, local(&timezone, 2026, 3, 30, 12, 0));
        assert_eq!(end - now, 47 * 60 * 60);
        assert!(end < now + 2 * DAY_SECONDS);
    }

    #[test]
    fn a_fall_back_day_spans_twenty_five_hours() {
        let timezone = chrono_tz::Europe::Berlin;
        let now = local(&timezone, 2026, 10, 24, 12, 0);

        let (_, end) = CacheStore::retention_window_in_timezone(now, 2, &timezone);

        assert_eq!(end, local(&timezone, 2026, 10, 26, 12, 0));
        assert_eq!(end - now, 49 * 60 * 60);
        assert!(end > now + 2 * DAY_SECONDS);
    }

    #[test]
    fn a_southern_hemisphere_fall_back_day_spans_twenty_five_hours() {
        let timezone = chrono_tz::Australia::Sydney;
        let now = local(&timezone, 2026, 4, 4, 12, 0);

        let (_, end) = CacheStore::retention_window_in_timezone(now, 2, &timezone);

        assert_eq!(end, local(&timezone, 2026, 4, 6, 12, 0));
        assert_eq!(end - now, 49 * 60 * 60);
    }

    #[test]
    fn a_window_end_inside_a_spring_forward_gap_preserves_minutes_like_foundation() {
        use chrono::Timelike;

        let timezone = chrono_tz::Europe::Berlin;
        let now = local(&timezone, 2026, 3, 27, 2, 30);

        let (_, end) = CacheStore::retention_window_in_timezone(now, 2, &timezone);

        assert_eq!(end - now, 48 * 60 * 60);
        let resolved = DateTime::from_timestamp(end, 0)
            .expect("representable instant")
            .with_timezone(&timezone);
        assert_eq!((resolved.hour(), resolved.minute()), (3, 30));
    }

    #[test]
    fn calendar_day_windows_match_the_foundation_oracle() {
        // Expected instants were recorded from Foundation's
        // `Calendar.date(byAdding: .day, ...)` plus the protection floor on macOS in this
        // audit. Each row covers one daylight-saving shape.
        let cases = [
            (
                chrono_tz::Europe::Berlin,
                1_774_695_600,
                2,
                1_774_864_800,
                169_200,
                "spring normal: 47 h",
            ),
            (
                chrono_tz::Europe::Berlin,
                1_774_695_600,
                1,
                1_774_782_000,
                86_400,
                "spring: 1 calendar day floored to 24 h",
            ),
            (
                chrono_tz::Europe::Berlin,
                1_774_575_000,
                2,
                1_774_747_800,
                172_800,
                "spring gap: 02:30 becomes 03:30",
            ),
            (
                chrono_tz::Europe::Berlin,
                1_792_836_000,
                2,
                1_793_012_400,
                176_400,
                "fall normal: 49 h",
            ),
            (
                chrono_tz::Europe::Berlin,
                1_792_715_400,
                2,
                1_792_888_200,
                172_800,
                "fall ambiguous: earlier occurrence",
            ),
            (
                chrono_tz::America::New_York,
                1_772_902_800,
                2,
                1_773_072_000,
                169_200,
                "US spring normal: 47 h",
            ),
            (
                chrono_tz::Australia::Lord_Howe,
                1_790_869_500,
                2,
                1_791_042_300,
                172_800,
                "30 minute gap: 02:15 becomes 02:45",
            ),
            (
                chrono_tz::Australia::Sydney,
                1_775_264_400,
                2,
                1_775_440_800,
                176_400,
                "southern fall normal: 49 h",
            ),
            (
                chrono_tz::Asia::Kolkata,
                1_774_679_400,
                2,
                1_774_852_200,
                172_800,
                "no DST: 48 h",
            ),
        ];

        for (timezone, now, days, expected_end, expected_delta, label) in cases {
            let (start, end) = CacheStore::retention_window_in_timezone(now, days, &timezone);
            assert_eq!(start, now - LOOKBACK_SECONDS, "{label}: lookback start");
            assert_eq!(end, expected_end, "{label}: window end");
            assert_eq!(end - now, expected_delta, "{label}: window length");
        }
    }

    #[test]
    fn a_half_hour_gap_shifts_the_window_end_by_the_gap() {
        use chrono::Timelike;

        let timezone = chrono_tz::Australia::Lord_Howe;
        let now = local(&timezone, 2026, 10, 2, 2, 15);

        let (_, end) = CacheStore::retention_window_in_timezone(now, 2, &timezone);

        assert_eq!(end - now, 48 * 60 * 60);
        let resolved = DateTime::from_timestamp(end, 0)
            .expect("representable instant")
            .with_timezone(&timezone);
        assert_eq!((resolved.hour(), resolved.minute()), (2, 45));
    }

    #[test]
    fn calendar_day_windows_stay_near_their_nominal_length() {
        let zones = [
            chrono_tz::Europe::Berlin,
            chrono_tz::Europe::London,
            chrono_tz::America::New_York,
            chrono_tz::Australia::Sydney,
            chrono_tz::Australia::Lord_Howe,
            chrono_tz::Pacific::Auckland,
            chrono_tz::Asia::Kolkata,
        ];
        let year_start = DateTime::from_timestamp(local(&chrono::Utc, 2026, 1, 1, 0, 0), 0)
            .expect("year start")
            .timestamp();
        let step = 6 * 60 * 60;

        for timezone in zones {
            let mut now = year_start;
            while now < year_start + 365 * DAY_SECONDS {
                let mut previous_end = i64::MIN;
                for days in 1..=7 {
                    let (_, end) = CacheStore::retention_window_in_timezone(now, days, &timezone);
                    let nominal = now + days * DAY_SECONDS;
                    assert!(
                        end >= now + MINIMUM_PROTECTION_HORIZON,
                        "{timezone:?} now={now} days={days}: protection floor"
                    );
                    assert!(
                        end <= nominal + 2 * 60 * 60,
                        "{timezone:?} now={now} days={days}: longer than the zone can justify"
                    );
                    assert!(
                        end > previous_end,
                        "{timezone:?} now={now}: more days must not end earlier"
                    );
                    previous_end = end;
                }
                now += step;
            }
        }
    }

    #[test]
    fn a_daylight_saving_window_keeps_the_meeting_on_its_calendar_boundary() {
        let timezone = chrono_tz::Europe::Berlin;
        let now = local(&timezone, 2026, 10, 24, 12, 0);
        let (_, end) = CacheStore::retention_window_in_timezone(now, 2, &timezone);
        let at_boundary = meeting("at-boundary", "a", "primary", end, end + 600);
        let after_boundary = meeting("after-boundary", "a", "primary", end + 1, end + 600);

        let retained =
            retained_events_in_timezone(&[at_boundary, after_boundary], now, 2, &timezone);

        assert_eq!(
            retained
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            vec!["at-boundary"]
        );
    }

    #[test]
    fn cache_is_stale_only_after_a_full_day() {
        let now = 1_000_000;
        let envelope = |cached_at| CacheEnvelope {
            cached_at,
            ..CacheEnvelope::default()
        };

        assert!(!envelope(now - STALE_AFTER_SECONDS).is_stale(now));
        assert!(envelope(now - STALE_AFTER_SECONDS - 1).is_stale(now));
        assert!(!envelope(now + 60).is_stale(now));
    }

    #[test]
    fn cache_save_keeps_only_protected_accounts_and_calendars() {
        let directory = TempDir::new("cache-isolation");
        let store = CacheStore::new(directory.join("event-cache.json"));
        let mut settings = protected_settings();
        settings
            .disabled_google_account_ids
            .insert("disabled".to_string());
        let selected = meeting("selected", "enabled", "primary", 1_000, 1_600);
        let unchecked = meeting("unchecked", "enabled", "secondary", 1_000, 1_600);
        let disabled = meeting("disabled", "disabled", "primary", 1_000, 1_600);
        let accounts = BTreeMap::from([
            (
                "enabled".to_string(),
                AccountCache {
                    fetched_at: Some(990),
                    calendar_ids: BTreeSet::from(["primary".to_string(), "secondary".to_string()]),
                },
            ),
            (
                "disabled".to_string(),
                AccountCache {
                    fetched_at: Some(990),
                    calendar_ids: BTreeSet::from(["primary".to_string()]),
                },
            ),
        ]);

        store
            .save_events(
                &[selected.clone(), unchecked, disabled],
                &accounts,
                Some(&settings),
                1_000,
            )
            .expect("save");

        let raw: CacheEnvelope =
            serde_json::from_slice(&fs::read(store.path()).expect("bytes")).expect("decode");
        assert_eq!(raw.events, vec![selected.clone()]);
        assert_eq!(raw.accounts.len(), 1);
        assert_eq!(
            raw.accounts["enabled"].calendar_ids,
            BTreeSet::from(["primary".to_string()])
        );
        let loaded = store
            .load(1_000, 1, Some(&settings))
            .expect("load")
            .expect("present");
        assert_eq!(loaded.events, vec![selected]);
    }

    #[test]
    fn cache_load_filters_a_legacy_file_without_rewriting_it() {
        let directory = TempDir::new("cache-legacy");
        let store = CacheStore::new(directory.join("event-cache.json"));
        let mut settings = protected_settings();
        settings
            .disabled_google_account_ids
            .insert("disabled".to_string());
        let selected = meeting("selected", "enabled", "primary", 1_000, 1_600);
        let unchecked = meeting("unchecked", "enabled", "secondary", 1_000, 1_600);
        let disabled = meeting("disabled", "disabled", "primary", 1_000, 1_600);
        let legacy = CacheEnvelope {
            cached_at: 990,
            events: vec![selected.clone(), unchecked, disabled],
            accounts: BTreeMap::new(),
        };
        fs::write(
            store.path(),
            serde_json::to_vec(&legacy).expect("encode fixture"),
        )
        .expect("write fixture");
        let original = fs::read(store.path()).expect("original bytes");

        let loaded = store
            .load(1_000, 1, Some(&settings))
            .expect("load")
            .expect("present");

        assert_eq!(loaded.events, vec![selected]);
        assert_eq!(loaded.cached_at, 990);
        assert_eq!(fs::read(store.path()).expect("bytes"), original);
    }

    #[test]
    fn cache_collapses_exact_duplicates() {
        let directory = TempDir::new("cache-dedupe");
        let store = CacheStore::new(directory.join("event-cache.json"));
        let event = meeting("same", "a", "primary", 1_000, 1_600);
        store
            .save_events(
                &[event.clone(), event.clone(), event.clone()],
                &BTreeMap::new(),
                None,
                1_000,
            )
            .expect("save");

        let loaded = store.load_unfiltered().expect("load").expect("present");

        assert_eq!(loaded.events, vec![event]);
    }

    #[test]
    fn cache_rejects_conflicting_records_in_either_order() {
        for reversed in [false, true] {
            let directory = TempDir::new("cache-conflict");
            let store = CacheStore::new(directory.join("event-cache.json"));
            let event = meeting("same", "a", "primary", 1_000, 1_600);
            let mut conflicting = event.clone();
            conflicting.title = "Synthetic changed title".into();
            let events = if reversed {
                vec![conflicting, event]
            } else {
                vec![event, conflicting]
            };
            fs::write(
                store.path(),
                serde_json::to_vec(&CacheEnvelope {
                    cached_at: 990,
                    events,
                    accounts: BTreeMap::new(),
                })
                .expect("encode fixture"),
            )
            .expect("write fixture");
            let original = fs::read(store.path()).expect("original bytes");

            assert_eq!(store.load_unfiltered(), Err(StorageError::InvalidData));
            assert_eq!(store.load(1_000, 1, None), Err(StorageError::InvalidData));
            assert_eq!(fs::read(store.path()).expect("bytes"), original);
        }
    }

    #[test]
    fn cache_rejects_conflicts_before_filtering_can_hide_them() {
        let directory = TempDir::new("cache-hidden-conflict");
        let store = CacheStore::new(directory.join("event-cache.json"));
        let event = meeting("same", "disabled", "primary", 1_000, 1_600);
        let mut conflicting = event.clone();
        conflicting.end = 1_601;
        fs::write(
            store.path(),
            serde_json::to_vec(&CacheEnvelope {
                cached_at: 990,
                events: vec![event, conflicting],
                accounts: BTreeMap::new(),
            })
            .expect("encode fixture"),
        )
        .expect("write fixture");
        let mut settings = protected_settings();
        settings
            .disabled_google_account_ids
            .insert("disabled".to_string());

        assert_eq!(
            store.load(1_000, 1, Some(&settings)),
            Err(StorageError::InvalidData)
        );
    }

    #[test]
    fn cache_keeps_distinct_accounts_and_calendars_apart() {
        let directory = TempDir::new("cache-scopes");
        let store = CacheStore::new(directory.join("event-cache.json"));
        let first = meeting("shared-id", "one", "primary", 1_000, 1_600);
        let second = Meeting {
            account: "two".into(),
            ..first.clone()
        };
        let third = Meeting {
            calendar: "secondary".into(),
            ..first.clone()
        };
        let mut settings = Preferences::default();
        settings.select_calendars(["primary".to_string(), "secondary".to_string()]);

        store
            .save_events(
                &[first.clone(), second.clone(), third.clone()],
                &BTreeMap::new(),
                Some(&settings),
                1_000,
            )
            .expect("save");
        let loaded = store
            .load(1_000, 1, Some(&settings))
            .expect("load")
            .expect("present");

        assert_eq!(loaded.events, vec![first, second, third]);
    }

    #[test]
    fn cache_rejects_a_payload_without_a_stamp() {
        let directory = TempDir::new("cache-no-stamp");
        let store = CacheStore::new(directory.join("event-cache.json"));
        fs::write(store.path(), b"{\"events\":[]}").expect("seed");

        assert_eq!(store.load_unfiltered(), Err(StorageError::InvalidData));
    }

    #[test]
    fn generic_values_round_trip_including_scheduler_state() {
        let directory = TempDir::new("scheduler");
        let path = directory.join("scheduler.json");
        let state = SchedulerState {
            scheduled: vec![
                ScheduledSlot {
                    id: "one".into(),
                    fire_at: 880,
                    is_snoozed: false,
                },
                ScheduledSlot {
                    id: "two".into(),
                    fire_at: 950,
                    is_snoozed: true,
                },
            ],
            snoozed_until: BTreeMap::from([("two".to_string(), 950)]),
            mode: Mode::Armed,
            restored_from_disk: true,
        };

        JsonFile::new(&path).save(&state).expect("save");

        assert_eq!(
            JsonFile::<SchedulerState>::new(&path).load(),
            Ok(Some(state))
        );
    }

    #[test]
    fn the_scheduler_keeps_a_dismissal_across_a_file_round_trip() {
        let directory = TempDir::new("scheduler-file");
        let path = directory.join("scheduler.json");
        let meeting = meeting("shared-id", "one", "primary", 1_000, 1_600);
        let mut scheduler = crate::scheduler::Scheduler::default();
        scheduler.reconcile(std::slice::from_ref(&meeting), 700, 120);
        assert_eq!(scheduler.due(880), vec![meeting.clone()]);
        scheduler.dismiss(&meeting);
        assert!(scheduler.due(880).is_empty());

        JsonFile::new(&path).save(&scheduler).expect("save");

        let mut restored: crate::scheduler::Scheduler =
            JsonFile::new(&path).load().expect("load").expect("present");
        restored.reconcile(&[meeting], 700, 120);
        assert!(restored.due(880).is_empty());
    }
}
