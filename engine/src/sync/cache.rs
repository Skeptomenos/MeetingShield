//! The refresh cache: one account's last accepted fetch, kept for offline recovery
//! and written without private prose.
//!
//! Swift reference: `EventCacheEnvelope`, `CalendarAccountCache`, `EventCacheStore`
//! and the fallback half of `RefreshCoordinator`.
//!
//! # Layout
//!
//! A [`Snapshot`] is one account's fetch result: its calendar catalogue, its mapped
//! events, the time the fetch succeeded, the calendars the fetch actually covered, and
//! the coverage window. [`SyncCache`] addresses snapshots by account and persists them
//! as one JSON document through [`crate::storage::JsonFile`], so a write is atomic and
//! the file is owner-only on Unix.
//!
//! # Selection and coverage (Swift parity)
//!
//! [`fallback`] answers one question: what may this cache still claim for this account?
//! Return the intersection of selected and covered calendars inside the valid window.
//! The coordinator reports any uncovered selections independently.
//!
//! Two cases are not failures. A snapshot that is covered but empty yields `Some` with no
//! events, so a valid empty cache stays distinct from an unavailable one. An account with
//! a calendar catalogue but no selected calendar within it also yields `Some` that claims
//! nothing: the owner chose not to protect any of those calendars, which is silent by
//! design rather than a coverage gap.
//!
//! # Privacy
//!
//! A stored event is a privacy copy (Swift `privacyPreservingCacheCopy`): the
//! description is dropped, the location survives only when it carries a join URL, and
//! the join links stay explicit so they outlive the text they came from.
//! [`SyncCache::save`] is the single writer and applies that filter to every event, so no
//! write path can bypass it. The in-memory snapshot keeps the description because the
//! rule engine reads it before the next save; a snapshot read back from disk never has
//! one.
//!
//! # Known gaps
//!
//! Coalescing refreshes, per-account failure counts and status messages belong to the
//! coordinator. The cache keeps no `isFromCache` flag because [`crate::sync`] builds the
//! view, and no dismissal state because [`crate::scheduler::Scheduler`] owns it. An
//! account that really has no calendars at all is indistinguishable from one whose
//! catalogue was never fetched, so it is treated as unavailable.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::calendar::{GoogleCalendarSummary, NormalizedEvent};
use crate::links;
use crate::preferences::Preferences;
use crate::storage::{JsonFile, StorageError};

use super::Window;

/// One account's last accepted fetch.
///
/// The account is the [`SyncCache`] key rather than a field, so a snapshot cannot
/// disagree with the account it is filed under.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Every calendar the account reported when the fetch succeeded.
    pub calendars: Vec<GoogleCalendarSummary>,
    /// The mapped events the account returned for the coverage window.
    pub events: Vec<NormalizedEvent>,
    /// Unix seconds when the fetch succeeded. A fallback never renews it.
    pub fetched_at: i64,
    /// Calendar IDs the fetch returned data for.
    pub covered: BTreeSet<String>,
    /// The window the fetch asked for.
    pub window: Window,
}

impl Snapshot {
    /// The copy that may be written to disk and shown after a restart.
    fn privacy_preserving(&self) -> Snapshot {
        Snapshot {
            calendars: self.calendars.clone(),
            events: self.events.iter().map(privacy_copy).collect(),
            fetched_at: self.fetched_at,
            covered: self.covered.clone(),
            window: self.window,
        }
    }
}

/// The account-addressed refresh cache.
///
/// Only [`SyncCache::insert`] puts a snapshot in, and it drops records that do not
/// belong to the account key. [`SyncCache::load`] enforces the same scoping, so a
/// hand-edited file cannot mix accounts and a save/load round trip cannot reject its own
/// writes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SyncCache {
    accounts: BTreeMap<String, Snapshot>,
}

impl SyncCache {
    /// The snapshot for `account`, if the cache holds one.
    pub fn get(&self, account: &str) -> Option<&Snapshot> {
        self.accounts.get(account)
    }

    /// Every `(account, snapshot)` in the cache, in account order.
    ///
    /// A single owner of the merged cache needs to read what it is about to write
    /// without cloning the whole document first.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Snapshot)> {
        self.accounts.iter()
    }

    /// File `snapshot` under `account`, keeping only that account's records.
    ///
    /// Calendars, events and covered IDs that name another account are dropped. This is
    /// the only way into the cache, so the scoping [`Self::load`] requires always holds
    /// for a document this build wrote.
    pub fn insert(&mut self, account: String, snapshot: Snapshot) {
        let prefix = format!("{account}::");
        let mut snapshot = snapshot;
        snapshot
            .calendars
            .retain(|calendar| calendar.account == account);
        snapshot.events.retain(|event| event.account == account);
        snapshot
            .covered
            .retain(|calendar| calendar.starts_with(&prefix));
        self.accounts.insert(account, snapshot);
    }

    /// Drop every account outside `enabled`, so a removed account keeps no data.
    pub fn retain_accounts(&mut self, enabled: &BTreeSet<String>) {
        self.accounts.retain(|account, _| enabled.contains(account));
    }

    /// Atomically replace the cache file at `path` with a privacy copy of every snapshot.
    ///
    /// The payload is encoded before the file system is touched, so a failed write leaves
    /// the previous cache intact.
    pub fn save(&self, path: &Path) -> Result<(), StorageError> {
        let stored = SyncCache {
            accounts: self
                .accounts
                .iter()
                .map(|(account, snapshot)| (account.clone(), snapshot.privacy_preserving()))
                .collect(),
        };
        JsonFile::new(path).save(&stored)
    }

    /// Read the cache at `path`. A missing file is an empty cache.
    ///
    /// A file that cannot be decoded, or whose contents contradict their own account
    /// scoping, is [`StorageError::InvalidData`] and is left untouched. The caller then
    /// has no fallback and must say so rather than claim a cache it does not have.
    pub fn load(path: &Path) -> Result<Self, StorageError> {
        let Some(mut cache) = JsonFile::<SyncCache>::new(path).load()? else {
            return Ok(SyncCache::default());
        };
        cache.validate()?;
        Ok(cache)
    }

    /// Reject a file that mixes accounts, contradicts its own coverage, or holds two
    /// different records for one occurrence.
    fn validate(&mut self) -> Result<(), StorageError> {
        for (account, snapshot) in &mut self.accounts {
            let prefix = format!("{account}::");
            let scoped = snapshot.window.start <= snapshot.window.end
                && snapshot
                    .calendars
                    .iter()
                    .all(|calendar| calendar.account == *account)
                && snapshot
                    .events
                    .iter()
                    .all(|event| event.account == *account)
                && snapshot
                    .covered
                    .iter()
                    .all(|calendar| calendar.starts_with(&prefix));
            if !scoped {
                return Err(StorageError::InvalidData);
            }
            snapshot.events = resolved_events(&snapshot.events)?;
        }
        Ok(())
    }
}

/// The recovery view for one account, or `None` when the cache cannot back it.
///
/// Returns `None` when:
///
/// * the account name is empty or the account is disabled;
/// * the selection is nonempty but the fetch covered none of it;
/// * the requested `window` and the stored coverage window do not intersect around
///   `now`, that is the request does not reach beyond `now` or the stored window has
///   expired.
///
/// With no selected calendar inside the account's catalogue the result claims nothing:
/// `Some`, no calendars, no events, and the stored window, because nothing is asserted
/// about it. An empty catalogue with nothing selected is `None` instead, because the
/// cache cannot show that the account has anything to protect.
///
/// Otherwise every returned event belongs to `account`, sits on a selected covered
/// calendar, is not cancelled, and lies inside the intersected window, end included.
/// The result keeps [`Snapshot::fetched_at`] and reports the intersected window as the
/// coverage the cache can still claim. Events are passed through unchanged: this is the
/// live view, and [`SyncCache::save`] is where private text is dropped.
pub fn fallback(
    snapshot: &Snapshot,
    account: &str,
    prefs: &Preferences,
    window: Window,
    now: i64,
) -> Option<Snapshot> {
    if account.is_empty() || !prefs.is_account_enabled(account) {
        return None;
    }
    let selected = selected_calendars(snapshot, account, prefs);
    if selected.is_empty() {
        if snapshot.calendars.is_empty() {
            return None;
        }
        return Some(Snapshot {
            calendars: Vec::new(),
            events: Vec::new(),
            fetched_at: snapshot.fetched_at,
            covered: BTreeSet::new(),
            window: snapshot.window,
        });
    }
    let covered: BTreeSet<String> = selected
        .intersection(&snapshot.covered)
        .filter(|id| {
            !snapshot.calendars.iter().any(|calendar| {
                calendar.id == id.as_str() && calendar.access_role.as_deref() == Some("none")
            })
        })
        .cloned()
        .collect();
    if covered.is_empty() {
        return None;
    }
    let claimable = Window {
        start: snapshot.window.start.max(window.start),
        end: snapshot.window.end.min(window.end),
    };
    if claimable.start > claimable.end || claimable.start > now || now >= claimable.end {
        return None;
    }
    let calendars = snapshot
        .calendars
        .iter()
        .filter(|calendar| calendar.account == account)
        .filter(|calendar| covered.contains(&calendar.id))
        .cloned()
        .collect();
    let events = snapshot
        .events
        .iter()
        .filter(|event| event.account == account)
        .filter(|event| !event.is_cancelled())
        .filter(|event| covered.contains(&event.calendar))
        .filter(|event| event.end >= claimable.start && event.start <= claimable.end)
        .cloned()
        .collect();
    Some(Snapshot {
        calendars,
        events,
        fetched_at: snapshot.fetched_at,
        covered,
        window: claimable,
    })
}

/// The calendars this account's settings select, whether or not the cache saw them.
///
/// The candidates are everything the cache can name for the account plus the IDs the
/// settings name, because a selected calendar the last fetch did not return is still a
/// selection: its absence is a coverage gap, not an empty selection.
fn selected_calendars(snapshot: &Snapshot, account: &str, prefs: &Preferences) -> BTreeSet<String> {
    let prefix = format!("{account}::");
    let mut candidates: BTreeSet<String> = snapshot.covered.iter().cloned().collect();
    candidates.extend(
        snapshot
            .calendars
            .iter()
            .map(|calendar| calendar.id.clone()),
    );
    candidates.extend(prefs.selected_calendar_ids().iter().cloned());
    if let Some(defaults) = &prefs.provider_default_calendar_ids {
        candidates.extend(defaults.iter().cloned());
    }
    candidates
        .into_iter()
        .filter(|calendar| calendar.starts_with(&prefix) && prefs.is_calendar_selected(calendar))
        .collect()
}

/// Swift `privacyPreservingCacheCopy`: no prose, links that outlive it.
///
/// The description goes, the location stays only when it carries a join URL, and every
/// link that was detectable is stored explicitly so a join URL found in the description
/// survives the description. The copy is idempotent.
fn privacy_copy(event: &NormalizedEvent) -> NormalizedEvent {
    let mut copy = event.clone();
    copy.description = None;
    copy.conference_links = event.links();
    copy.location = event
        .location
        .as_deref()
        .filter(|location| links::text_contains_url(location))
        .map(str::to_string);
    copy
}

/// Collapse exact duplicate occurrences and reject conflicting ones, keeping first-seen
/// order.
///
/// Two records for one occurrence may only differ by being the same record. Picking
/// either would let a corrupt cache decide which meeting the owner is warned about, so a
/// conflict fails the whole file instead.
fn resolved_events(events: &[NormalizedEvent]) -> Result<Vec<NormalizedEvent>, StorageError> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut resolved: Vec<NormalizedEvent> = Vec::with_capacity(events.len());
    for event in events {
        let identity = event.occurrence_id();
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::calendar::{Busy, EventStatus, EventType, Rsvp};
    use crate::links::{LinkKind, LinkSource, MeetingLink};

    const NOW: i64 = 1_800_000_000;
    const LOOKBACK: i64 = 2 * 60 * 60;
    const HORIZON: i64 = 24 * 60 * 60;

    static TEMPORARY_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let counter = TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "shield-sync-cache-{label}-{}-{counter}",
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

    fn request_window() -> Window {
        Window {
            start: NOW - LOOKBACK,
            end: NOW + HORIZON,
        }
    }

    fn calendar(account: &str, source: &str) -> GoogleCalendarSummary {
        GoogleCalendarSummary {
            id: format!("{account}::{source}"),
            source_calendar_id: source.to_string(),
            account: account.to_string(),
            account_display_name: format!("{account} display"),
            display_name: source.to_string(),
            is_primary: source == "primary",
            is_selected: true,
            color_hex: None,
            access_role: None,
        }
    }

    fn event(account: &str, source: &str, id: &str, start: i64, end: i64) -> NormalizedEvent {
        NormalizedEvent {
            id: id.to_string(),
            account: account.to_string(),
            calendar: format!("{account}::{source}"),
            title: format!("Synthetic {id}"),
            start,
            end,
            time_zone: Some("Europe/Berlin".into()),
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

    fn snapshot(account: &str, events: Vec<NormalizedEvent>) -> Snapshot {
        Snapshot {
            calendars: vec![calendar(account, "primary")],
            events,
            fetched_at: NOW,
            covered: BTreeSet::from([format!("{account}::primary")]),
            window: request_window(),
        }
    }

    fn selecting(calendar_ids: &[&str]) -> Preferences {
        let mut prefs = Preferences::default();
        prefs.select_calendars(calendar_ids.iter().map(|id| id.to_string()));
        prefs
    }

    fn cached(cache: &SyncCache, account: &str) -> Snapshot {
        cache.get(account).expect("cached account").clone()
    }

    fn write_snapshot(path: &Path, account: &str, snapshot: &Snapshot) {
        let cache = BTreeMap::from([(account.to_string(), snapshot.clone())]);
        fs::write(path, serde_json::to_vec(&cache).expect("encode fixture"))
            .expect("write fixture");
    }

    fn write_cache(path: &Path, account: &str, events: Vec<NormalizedEvent>) {
        write_snapshot(path, account, &snapshot(account, events));
    }

    // --- persistence -----------------------------------------------------

    #[test]
    fn a_missing_file_loads_as_an_empty_cache() {
        let directory = TempDir::new("missing");

        let loaded = SyncCache::load(&directory.join("absent.json")).expect("an empty cache");

        assert_eq!(loaded, SyncCache::default());
        assert!(loaded.get("one").is_none());
    }

    #[test]
    fn a_saved_cache_round_trips_per_account() {
        let directory = TempDir::new("round-trip");
        let path = directory.join("nested/cache.json");
        let mut cache = SyncCache::default();
        let first = snapshot("one", vec![event("one", "primary", "a", NOW, NOW + 600)]);
        let second = snapshot("two", vec![event("two", "primary", "b", NOW, NOW + 600)]);
        cache.insert("one".into(), first.clone());
        cache.insert("two".into(), second.clone());

        cache.save(&path).expect("save");
        let loaded = SyncCache::load(&path).expect("load");

        assert_eq!(loaded, cache);
        assert_eq!(loaded.get("one"), Some(&first));
        assert_eq!(loaded.get("two"), Some(&second));
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temporary_file() {
        let directory = TempDir::new("atomic");

        for value in 1..=2 {
            let mut cache = SyncCache::default();
            cache.insert(
                "one".into(),
                snapshot(
                    "one",
                    vec![event("one", "primary", &format!("e{value}"), NOW, NOW + 60)],
                ),
            );
            cache.save(&directory.join("cache.json")).expect("save");
        }

        let entries: Vec<_> = fs::read_dir(&directory.path)
            .expect("read directory")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("cache.json")]);
    }

    #[test]
    fn private_prose_never_reaches_the_file() {
        let directory = TempDir::new("privacy");
        let path = directory.join("cache.json");
        let prose = "synthetic-private-description-canary";
        let mut meeting = event("one", "primary", "private", NOW, NOW + 600);
        meeting.description = Some(format!(
            "Call the venue on 030-000000. {prose} https://zoom.us/j/123"
        ));
        meeting.location = Some(format!("Room 4, ask for {prose}"));
        meeting.meeting_room = Some("BER - R99 - Boardroom".into());
        meeting.conference_links = vec![MeetingLink::new(
            "https://meet.google.com/abc-defg-hij",
            LinkKind::GoogleMeet,
            LinkSource::ConferenceMetadata,
        )
        .expect("link")];
        let mut linked_room = event("one", "primary", "url-location", NOW, NOW + 900);
        linked_room.location = Some("Room 5 https://teams.microsoft.com/l/meetup-join/1".into());
        let mut cache = SyncCache::default();
        cache.insert("one".into(), snapshot("one", vec![meeting, linked_room]));

        cache.save(&path).expect("save");

        let bytes = fs::read(&path).expect("bytes");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(prose),
            "private prose reached the cache file"
        );
        let stored = cached(&SyncCache::load(&path).expect("load"), "one");
        assert_eq!(stored.events[0].description, None);
        assert_eq!(stored.events[0].location, None);
        assert_eq!(
            stored.events[0].meeting_room.as_deref(),
            Some("BER - R99 - Boardroom"),
            "a room name is a place, not prose"
        );
        assert_eq!(
            stored.events[0].join_url().as_deref(),
            Some("https://meet.google.com/abc-defg-hij")
        );
        assert!(
            stored.events[0]
                .links()
                .iter()
                .any(|link| link.normalized_url().contains("zoom.us")),
            "a link found in the description survives without the description"
        );
        assert_eq!(
            stored.events[1].location.as_deref(),
            Some("Room 5 https://teams.microsoft.com/l/meetup-join/1"),
            "a location that carries a URL is kept"
        );
    }

    #[test]
    fn every_persisted_event_is_a_privacy_copy() {
        let directory = TempDir::new("class");
        let path = directory.join("cache.json");
        let mut prose_only = event("one", "primary", "prose", NOW, NOW + 60);
        prose_only.description = Some("Synthetic agenda".into());
        prose_only.location = Some("Third floor".into());
        let mut link_only = event("one", "primary", "link", NOW, NOW + 60);
        link_only.description = Some("Join https://meet.google.com/xyz-abcd-efg".into());
        let mut clean = event("one", "primary", "clean", NOW, NOW + 60);
        clean.location = Some("https://zoom.us/j/9".into());
        let mut cache = SyncCache::default();
        cache.insert(
            "one".into(),
            snapshot("one", vec![prose_only, link_only, clean]),
        );

        cache.save(&path).expect("save");
        let raw: SyncCache =
            serde_json::from_slice(&fs::read(&path).expect("bytes")).expect("decode");
        let stored = raw.get("one").expect("account");

        for event in &stored.events {
            assert_eq!(event.description, None, "{} kept a description", event.id);
            if let Some(location) = &event.location {
                assert!(
                    links::text_contains_url(location),
                    "{} kept a location without a URL: {location}",
                    event.id
                );
            }
        }
        let copied = cache.get("one").expect("in memory").privacy_preserving();
        assert_eq!(stored, &copied);
        assert_eq!(
            copied.privacy_preserving(),
            copied,
            "the copy is idempotent"
        );
    }

    #[test]
    fn a_corrupt_file_is_reported_and_left_untouched() {
        let directory = TempDir::new("corrupt");
        let path = directory.join("cache.json");
        let corrupt = b"{\"one\":{\"fetched_at\":";
        fs::write(&path, corrupt).expect("seed corrupt file");

        assert_eq!(SyncCache::load(&path), Err(StorageError::InvalidData));
        assert_eq!(fs::read(&path).expect("bytes"), corrupt);
    }

    #[test]
    fn an_unreadable_file_is_a_read_failure() {
        let directory = TempDir::new("unreadable");
        let path = directory.join("directory-instead-of-file");
        fs::create_dir_all(&path).expect("directory");

        assert_eq!(SyncCache::load(&path), Err(StorageError::ReadFailed));
    }

    #[test]
    fn conflicting_occurrences_reject_the_file_in_either_order() {
        for reversed in [false, true] {
            let directory = TempDir::new("conflict");
            let path = directory.join("cache.json");
            let original = event("one", "primary", "same", NOW, NOW + 60);
            let mut conflicting = original.clone();
            conflicting.title = "Synthetic changed title".into();
            let events = if reversed {
                vec![conflicting, original]
            } else {
                vec![original, conflicting]
            };
            write_cache(&path, "one", events);
            let bytes = fs::read(&path).expect("bytes");

            assert_eq!(SyncCache::load(&path), Err(StorageError::InvalidData));
            assert_eq!(fs::read(&path).expect("bytes"), bytes);
        }
    }

    #[test]
    fn exact_duplicate_occurrences_collapse_on_load() {
        let directory = TempDir::new("duplicate");
        let path = directory.join("cache.json");
        let duplicated = event("one", "primary", "same", NOW, NOW + 60);
        write_cache(&path, "one", vec![duplicated.clone(), duplicated.clone()]);

        let loaded = SyncCache::load(&path).expect("load");

        assert_eq!(loaded.get("one").expect("account").events, vec![duplicated]);
    }

    #[test]
    fn records_under_the_wrong_account_reject_the_file() {
        let directory = TempDir::new("crossed");
        let path = directory.join("cache.json");
        write_cache(
            &path,
            "one",
            vec![event("two", "primary", "foreign", NOW, NOW + 60)],
        );

        assert_eq!(SyncCache::load(&path), Err(StorageError::InvalidData));
    }

    #[test]
    fn a_covered_calendar_of_another_account_rejects_the_file() {
        let directory = TempDir::new("crossed-coverage");
        let path = directory.join("cache.json");
        let mut stored = snapshot("one", Vec::new());
        stored.covered = BTreeSet::from(["two::primary".to_string()]);
        write_snapshot(&path, "one", &stored);

        assert_eq!(SyncCache::load(&path), Err(StorageError::InvalidData));
    }

    #[test]
    fn a_reversed_coverage_window_rejects_the_file() {
        let directory = TempDir::new("reversed");
        let path = directory.join("cache.json");
        let mut stored = snapshot("one", Vec::new());
        stored.window = Window {
            start: NOW + 60,
            end: NOW,
        };
        write_snapshot(&path, "one", &stored);

        assert_eq!(SyncCache::load(&path), Err(StorageError::InvalidData));
    }

    #[test]
    fn insert_keeps_only_the_accounts_own_records() {
        let mut cache = SyncCache::default();
        let mut mixed = snapshot(
            "one",
            vec![
                event("one", "primary", "mine", NOW, NOW + 60),
                event("two", "primary", "foreign", NOW, NOW + 60),
            ],
        );
        mixed.calendars.push(calendar("two", "primary"));
        mixed.covered.insert("two::primary".into());

        cache.insert("one".into(), mixed);

        let stored = cache.get("one").expect("account");
        assert_eq!(
            stored
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            vec!["mine"]
        );
        assert!(stored
            .calendars
            .iter()
            .all(|calendar| calendar.account == "one"));
        assert_eq!(stored.covered, BTreeSet::from(["one::primary".to_string()]));
        assert!(cache.get("two").is_none());
    }

    #[test]
    fn retain_accounts_drops_accounts_that_are_no_longer_enabled() {
        let mut cache = SyncCache::default();
        cache.insert("one".into(), snapshot("one", Vec::new()));
        cache.insert("two".into(), snapshot("two", Vec::new()));

        cache.retain_accounts(&BTreeSet::from(["two".to_string()]));

        assert!(cache.get("one").is_none());
        assert!(cache.get("two").is_some());
    }

    // --- fallback --------------------------------------------------------

    #[test]
    fn fallback_returns_only_selected_covered_events_of_the_named_account() {
        let mut stored = snapshot(
            "one",
            vec![
                event("one", "primary", "selected-covered", NOW, NOW + 600),
                event("one", "secondary", "unselected", NOW, NOW + 600),
                event("one", "uncovered", "uncovered", NOW, NOW + 600),
                event("two", "primary", "foreign", NOW, NOW + 600),
            ],
        );
        stored.calendars.push(calendar("one", "secondary"));
        stored.calendars.push(calendar("one", "uncovered"));
        stored.covered.insert("one::secondary".into());
        let prefs = selecting(&["one::primary"]);

        let recovered = fallback(&stored, "one", &prefs, request_window(), NOW).expect("fallback");

        assert_eq!(
            recovered
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            vec!["selected-covered"]
        );
        assert_eq!(
            recovered
                .calendars
                .iter()
                .map(|calendar| calendar.id.as_str())
                .collect::<Vec<_>>(),
            vec!["one::primary"]
        );
        assert_eq!(
            recovered.covered,
            BTreeSet::from(["one::primary".to_string()])
        );
    }

    #[test]
    fn fallback_refuses_a_disabled_account() {
        let stored = snapshot("one", vec![event("one", "primary", "a", NOW, NOW + 60)]);
        let mut prefs = Preferences::default();
        prefs.disabled_google_account_ids.insert("one".into());

        assert_eq!(
            fallback(&stored, "one", &prefs, request_window(), NOW),
            None
        );
        assert_eq!(fallback(&stored, "", &prefs, request_window(), NOW), None);
    }

    #[test]
    fn fallback_refuses_a_snapshot_with_no_selected_calendar_covered() {
        let stored = snapshot("one", vec![event("one", "primary", "a", NOW, NOW + 60)]);
        let prefs = selecting(&["one::secondary"]);

        assert_eq!(
            fallback(&stored, "one", &prefs, request_window(), NOW),
            None
        );
    }

    #[test]
    fn fallback_refuses_a_window_that_cannot_protect_now() {
        let stored = snapshot("one", vec![event("one", "primary", "a", NOW, NOW + 60)]);
        let prefs = Preferences::default();
        let mut expired = stored.clone();
        expired.window = Window {
            start: NOW - HORIZON,
            end: NOW,
        };

        assert_eq!(
            fallback(&expired, "one", &prefs, request_window(), NOW),
            None,
            "stored coverage that ends exactly now cannot protect now"
        );
        assert_eq!(
            fallback(
                &stored,
                "one",
                &prefs,
                Window {
                    start: NOW - HORIZON,
                    end: NOW
                },
                NOW
            ),
            None,
            "a request that ends at now cannot protect now"
        );
        assert_eq!(
            fallback(
                &stored,
                "one",
                &prefs,
                Window {
                    start: NOW + 60,
                    end: NOW + HORIZON
                },
                NOW
            ),
            None,
            "a request that starts after now cannot protect now"
        );
    }

    #[test]
    fn fallback_keeps_the_retention_boundaries_and_drops_ended_events() {
        let stored = snapshot(
            "one",
            vec![
                event(
                    "one",
                    "primary",
                    "ended-before",
                    NOW - LOOKBACK - 601,
                    NOW - LOOKBACK - 1,
                ),
                event(
                    "one",
                    "primary",
                    "ends-at-start",
                    NOW - LOOKBACK - 600,
                    NOW - LOOKBACK,
                ),
                event(
                    "one",
                    "primary",
                    "after-end",
                    NOW + HORIZON + 1,
                    NOW + HORIZON + 600,
                ),
                event(
                    "one",
                    "primary",
                    "starts-at-end",
                    NOW + HORIZON,
                    NOW + HORIZON + 600,
                ),
            ],
        );
        let prefs = Preferences::default();

        let recovered = fallback(&stored, "one", &prefs, request_window(), NOW).expect("fallback");

        assert_eq!(
            recovered
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            vec!["ends-at-start", "starts-at-end"]
        );
    }

    #[test]
    fn fallback_keeps_the_fetch_time_and_the_claimable_window() {
        let mut stored = snapshot("one", vec![event("one", "primary", "a", NOW, NOW + 60)]);
        stored.fetched_at = NOW - 300;
        let prefs = Preferences::default();
        let narrower = Window {
            start: NOW - 60,
            end: NOW + 600,
        };

        let recovered = fallback(&stored, "one", &prefs, narrower, NOW).expect("fallback");

        assert_eq!(recovered.fetched_at, NOW - 300);
        assert_eq!(recovered.window, narrower);
    }

    #[test]
    fn fallback_of_a_covered_but_empty_snapshot_is_some_and_empty() {
        let stored = snapshot("one", Vec::new());

        let recovered = fallback(
            &stored,
            "one",
            &Preferences::default(),
            request_window(),
            NOW,
        )
        .expect("a valid empty cache stays available");

        assert!(recovered.events.is_empty());
        assert_eq!(recovered.fetched_at, stored.fetched_at);
    }

    #[test]
    fn fallback_follows_provider_defaults_until_the_first_explicit_selection() {
        let mut stored = snapshot(
            "one",
            vec![
                event("one", "primary", "primary", NOW, NOW + 60),
                event("one", "secondary", "secondary", NOW, NOW + 60),
            ],
        );
        stored.covered.insert("one::secondary".into());
        let mut prefs = Preferences::default();
        prefs.record_provider_default_calendar_ids(BTreeSet::from(["one::primary".to_string()]));

        let recovered = fallback(&stored, "one", &prefs, request_window(), NOW).expect("fallback");

        assert_eq!(
            recovered
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            vec!["primary"]
        );
    }

    #[test]
    fn fallback_with_an_explicit_empty_selection_claims_nothing() {
        let stored = snapshot("one", vec![event("one", "primary", "a", NOW, NOW + 60)]);

        let recovered = fallback(&stored, "one", &selecting(&[]), request_window(), NOW)
            .expect("a deliberate empty selection is not a coverage failure");

        assert!(recovered.events.is_empty());
        assert!(recovered.calendars.is_empty());
        assert!(recovered.covered.is_empty());
        assert_eq!(recovered.window, stored.window, "it asserts no coverage");
    }

    #[test]
    fn fallback_with_no_selected_calendar_for_the_account_claims_nothing() {
        let stored = snapshot("one", vec![event("one", "primary", "a", NOW, NOW + 60)]);
        let prefs = selecting(&["two::primary"]);

        let recovered = fallback(&stored, "one", &prefs, request_window(), NOW)
            .expect("another account's selection says nothing about this one");

        assert!(recovered.events.is_empty());
    }

    #[test]
    fn fallback_does_not_publish_events_from_a_revoked_calendar() {
        let mut stored = snapshot("one", vec![event("one", "primary", "a", NOW, NOW + 60)]);
        for calendar in &mut stored.calendars {
            calendar.access_role = Some("none".into());
        }
        let prefs = selecting(&["one::primary", "one::new"]);
        assert!(fallback(&stored, "one", &prefs, request_window(), NOW).is_none());
    }

    #[test]
    fn fallback_claims_only_covered_calendars_when_selection_expands() {
        let stored = snapshot("one", vec![event("one", "primary", "a", NOW, NOW + 60)]);
        let prefs = selecting(&["one::primary", "one::never-fetched"]);

        let partial = fallback(&stored, "one", &prefs, request_window(), NOW).unwrap();
        assert_eq!(partial.covered, BTreeSet::from(["one::primary".to_owned()]));
        assert_eq!(partial.events.len(), 1);
        assert_eq!(partial.calendars.len(), 1);
    }

    #[test]
    fn fallback_refuses_an_account_with_nothing_known() {
        let stored = Snapshot {
            calendars: Vec::new(),
            events: Vec::new(),
            fetched_at: NOW,
            covered: BTreeSet::new(),
            window: request_window(),
        };

        assert_eq!(
            fallback(&stored, "one", &selecting(&[]), request_window(), NOW),
            None
        );
    }

    #[test]
    fn fallback_drops_cancelled_events() {
        let mut stored = snapshot(
            "one",
            vec![
                event("one", "primary", "cancelled", NOW, NOW + 60),
                event("one", "primary", "confirmed", NOW, NOW + 60),
            ],
        );
        stored.events[0].status = EventStatus::Cancelled;

        let recovered = fallback(
            &stored,
            "one",
            &Preferences::default(),
            request_window(),
            NOW,
        )
        .expect("fallback");

        assert_eq!(
            recovered
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            vec!["confirmed"]
        );
    }

    #[test]
    fn fallback_keeps_live_rule_inputs_and_save_strips_them() {
        let directory = TempDir::new("live-inputs");
        let path = directory.join("cache.json");
        let mut meeting = event("one", "primary", "live", NOW, NOW + 60);
        meeting.description =
            Some("Synthetic private prose https://meet.google.com/abc-defg-hij".into());
        meeting.location = Some("Third floor".into());
        let stored = snapshot("one", vec![meeting]);
        let mut cache = SyncCache::default();
        cache.insert("one".into(), stored.clone());

        let recovered = fallback(
            &stored,
            "one",
            &Preferences::default(),
            request_window(),
            NOW,
        )
        .expect("fallback");

        assert_eq!(
            recovered.events[0].description.as_deref(),
            Some("Synthetic private prose https://meet.google.com/abc-defg-hij"),
            "the rule engine reads the description before the next save"
        );
        assert_eq!(recovered.events[0].location.as_deref(), Some("Third floor"));
        cache.save(&path).expect("save");
        let persisted = cached(&SyncCache::load(&path).expect("load"), "one");
        assert_eq!(persisted.events[0].description, None);
        assert_eq!(persisted.events[0].location, None);
        assert_eq!(
            persisted.events[0].join_url().as_deref(),
            Some("https://meet.google.com/abc-defg-hij")
        );
    }
}
