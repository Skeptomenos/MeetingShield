//! Synthetic tests for the production calendar refresh runtime.
//!
//! Every test drives the real coordinator, the real worker thread and the real cache
//! code at a throwaway root. The transport is a recording fake that answers Google's
//! payload shapes and touches no network. No test sleeps or polls: a completion is
//! awaited through [`Runtime::settle`], which blocks on the worker's own message.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use shield_engine::sync::{Failure, Request, Snapshot, SyncCache, Transport};

use super::{CACHE_UNSAVED, Combined, REFRESH_FAILED, REFRESH_UNAVAILABLE, Runtime, lock};
use crate::engine_adapter::local_time;
use crate::state::{
    Account, Calendar, CalendarAccess, CalendarOptions, LinkKind, State, VisibilityKind,
    VisibilityWindow,
};

const NOW: i64 = 1_800_000_000;
const ACCOUNT: &str = "synthetic-account";
const PRIMARY: &str = "primary";
const FOCUS: &str = "focus";

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

/// An explicit temporary root, removed when the test ends.
struct TempRoot {
    path: PathBuf,
}

/// A process-wide counter, so two tests that start in the same instant never share a root.
static ROOT_COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempRoot {
    fn new(label: &str) -> Self {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let counter = ROOT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "meeting-shield-sync-{label}-{}-{unique}-{counter}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&path);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Default)]
struct Records {
    time_min: Arc<std::sync::Mutex<Vec<i64>>>,
    requests: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    threads: Arc<std::sync::Mutex<HashSet<ThreadId>>>,
}

impl Records {
    fn count(&self) -> usize {
        lock(&self.requests).len()
    }

    fn paths(&self) -> Vec<String> {
        lock(&self.requests)
            .iter()
            .map(|(_, path)| path.clone())
            .collect()
    }
}

/// A transport that answers the two Google endpoints with synthetic payloads.
struct Synthetic {
    records: Records,
    fail: Arc<AtomicBool>,
}

impl Transport for Synthetic {
    fn get(&mut self, request: &Request) -> Result<String, Failure> {
        lock(&self.records.threads).insert(std::thread::current().id());
        lock(&self.records.requests)
            .push((request.account.clone(), request.url.path().to_string()));
        if self.fail.load(Ordering::SeqCst) {
            return Err(Failure::Offline);
        }
        if request.url.path().ends_with("/calendarList") {
            return Ok(r##"{"items":[
                {"id":"primary","summary":"Primary","primary":true,"selected":true,"accessRole":"owner","backgroundColor":"#3b82f6"},
                {"id":"focus","summary":"Focus","selected":true,"accessRole":"reader"}
            ]}"##
            .to_string());
        }
        if request.url.path().contains("/calendars/primary/events") {
            return Ok(r#"{"items":[{
                "id":"meeting-primary",
                "summary":"Primary meeting",
                "location":"Room 1",
                "description":"Join at https://zoom.us/j/123",
                "attendees":[{"email":"room-1@resource.example.test","displayName":"Room 1","resource":true}],
                "start":{"dateTime":"2027-01-15T09:00:00Z"},
                "end":{"dateTime":"2027-01-15T09:30:00Z"},
                "iCalUID":"uid-primary",
                "recurringEventId":"series-primary",
                "originalStartTime":{"dateTime":"2027-01-15T09:00:00Z"}
            }]}"#
            .to_string());
        }
        if request.url.path().contains("/calendars/focus/events") {
            return Ok(r#"{"items":[{
                "id":"meeting-focus",
                "summary":"Focus meeting",
                "start":{"dateTime":"2027-01-15T10:00:00Z"},
                "end":{"dateTime":"2027-01-15T10:30:00Z"}
            }]}"#
                .to_string());
        }
        panic!("unexpected request path: {}", request.url.path());
    }
}

struct Harness {
    root: TempRoot,
    records: Records,
    fail: Arc<AtomicBool>,
    runtime: Runtime,
}

fn harness() -> Harness {
    let root = TempRoot::new("sync");
    build(root)
}

fn build(root: TempRoot) -> Harness {
    let records = Records::default();
    let fail = Arc::new(AtomicBool::new(false));
    let transport = Synthetic {
        records: records.clone(),
        fail: fail.clone(),
    };
    let cache_path = root.path().join("event-cache.json");
    let runtime = Runtime::new(Box::new(transport), SyncCache::default(), cache_path);
    Harness {
        root,
        records,
        fail,
        runtime,
    }
}

/// A connected state with one selected calendar, at a fixed clock.
fn state_at(now: i64) -> State {
    let mut state = State {
        now: local_time(now),
        ..State::default()
    };
    state.month.today = state.now.date_naive();
    state.settings.visibility = VisibilityWindow {
        kind: VisibilityKind::NextDays,
        hours: 4,
        days: 7,
    };
    state.accounts = vec![account()];
    state.calendars = vec![calendar(PRIMARY, true)];
    state.refresh();
    state
}

fn account() -> Account {
    Account {
        id: ACCOUNT.to_string(),
        display_name: "Synthetic".to_string(),
        email: "synthetic@example.test".to_string(),
        enabled: true,
    }
}

fn calendar(id: &str, selected: bool) -> Calendar {
    Calendar {
        id: id.to_string(),
        account_id: ACCOUNT.to_string(),
        display_name: id.to_string(),
        primary: id == PRIMARY,
        selected,
        alert_enabled: selected,
        lead_override: None,
        color: None,
        access: CalendarAccess::Full,
        options: CalendarOptions::default(),
    }
}

fn cache(root: &TempRoot) -> SyncCache {
    SyncCache::load(&root.path().join("event-cache.json")).expect("cache decodes")
}

// ---------------------------------------------------------------------------------------------
// Off-thread lifecycle
// ---------------------------------------------------------------------------------------------

#[test]
fn first_catalogue_seeds_provider_defaults_once_without_overwriting_choices() {
    let mut h = harness();
    let mut state = state_at(NOW);
    state.calendars.clear();
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert_eq!(state.calendars.len(), 2);
    assert!(
        state
            .calendars
            .iter()
            .all(|c| c.selected && c.alert_enabled)
    );
    state.calendars[0].selected = false;
    state.calendars[0].alert_enabled = false;
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert!(!state.calendars[0].selected);
    assert!(!state.calendars[0].alert_enabled);
}

#[test]
fn a_fetch_runs_on_the_worker_thread_and_lands_on_settle() {
    let mut h = harness();
    let mut state = state_at(NOW);

    h.runtime.request(&state);
    assert!(
        h.runtime.settle(&mut state),
        "a completed fetch publishes a view"
    );

    let threads = lock(&h.records.threads).clone();
    assert_eq!(threads.len(), 1, "one worker thread performed every GET");
    assert!(
        !threads.contains(&std::thread::current().id()),
        "no transport call may run on the RUI thread"
    );
    assert!(
        h.records
            .paths()
            .iter()
            .any(|path| path.ends_with("/calendarList")),
        "the catalogue was fetched"
    );
    assert!(
        h.records
            .paths()
            .iter()
            .any(|path| path.contains("/calendars/primary/events")),
        "the selected calendar's events were fetched"
    );

    assert_eq!(state.events.len(), 1, "only the selected calendar's event");
    let fetched = cache(&h.root);
    let source = &fetched.get(ACCOUNT).unwrap().events[0];
    assert_eq!(source.id, "meeting-primary");
    assert_eq!(
        state.events[0].id,
        crate::state::OccurrenceKey::from_event(source).encode()
    );
    let mut rescheduled = source.clone();
    rescheduled.start += 5;
    assert_eq!(
        state.events[0].id,
        crate::state::OccurrenceKey::from_event(&rescheduled).encode()
    );
    rescheduled.original_start = Some(0);
    assert_ne!(
        state.events[0].id,
        crate::state::OccurrenceKey::from_event(&rescheduled).encode()
    );
    let epoch = crate::state::OccurrenceKey::from_event(&rescheduled).encode();
    rescheduled.original_start = None;
    assert_ne!(
        epoch,
        crate::state::OccurrenceKey::from_event(&rescheduled).encode()
    );
    assert!(!state.events[0].from_cache, "this fetch is live data");
    assert!(
        !state.agenda().is_empty(),
        "the engine placed it in the agenda"
    );
}

#[test]
fn a_silent_poll_leaves_the_state_alone() {
    let mut h = harness();
    let mut state = state_at(NOW);
    state.events.clear();
    state.accounts.clear();
    state.calendars.clear();
    state.refresh();

    assert!(
        !h.runtime.poll(&mut state),
        "nothing to fetch, nothing to paint"
    );
    assert!(state.events.is_empty());
    assert_eq!(h.runtime.next_refresh_at(), None);
    assert_eq!(h.records.count(), 0);
}

// ---------------------------------------------------------------------------------------------
// Publishing
// ---------------------------------------------------------------------------------------------

#[test]
fn publishing_refreshes_metadata_preserves_choices_and_keeps_identity() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));

    let primary = state
        .calendars
        .iter()
        .find(|calendar| calendar.id == PRIMARY)
        .expect("the selected calendar stays");
    assert_eq!(primary.display_name, "Primary");
    assert_eq!(primary.color.as_deref(), Some("#3b82f6"));
    assert_eq!(primary.access, CalendarAccess::Full);
    assert!(primary.selected, "the person's selection is untouched");
    assert!(primary.alert_enabled, "the alert switch is untouched");

    let focus = state
        .calendars
        .iter()
        .find(|calendar| calendar.id == FOCUS)
        .expect("a newly discovered calendar is added");
    assert!(
        !focus.selected && !focus.alert_enabled,
        "a new calendar never starts alerting on the person's behalf"
    );

    let event = &state.events[0];
    assert_eq!(event.title, "Primary meeting");
    assert_eq!(event.room.as_deref(), Some("Room 1"));
    assert_eq!(event.link().map(|link| link.kind), Some(LinkKind::Zoom));
    assert_eq!(event.ical_uid.as_deref(), Some("uid-primary"));
    assert_eq!(event.recurring_event_id.as_deref(), Some("series-primary"));
    assert_eq!(event.original_start, Some(NOW + 3_600));
    assert_eq!(event.calendar_id, PRIMARY, "the account scope is removed");
    assert_eq!(event.account_id, ACCOUNT);
}

#[test]
fn the_cache_keeps_identity_and_is_saved_privacy_filtered() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));

    let stored = cache(&h.root);
    let snapshot = stored.get(ACCOUNT).expect("the account was cached");
    assert_eq!(snapshot.fetched_at, NOW);
    assert!(snapshot.covered.contains(&format!("{ACCOUNT}::{PRIMARY}")));
    assert_eq!(snapshot.events.len(), 1);
    assert_eq!(snapshot.events[0].id, "meeting-primary");
    assert_eq!(snapshot.events[0].ical_uid.as_deref(), Some("uid-primary"));
    assert_eq!(
        snapshot.events[0].recurring_event_id.as_deref(),
        Some("series-primary")
    );
    assert_eq!(snapshot.events[0].original_start, Some(NOW + 3_600));
    assert!(
        snapshot.events[0].description.is_none(),
        "the saved copy drops the private description"
    );
}

// ---------------------------------------------------------------------------------------------
// Failures, staleness and account changes
// ---------------------------------------------------------------------------------------------

#[test]
fn a_failed_refresh_keeps_the_cache_and_reports_a_status() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));
    assert!(!state.events[0].from_cache);

    h.fail.store(true, Ordering::SeqCst);
    state.now = local_time(NOW + 120);
    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));

    assert_eq!(state.events.len(), 1, "the cached meeting is still shown");
    assert!(state.events[0].from_cache, "and is marked as cached");
    assert_eq!(state.warnings.status.as_deref(), Some(REFRESH_FAILED));
    assert_eq!(
        cache(&h.root)
            .get(ACCOUNT)
            .map(|snapshot| snapshot.fetched_at),
        Some(NOW),
        "a failed fetch never borrows a fresh timestamp"
    );
}

#[test]
fn a_changed_selection_discards_the_old_generation_and_fetches_again() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);

    // Replace the selection while the first generation is in flight.
    state.calendars = vec![calendar(PRIMARY, false), calendar(FOCUS, true)];
    state.refresh();
    h.runtime.request(&state);

    // The first completion is stale; its replacement runs trailing.
    h.runtime.settle(&mut state);
    assert!(h.runtime.settle(&mut state));

    let snapshot = cache(&h.root).get(ACCOUNT).cloned().expect("cached");
    assert_eq!(state.events.len(), 1);
    assert_eq!(snapshot.events[0].id, "meeting-focus");
    assert_eq!(
        state.events[0].id,
        crate::state::OccurrenceKey::from_event(&snapshot.events[0]).encode()
    );
    assert!(snapshot.covered.contains(&format!("{ACCOUNT}::{FOCUS}")));
    assert!(!snapshot.covered.contains(&format!("{ACCOUNT}::{PRIMARY}")));
}

#[test]
fn empty_recovered_inventory_purges_a_previous_sessions_cache() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    let old = cache(&h.root);
    assert!(old.get(ACCOUNT).is_some());
    let mut restarted = Runtime::new(
        Box::new(Synthetic {
            records: Records::default(),
            fail: Arc::default(),
        }),
        old,
        h.root.path().join("event-cache.json"),
    );
    let mut empty = State::default();
    restarted.poll(&mut empty);
    assert!(cache(&h.root).get(ACCOUNT).is_none());
}

#[test]
fn reverting_client_change_never_commits_a_pre_switch_refresh() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    h.runtime.suspend();
    assert_eq!(h.runtime.next_refresh_at(), None);
    // Same inputs after the switch is withdrawn: only the new job may commit.
    h.runtime.settle(&mut state);
    assert!(state.events.is_empty());
    assert!(cache(&h.root).get(ACCOUNT).is_none());
    h.runtime.settle(&mut state);
    assert!(cache(&h.root).get(ACCOUNT).is_some());
}

#[test]
fn removal_then_identical_reconnect_rejects_the_in_flight_fetch() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    state.publish_accounts(Vec::new());
    h.runtime.request(&state);
    state = state_at(NOW);
    state.events.clear();
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert!(state.events.is_empty());
    assert!(cache(&h.root).get(ACCOUNT).is_none());
    h.runtime.settle(&mut state);
    assert!(cache(&h.root).get(ACCOUNT).is_some());
}

#[test]
fn removing_the_account_clears_the_published_events_and_the_saved_cache() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));
    assert!(cache(&h.root).get(ACCOUNT).is_some());

    state.accounts.clear();
    state.calendars.clear();
    state.refresh();
    h.runtime.poll(&mut state);

    assert!(state.events.is_empty(), "no account, no meetings");
    assert!(
        cache(&h.root).get(ACCOUNT).is_none(),
        "a removed account keeps no cached data"
    );
    assert_eq!(h.runtime.next_refresh_at(), None, "nothing left to refresh");
}

// ---------------------------------------------------------------------------------------------
// Scheduling and completion wake
// ---------------------------------------------------------------------------------------------

#[test]
fn the_deadline_rearms_and_poll_requests_when_it_passes() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    assert_eq!(h.runtime.next_refresh_at(), Some(NOW + 60));
    assert!(h.runtime.settle(&mut state));

    state.now = local_time(NOW + 61);
    h.runtime.poll(&mut state);
    assert_eq!(
        h.runtime.next_refresh_at(),
        Some(NOW + 61 + 60),
        "the deadline moved with the request"
    );
    // The next completion publishes the same meeting, so it needs no repaint; the
    // refreshed timestamp proves it was applied.
    h.runtime.settle(&mut state);
    assert_eq!(
        cache(&h.root)
            .get(ACCOUNT)
            .map(|snapshot| snapshot.fetched_at),
        Some(NOW + 61)
    );
}

#[test]
fn a_completion_wakes_the_host() {
    let mut h = harness();
    let mut state = state_at(NOW);
    let (sender, receiver) = mpsc::channel();
    h.runtime.set_completion_wake(Arc::new(move || {
        let _ = sender.send(());
    }));

    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));
    receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the worker called the host wake");
}

// ---------------------------------------------------------------------------------------------
// Refusals and save failures
// ---------------------------------------------------------------------------------------------

#[test]
fn a_refused_request_reports_a_status_and_arms_no_deadline() {
    let mut h = harness();
    let mut state = state_at(NOW);
    // A duplicate account id is the coordinator's conflict, not a fetch.
    state.accounts.push(account());
    state.refresh();

    h.runtime.request(&state);
    h.runtime.poll(&mut state);

    assert_eq!(state.warnings.status.as_deref(), Some(REFRESH_UNAVAILABLE));
    assert_eq!(h.runtime.next_refresh_at(), None);
    assert!(state.events.is_empty());
    assert_eq!(h.records.count(), 0, "no transport call was made");
}

#[test]
fn a_failed_cache_write_is_reported_and_does_not_hide_the_events() {
    let root = TempRoot::new("sync-blocked-cache");
    // A regular file where the cache's parent directory should be makes the write fail.
    let blocker = root.path().join("blocker");
    std::fs::write(&blocker, b"synthetic").expect("blocker file");
    let cache_path = blocker.join("event-cache.json");

    let records = Records::default();
    let fail = Arc::new(AtomicBool::new(false));
    let transport = Synthetic { records, fail };
    let mut runtime = Runtime::new(Box::new(transport), SyncCache::default(), cache_path);
    let mut state = state_at(NOW);

    runtime.request(&state);
    assert!(runtime.settle(&mut state));

    assert_eq!(state.events.len(), 1, "the fetched view is still published");
    assert_eq!(state.warnings.status.as_deref(), Some(CACHE_UNSAVED));
}

#[test]
fn same_provider_id_targets_the_accepted_calendar_live_and_after_restart() {
    let root = TempRoot::new("calendar-scope");
    let store = crate::storage::Store::new(root.path());
    let mut live = state_at(NOW);
    live.calendars.push(calendar(FOCUS, true));
    let prefs = live.engine.preferences(&live);
    let calendars = shield_engine::calendar::parse_calendar_list(
        r#"{"items":[{"id":"primary","summary":"One"},{"id":"focus","summary":"Two"}]}"#,
        Some(ACCOUNT),
        None,
    )
    .unwrap()
    .calendars;
    let mut events = Vec::new();
    for (id, title, response) in [
        (PRIMARY, "A declined", "declined"),
        (FOCUS, "B accepted", "accepted"),
    ] {
        let payload = serde_json::json!({"items":[{
            "id":"shared","summary":title,
            "start":{"dateTime":local_time(NOW + 60).to_rfc3339()},
            "end":{"dateTime":local_time(NOW + 1860).to_rfc3339()},
            "attendees":[{"self":true,"responseStatus":response}]
        }]});
        events.extend(
            shield_engine::calendar::parse_events(
                &payload.to_string(),
                ACCOUNT,
                &format!("{ACCOUNT}::{id}"),
            )
            .unwrap()
            .events,
        );
    }
    let mut cache = SyncCache::default();
    cache.insert(
        ACCOUNT.into(),
        Snapshot {
            covered: calendars.iter().map(|c| c.id.clone()).collect(),
            calendars,
            events: events.clone(),
            fetched_at: NOW,
            window: shield_engine::sync::timing::protective_window(NOW, &prefs.visibility_window)
                .unwrap(),
        },
    );
    store.save(&live).unwrap();
    cache.save(&store.cache_path()).unwrap();
    let mut view = shield_engine::sync::View {
        events,
        ..Default::default()
    };
    super::publish_view(&mut live, &view, &BTreeSet::new());
    let mut restored = state_at(NOW);
    store.load(&mut restored).unwrap();
    let names =
        [&live, &restored].map(|s| s.alert.selected_reminder().unwrap().event.title.as_str());
    assert_eq!(names, ["B accepted", "B accepted"]);
    let accepted = live.events[1].id.clone();
    let mut acted = live.clone();
    acted.dispatch(crate::state::Action::Mute);
    store.save(&acted).unwrap();
    let mut restarted = state_at(NOW);
    store.load(&mut restarted).unwrap();
    assert!(restarted.derived.due.is_empty());
    restarted.events[0].rsvp = crate::state::Rsvp::Accepted;
    restarted.refresh();
    assert_eq!(
        restarted.derived.due,
        std::slice::from_ref(&live.events[0].id)
    );
    for state in [&mut live, &mut restored] {
        assert_eq!(state.derived.due, std::slice::from_ref(&accepted));
        assert_eq!(state.next_event().unwrap().calendar_id, FOCUS);
        assert_ne!(state.events[0].id, accepted);
        state.dispatch(crate::state::Action::RequestDismiss);
        state.dispatch(crate::state::Action::ConfirmDismiss);
        assert!(state.derived.due.is_empty());
        state.events[0].rsvp = crate::state::Rsvp::Accepted;
        state.refresh();
        assert_eq!(
            state.alert.selected_reminder().unwrap().event.calendar_id,
            PRIMARY
        );
    }
    view.events.remove(0);
    super::publish_view(&mut live, &view, &BTreeSet::new());
    assert_eq!(live.events[0].id, accepted);
    assert!(live.derived.due.is_empty());
}

#[test]
fn the_same_provider_event_id_in_two_accounts_does_not_collide() {
    const SECOND: &str = "second-account";

    let mut h = harness();
    let mut state = state_at(NOW);
    state.accounts.push(Account {
        id: SECOND.to_string(),
        ..account()
    });
    state.calendars.push(Calendar {
        account_id: SECOND.to_string(),
        ..calendar(PRIMARY, true)
    });
    state.refresh();

    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));

    assert_eq!(state.events.len(), 2, "both accounts keep their copy");
    let ids: BTreeSet<&str> = state.events.iter().map(|event| event.id.as_str()).collect();
    assert_eq!(ids.len(), 2, "the state ids are distinct");
    for event in &state.events {
        assert_eq!(
            state.event(&event.id).map(|found| found.account_id.clone()),
            Some(event.account_id.clone()),
            "a lookup by id reaches the right account's copy"
        );
    }
    let second = state
        .events
        .iter()
        .find(|e| e.account_id == SECOND)
        .unwrap()
        .clone();
    state.calendars[0].alert_enabled = false;
    state.calendars[0].lead_override = Some(600);
    state.calendars[1].lead_override = Some(90);
    state.calendars[1].display_name = "Second calendar".into();
    assert_eq!(state.calendar_name(&second), "Second calendar");
    assert!(state.alerts_enabled_for(&second));
    assert_eq!(state.lead_for(&second), 90);
}

#[test]
fn the_live_conversion_agrees_with_the_storage_restore() {
    let root = TempRoot::new("sync-shared-conversion");
    let mut state = state_at(NOW);
    let preferences = state.engine.preferences(&state);

    let calendar_page = shield_engine::calendar::parse_calendar_list(
        r##"{"items":[{"id":"primary","summary":"Primary","primary":true,"selected":true}]}"##,
        Some(ACCOUNT),
        None,
    )
    .expect("catalogue decodes");
    let event_page = shield_engine::calendar::parse_events(
        r#"{"items":[{
            "id":"meeting-primary",
            "summary":"Primary meeting",
            "description":"Join at https://zoom.us/j/123",
            "start":{"dateTime":"2027-01-15T09:00:00Z"},
            "end":{"dateTime":"2027-01-15T09:30:00Z"},
            "iCalUID":"uid-primary"
        }]}"#,
        ACCOUNT,
        &format!("{ACCOUNT}::{PRIMARY}"),
    )
    .expect("events decode");

    let mut seeded = SyncCache::default();
    seeded.insert(
        ACCOUNT.to_string(),
        Snapshot {
            calendars: calendar_page.calendars,
            events: event_page.events,
            fetched_at: NOW,
            covered: BTreeSet::from([format!("{ACCOUNT}::{PRIMARY}")]),
            window: shield_engine::sync::timing::protective_window(
                NOW,
                &preferences.visibility_window,
            )
            .expect("the window resolves"),
        },
    );
    seeded
        .save(&root.path().join("event-cache.json"))
        .expect("cache saves");

    // The mapping storage applies when it restores the same file.
    let stored = cache(&root);
    let stored_event = stored
        .get(ACCOUNT)
        .and_then(|snapshot| snapshot.events.first())
        .expect("the stored event");
    let expected = super::view_event(stored_event, true);

    crate::storage::Store::new(root.path())
        .load(&mut state)
        .expect("storage loads the synthetic root");
    assert_eq!(
        state.events,
        vec![expected],
        "one conversion, whichever path read the occurrence"
    );
}

// ---------------------------------------------------------------------------------------------
// Two accounts that share provider calendar and event ids
// ---------------------------------------------------------------------------------------------
//
// Studio and Privat can both hold a Google calendar whose provider id is `primary`, and both
// can receive the same event id. The account scope is the only thing that tells the copies
// apart, so every one of these tests puts the same ids in both accounts on purpose.

const ALPHA: &str = "account-a";
const BETA: &str = "account-b";
const TEAM: &str = "team";

/// A per-account transport. Unlike [`Synthetic`], its answer depends on the account, which is
/// what a same-id fixture needs to show that the runtime routed the right copy.
struct Twin {
    records: Records,
    world: Arc<Mutex<World>>,
}

/// What the twin answers: a catalogue and an event page per (account, provider calendar).
#[derive(Default)]
struct World {
    catalogues: BTreeMap<String, String>,
    events: BTreeMap<(String, String), String>,
    /// Accounts that answer every request with [`Failure::Offline`].
    offline: BTreeSet<String>,
}

impl World {
    /// Both accounts report the provider calendar `primary` and the provider event `shared`.
    fn connected() -> Self {
        let mut world = Self::default();
        for account in [ALPHA, BETA] {
            world.catalogue(account, "Primary");
            world.event(account, PRIMARY, "shared", &format!("{account} meeting"));
        }
        world
    }

    fn catalogue(&mut self, account: &str, summary: &str) {
        self.catalogues.insert(
            account.to_string(),
            format!(
                r##"{{"items":[{{"id":"{PRIMARY}","summary":"{summary}","primary":true,"selected":true,"accessRole":"owner","backgroundColor":"#3b82f6"}}]}}"##
            ),
        );
    }

    /// A catalogue that reports several provider calendars, all visible.
    fn catalogue_of(&mut self, account: &str, summaries: &[(&str, &str)]) {
        let items: Vec<serde_json::Value> = summaries
            .iter()
            .map(|(id, summary)| {
                serde_json::json!({
                    "id": id,
                    "summary": summary,
                    "selected": true,
                    "accessRole": "owner",
                })
            })
            .collect();
        self.catalogues.insert(
            account.to_string(),
            serde_json::json!({ "items": items }).to_string(),
        );
    }

    fn event(&mut self, account: &str, calendar: &str, id: &str, title: &str) {
        self.entry(account, calendar, id, title, None);
    }

    /// One invitation that reached both accounts: the same provider id and iCalendar UID.
    fn invitation(&mut self, account: &str, calendar: &str, id: &str, title: &str, uid: &str) {
        self.entry(account, calendar, id, title, Some(uid));
    }

    fn entry(&mut self, account: &str, calendar: &str, id: &str, title: &str, uid: Option<&str>) {
        let mut item = serde_json::json!({
            "id": id,
            "summary": title,
            "start": {"dateTime": local_time(NOW + 900).to_rfc3339()},
            "end": {"dateTime": local_time(NOW + 2700).to_rfc3339()},
        });
        if let Some(uid) = uid {
            item["iCalUID"] = serde_json::Value::String(uid.to_string());
        }
        let page = serde_json::json!({"items": [item]});
        self.events.insert(
            (account.to_string(), calendar.to_string()),
            page.to_string(),
        );
    }
}

impl Transport for Twin {
    fn get(&mut self, request: &Request) -> Result<String, Failure> {
        for (_, value) in request
            .url
            .query_pairs()
            .filter(|(key, _)| key == "timeMin")
        {
            lock(&self.records.time_min).push(
                chrono::DateTime::parse_from_rfc3339(&value)
                    .unwrap()
                    .timestamp(),
            );
        }
        lock(&self.records.threads).insert(std::thread::current().id());
        lock(&self.records.requests)
            .push((request.account.clone(), request.url.path().to_string()));
        let world = lock(&self.world);
        if world.offline.contains(&request.account) {
            return Err(Failure::Offline);
        }
        let path = request.url.path();
        if path.ends_with("/calendarList") {
            return world
                .catalogues
                .get(&request.account)
                .cloned()
                .ok_or(Failure::Unavailable);
        }
        if let Some(calendar) = path
            .strip_prefix("/calendar/v3/calendars/")
            .and_then(|rest| rest.strip_suffix("/events"))
        {
            return world
                .events
                .get(&(request.account.clone(), calendar.to_string()))
                .cloned()
                .ok_or(Failure::Unavailable);
        }
        panic!("unexpected request path: {path}");
    }
}

struct TwinHarness {
    root: TempRoot,
    records: Records,
    world: Arc<Mutex<World>>,
    runtime: Runtime,
}

fn twin_harness() -> TwinHarness {
    twin_over(TempRoot::new("sync-twin"), World::connected())
}

fn twin_over(root: TempRoot, world: World) -> TwinHarness {
    let records = Records::default();
    let world = Arc::new(Mutex::new(world));
    let runtime = Runtime::new(
        Box::new(Twin {
            records: records.clone(),
            world: Arc::clone(&world),
        }),
        SyncCache::default(),
        root.path().join("event-cache.json"),
    );
    TwinHarness {
        root,
        records,
        world,
        runtime,
    }
}

impl TwinHarness {
    /// A second runtime over the cache this harness saved, as an offline restart would be.
    fn restart(&self) -> Runtime {
        Runtime::new(
            Box::new(Twin {
                records: self.records.clone(),
                world: Arc::clone(&self.world),
            }),
            cache(&self.root),
            self.root.path().join("event-cache.json"),
        )
    }
}

fn twin_account(id: &str) -> Account {
    Account {
        id: id.to_string(),
        display_name: id.to_string(),
        email: format!("{id}@example.test"),
        enabled: true,
    }
}

fn twin_calendar(account: &str, id: &str, selected: bool) -> Calendar {
    Calendar {
        id: id.to_string(),
        account_id: account.to_string(),
        display_name: id.to_string(),
        primary: id == PRIMARY,
        selected,
        alert_enabled: selected,
        lead_override: None,
        color: None,
        access: CalendarAccess::Full,
        options: CalendarOptions::default(),
    }
}

/// A connected state with two accounts, each holding the provider calendar `primary`.
fn two_account_state(now: i64) -> State {
    let mut state = state_at(now);
    state.accounts = vec![twin_account(ALPHA), twin_account(BETA)];
    state.calendars = vec![
        twin_calendar(ALPHA, PRIMARY, true),
        twin_calendar(BETA, PRIMARY, true),
    ];
    state.refresh();
    state
}

fn calendar_of<'a>(state: &'a State, account: &str) -> &'a Calendar {
    state
        .calendars
        .iter()
        .find(|calendar| calendar.account_id == account && calendar.id == PRIMARY)
        .expect("the account holds the shared provider calendar id")
}

fn calendar_of_mut<'a>(state: &'a mut State, account: &str) -> &'a mut Calendar {
    state
        .calendars
        .iter_mut()
        .find(|calendar| calendar.account_id == account && calendar.id == PRIMARY)
        .expect("the account holds the shared provider calendar id")
}

fn event_of<'a>(state: &'a State, account: &str) -> &'a crate::state::Event {
    state
        .events
        .iter()
        .find(|event| event.account_id == account)
        .expect("the account's copy is published")
}

fn requests_of(records: &Records, account: &str) -> Vec<String> {
    lock(&records.requests)
        .iter()
        .filter(|(id, _)| id == account)
        .map(|(_, path)| path.clone())
        .collect()
}

#[test]
fn two_accounts_share_provider_ids_without_sharing_data() {
    let mut h = twin_harness();
    let mut state = two_account_state(NOW);

    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));

    assert_eq!(state.events.len(), 2, "one published copy per account");
    let alpha = event_of(&state, ALPHA).clone();
    let beta = event_of(&state, BETA).clone();
    assert_ne!(
        alpha.id, beta.id,
        "the occurrence key carries the account, not only the provider id"
    );
    assert_eq!(alpha.title, "account-a meeting");
    assert_eq!(beta.title, "account-b meeting");
    assert_eq!(alpha.calendar_id, PRIMARY, "the provider id is unscoped");
    assert_eq!(beta.calendar_id, PRIMARY);
    assert_eq!(
        state
            .event(&alpha.id)
            .map(|event| event.account_id.as_str()),
        Some(ALPHA),
        "a lookup by id reaches this account's copy"
    );
    assert_eq!(
        state.event(&beta.id).map(|event| event.account_id.as_str()),
        Some(BETA)
    );
    assert!(!alpha.from_cache && !beta.from_cache);

    // The same provider calendar path is requested once per account: the account is what
    // routes the read, not the path.
    let expected = [
        "/calendar/v3/users/me/calendarList".to_string(),
        format!("/calendar/v3/calendars/{PRIMARY}/events"),
    ];
    assert_eq!(requests_of(&h.records, ALPHA), expected);
    assert_eq!(requests_of(&h.records, BETA), expected);

    let stored = cache(&h.root);
    let first = stored.get(ALPHA).expect("account-a is cached");
    let second = stored.get(BETA).expect("account-b is cached");
    assert_eq!(
        first.covered,
        BTreeSet::from([format!("{ALPHA}::{PRIMARY}")])
    );
    assert_eq!(
        second.covered,
        BTreeSet::from([format!("{BETA}::{PRIMARY}")])
    );
    assert_eq!(first.events.len(), 1);
    assert_eq!(second.events.len(), 1);
    assert_eq!(first.events[0].title, "account-a meeting");
    assert_eq!(second.events[0].title, "account-b meeting");
    assert_eq!(first.events[0].calendar, format!("{ALPHA}::{PRIMARY}"));
    assert_eq!(second.events[0].calendar, format!("{BETA}::{PRIMARY}"));

    // One catalogue changes. Only that account's metadata follows it; the other copy keeps
    // its own name, colour and choice.
    calendar_of_mut(&mut state, ALPHA).lead_override = Some(300);
    lock(&h.world).catalogue(ALPHA, "Alpha work");
    state.now = local_time(NOW + 120);
    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));

    let alpha_calendar = calendar_of(&state, ALPHA);
    let beta_calendar = calendar_of(&state, BETA);
    assert_eq!(alpha_calendar.display_name, "Alpha work");
    assert_eq!(beta_calendar.display_name, "Primary");
    assert_eq!(
        alpha_calendar.color.as_deref(),
        Some("#3b82f6"),
        "the twin reports one colour for both accounts in this fixture"
    );
    assert!(alpha_calendar.selected && beta_calendar.selected);
    assert!(alpha_calendar.alert_enabled && beta_calendar.alert_enabled);
    assert_eq!(alpha_calendar.lead_override, Some(300));
    assert_eq!(beta_calendar.lead_override, None);
    assert_eq!(state.events.len(), 2, "a rename never drops a meeting");
}

#[test]
fn one_invitation_in_two_accounts_stays_two_distinct_copies() {
    let mut world = World::default();
    for account in [ALPHA, BETA] {
        world.catalogue(account, "Primary");
        world.invitation(account, PRIMARY, "shared", "Sync", "uid-shared");
    }
    let mut h = twin_over(TempRoot::new("sync-twin-invite"), world);
    let mut state = two_account_state(NOW);

    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));

    // The provider id, title, uid and times are identical. Only the account differs, and
    // the sync layer must publish both: grouping verified copies is the scheduler's job.
    assert_eq!(state.events.len(), 2);
    assert_eq!(event_of(&state, ALPHA).title, "Sync");
    assert_eq!(event_of(&state, BETA).title, "Sync");
    assert_eq!(
        event_of(&state, ALPHA).ical_uid.as_deref(),
        Some("uid-shared")
    );
    assert_eq!(
        event_of(&state, BETA).ical_uid.as_deref(),
        Some("uid-shared")
    );
    let alpha = event_of(&state, ALPHA).id.clone();
    let beta = event_of(&state, BETA).id.clone();
    assert_ne!(alpha, beta, "two accounts, two occurrence keys");
    assert_eq!(
        state.event(&alpha).map(|event| event.account_id.as_str()),
        Some(ALPHA)
    );
    assert_eq!(
        state.event(&beta).map(|event| event.account_id.as_str()),
        Some(BETA)
    );
    assert!(state.events.iter().all(|event| !event.from_cache));

    let stored = cache(&h.root);
    for (account, uid) in [(ALPHA, "uid-shared"), (BETA, "uid-shared")] {
        let snapshot = stored.get(account).expect("each account keeps its copy");
        assert_eq!(snapshot.events.len(), 1);
        assert_eq!(snapshot.events[0].ical_uid.as_deref(), Some(uid));
        assert_eq!(snapshot.events[0].calendar, format!("{account}::{PRIMARY}"));
    }
}

#[test]
fn a_selection_names_the_copy_in_one_account_only() {
    let mut h = twin_harness();
    let mut state = two_account_state(NOW);
    calendar_of_mut(&mut state, BETA).selected = false;
    calendar_of_mut(&mut state, BETA).alert_enabled = false;
    state.refresh();

    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));

    assert_eq!(state.events.len(), 1, "only the selected copy is fetched");
    assert_eq!(state.events[0].account_id, ALPHA);
    assert!(
        requests_of(&h.records, BETA)
            .iter()
            .all(|path| path.ends_with("/calendarList")),
        "an unselected copy never reads its events"
    );
    let stored = cache(&h.root);
    assert_eq!(
        stored.get(ALPHA).expect("cached").covered,
        BTreeSet::from([format!("{ALPHA}::{PRIMARY}")])
    );
    let beta = stored.get(BETA).expect("cached");
    assert!(beta.covered.is_empty());
    assert!(beta.events.is_empty());
    assert!(
        !calendar_of(&state, BETA).selected,
        "the choice is untouched"
    );

    // Move the selection to the other account's copy of the same provider id.
    calendar_of_mut(&mut state, ALPHA).selected = false;
    calendar_of_mut(&mut state, ALPHA).alert_enabled = false;
    calendar_of_mut(&mut state, BETA).selected = true;
    calendar_of_mut(&mut state, BETA).alert_enabled = true;
    state.refresh();
    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));

    assert_eq!(state.events.len(), 1);
    assert_eq!(state.events[0].account_id, BETA);
    let stored = cache(&h.root);
    assert!(stored.get(ALPHA).expect("cached").covered.is_empty());
    assert!(stored.get(ALPHA).expect("cached").events.is_empty());
    assert_eq!(
        stored.get(BETA).expect("cached").covered,
        BTreeSet::from([format!("{BETA}::{PRIMARY}")])
    );
    assert!(!calendar_of(&state, ALPHA).selected);
    assert!(calendar_of(&state, BETA).alert_enabled);
}

#[test]
fn one_accounts_failure_keeps_the_other_live_and_its_removal_clears_the_line() {
    let mut h = twin_harness();
    let mut state = two_account_state(NOW);
    calendar_of_mut(&mut state, ALPHA).lead_override = Some(600);
    state
        .settings
        .calendar_aliases
        .push((format!("{ALPHA}::{PRIMARY}"), "Alpha alias".into()));

    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));
    assert!(state.events.iter().all(|event| !event.from_cache));

    // Only account-b loses its connection.
    lock(&h.world).offline.insert(BETA.to_string());
    state.now = local_time(NOW + 60);
    h.runtime.request(&state);
    assert!(h.runtime.settle(&mut state));

    assert_eq!(state.events.len(), 2, "the cached copy is still shown");
    assert!(!event_of(&state, ALPHA).from_cache, "account-a is live");
    assert!(event_of(&state, BETA).from_cache, "account-b is cached");
    assert_eq!(state.warnings.status.as_deref(), Some(REFRESH_FAILED));
    let stored = cache(&h.root);
    assert_eq!(
        stored.get(ALPHA).map(|snapshot| snapshot.fetched_at),
        Some(NOW + 60),
        "the live account advanced"
    );
    assert_eq!(
        stored.get(BETA).map(|snapshot| snapshot.fetched_at),
        Some(NOW),
        "the failed account never borrows the other's timestamp"
    );
    // A failed catalogue never erases the choice it could not confirm.
    let beta_calendar = calendar_of(&state, BETA);
    assert!(beta_calendar.selected && beta_calendar.alert_enabled);
    assert_eq!(beta_calendar.display_name, "Primary");

    // The failing account is removed. The survivor keeps its meeting, its choices and its
    // alias, and the status line about the failure goes with the removed account.
    state.publish_accounts(vec![twin_account(ALPHA)]);
    h.runtime.poll(&mut state);

    assert_eq!(state.events.len(), 1);
    assert_eq!(state.events[0].account_id, ALPHA);
    assert!(!state.events[0].from_cache);
    assert_eq!(state.warnings.status, None);
    let stored = cache(&h.root);
    assert!(stored.get(BETA).is_none(), "the removed copy keeps no data");
    assert_eq!(
        stored.get(ALPHA).map(|snapshot| snapshot.fetched_at),
        Some(NOW + 60)
    );
    let alpha_calendar = calendar_of(&state, ALPHA);
    assert!(alpha_calendar.selected && alpha_calendar.alert_enabled);
    assert_eq!(alpha_calendar.lead_override, Some(600));
    assert_eq!(state.calendar_name(&state.events[0]), "Alpha alias");
    assert!(
        h.runtime.next_refresh_at().is_some(),
        "the survivor still refreshes"
    );
}

#[test]
fn removing_one_account_mid_fetch_discards_its_result_and_keeps_the_survivor() {
    let mut h = twin_harness();
    let mut state = two_account_state(NOW);
    h.runtime.request(&state);

    // account-b is removed while the two-account generation is in flight.
    state.publish_accounts(vec![twin_account(ALPHA)]);
    h.runtime.request(&state);

    // The first completion is stale: it carries data for an account that is gone.
    h.runtime.settle(&mut state);
    assert!(
        state.events.is_empty(),
        "a removed account's result never reaches the state"
    );
    assert!(cache(&h.root).get(BETA).is_none());

    // The replacement generation reads only the survivor.
    assert!(h.runtime.settle(&mut state));
    assert_eq!(state.events.len(), 1);
    assert_eq!(state.events[0].account_id, ALPHA);
    assert_eq!(state.events[0].title, "account-a meeting");
    assert!(!state.events[0].from_cache);
    assert!(cache(&h.root).get(ALPHA).is_some());
    assert!(cache(&h.root).get(BETA).is_none());
    assert!(
        requests_of(&h.records, BETA).len() <= 2,
        "the removed account was read once per endpoint at most, all of it discarded"
    );
}

#[test]
fn an_offline_restart_shows_both_accounts_cached_meetings_and_keeps_their_choices() {
    let mut h = twin_harness();
    let mut live = two_account_state(NOW);
    calendar_of_mut(&mut live, ALPHA).alert_enabled = false;
    calendar_of_mut(&mut live, ALPHA).lead_override = Some(120);
    live.settings
        .calendar_aliases
        .push((format!("{ALPHA}::{PRIMARY}"), "Alpha alias".into()));
    h.runtime.request(&live);
    assert!(h.runtime.settle(&mut live));
    assert_eq!(live.events.len(), 2);
    let saved = cache(&h.root);

    // Restart with the same two accounts, the same persisted choices, and no network.
    let mut restarted = h.restart();
    lock(&h.world)
        .offline
        .extend([ALPHA.to_string(), BETA.to_string()]);
    let mut state = two_account_state(NOW + 300);
    calendar_of_mut(&mut state, ALPHA).alert_enabled = false;
    calendar_of_mut(&mut state, ALPHA).lead_override = Some(120);
    state
        .settings
        .calendar_aliases
        .push((format!("{ALPHA}::{PRIMARY}"), "Alpha alias".into()));

    // The cached view is published before any fetch has landed.
    restarted.poll(&mut state);
    assert_eq!(state.events.len(), 2, "saved meetings appear immediately");
    assert!(state.events.iter().all(|event| event.from_cache));

    // The failed fetch changes nothing except the status line.
    restarted.settle(&mut state);
    assert_eq!(state.events.len(), 2);
    assert_eq!(event_of(&state, ALPHA).title, "account-a meeting");
    assert_eq!(event_of(&state, BETA).title, "account-b meeting");
    assert!(state.events.iter().all(|event| event.from_cache));
    assert_eq!(
        state.warnings.status.as_deref(),
        Some(
            "2 calendar accounts could not be refreshed. Saved meetings are shown where available."
        )
    );
    assert_eq!(
        cache(&h.root),
        saved,
        "an offline restart never rewrites either account's snapshot"
    );

    // Choices and aliases survive the restart, and stay per account despite the shared id.
    let alpha_calendar = calendar_of(&state, ALPHA);
    let beta_calendar = calendar_of(&state, BETA);
    assert!(alpha_calendar.selected);
    assert!(!alpha_calendar.alert_enabled);
    assert_eq!(alpha_calendar.lead_override, Some(120));
    assert_eq!(beta_calendar.lead_override, None);
    assert!(beta_calendar.alert_enabled);
    assert_eq!(state.calendar_name(event_of(&state, ALPHA)), "Alpha alias");
    assert_eq!(state.calendar_name(event_of(&state, BETA)), "Primary");
    assert_eq!(restarted.next_refresh_at(), Some(NOW + 360));
}

// ---------------------------------------------------------------------------------------------
// Incomplete coverage: an explicitly selected calendar the catalogue stops returning
// ---------------------------------------------------------------------------------------------
//
// Google can stop returning a calendar from `calendarList` while the share itself still
// exists (for example a revoked share). The person's selection is kept on purpose, so the
// catalogue is "successful" and nothing fails — yet part of the selection was never read.

/// Both accounts share `primary`; account-a also reports `team`.
fn shared_then_team_world() -> World {
    let mut world = World::default();
    world.catalogue_of(ALPHA, &[(PRIMARY, "Primary"), (TEAM, "Team")]);
    world.catalogue(BETA, "Primary");
    world.event(ALPHA, PRIMARY, "shared", "account-a meeting");
    world.event(ALPHA, TEAM, "team-meeting", "Team meeting");
    world.event(BETA, PRIMARY, "shared", "account-b meeting");
    world
}

/// The same two accounts, with account-a's team calendar explicitly selected.
fn shared_then_team_state(now: i64) -> State {
    let mut state = two_account_state(now);
    state.calendars.push(twin_calendar(ALPHA, TEAM, true));
    state.refresh();
    state
}

fn team_reads(records: &Records) -> usize {
    requests_of(records, ALPHA)
        .iter()
        .filter(|path| path.ends_with(&format!("/calendars/{TEAM}/events")))
        .count()
}

#[test]
fn sidebar_keeps_earlier_parallel_meetings_without_alerting_on_them() {
    use chrono::{Local, TimeZone};
    let now = Local
        .with_ymd_and_hms(2026, 10, 25, 17, 0, 0)
        .earliest()
        .unwrap();
    let mut world = World::connected();
    for page in world.events.values_mut() {
        *page = serde_json::json!({"items":[{
            "id":"shared", "summary":"Earlier",
            "start":{"dateTime":(now - chrono::Duration::hours(7)).to_rfc3339()},
            "end":{"dateTime":(now - chrono::Duration::hours(6)).to_rfc3339()}
        }]})
        .to_string();
    }
    let mut h = twin_over(TempRoot::new("sidebar-earlier"), world);
    let mut state = two_account_state(now.timestamp());
    state.calendars[0].alert_enabled = false;
    state.settings.visibility.kind = crate::state::VisibilityKind::NextMeetingOnly;
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert_eq!(state.events.len(), 2);
    assert!(state.due().is_empty());
    let day = now.date_naive();
    let midnight = shield_engine::sync::timing::local_day(day, &Local)
        .unwrap()
        .start;
    assert_eq!(*lock(&h.records.time_min), [midnight, midnight]);
    assert_eq!(state.day_events(day).len(), 2);
    assert_eq!(
        state.day_coverage(day),
        crate::state::AgendaCoverage::Complete
    );
    assert_ne!(
        state.day_coverage(day.pred_opt().unwrap()),
        crate::state::AgendaCoverage::Complete
    );
    state.dispatch(crate::state::Action::SetCalendarSelected {
        calendar: format!("{ALPHA}::{PRIMARY}"),
        selected: false,
    });
    assert_eq!(state.day_events(day).len(), 1);
    assert_eq!(state.day_events(day)[0].account_id, BETA);
    assert_eq!(
        state.day_coverage(day),
        crate::state::AgendaCoverage::Unknown
    );
}

#[test]
fn coverage_never_advances_past_the_window_requested_at_dispatch() {
    let mut h = twin_over(TempRoot::new("agenda-end"), World::connected());
    let mut state = two_account_state(NOW);
    state.settings.visibility.kind = crate::state::VisibilityKind::NextDays;
    state.settings.visibility.days = 2;
    h.runtime.request(&state);
    state.advance(local_time(NOW + 90));
    h.runtime.settle(&mut state);
    let end = h.runtime.coordinator.cache().get(ALPHA).unwrap().window.end;
    assert_eq!(state.agenda_coverage_end().timestamp(), end);
    state.advance(local_time(NOW + 3600));
    assert_eq!(state.agenda_coverage_end().timestamp(), end);
    assert_eq!(
        state.agenda_coverage(),
        crate::state::AgendaCoverage::Partial
    );
    state.advance(local_time(end));
    assert_ne!(
        state.agenda_coverage(),
        crate::state::AgendaCoverage::Complete
    );
}

#[test]
fn empty_agenda_is_confirmed_only_after_both_accounts_succeed() {
    use crate::state::AgendaCoverage;
    let mut world = World::connected();
    for page in world.events.values_mut() {
        *page = r#"{"items":[]}"#.into();
    }
    let mut h = twin_over(TempRoot::new("agenda-empty"), world);
    let mut state = two_account_state(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert!(state.events.is_empty());
    assert_eq!(state.agenda_coverage(), AgendaCoverage::Complete);

    lock(&h.world).offline.insert(BETA.into());
    let mut restarted = h.restart();
    let mut restored = two_account_state(NOW + 60);
    restarted.request(&restored);
    restarted.publish_cached(&mut restored);
    restarted.publish_status(&mut restored);
    assert_eq!(restored.agenda_coverage(), AgendaCoverage::Loading);
    restarted.settle(&mut restored);
    assert!(restored.events.is_empty());
    assert_eq!(restored.agenda_coverage(), AgendaCoverage::Partial);
}

#[test]
fn agenda_coverage_requires_a_live_result_for_each_selection() {
    use crate::state::{Action, AgendaCoverage};
    let mut h = twin_over(TempRoot::new("agenda-coverage"), shared_then_team_world());
    let mut state = shared_then_team_state(NOW);
    assert_eq!(state.agenda_coverage(), AgendaCoverage::Unknown);
    h.runtime.request(&state);
    h.runtime.publish_status(&mut state);
    assert_eq!(state.agenda_coverage(), AgendaCoverage::Loading);
    h.runtime.settle(&mut state);
    assert_eq!(state.agenda_coverage(), AgendaCoverage::Complete);
    for selected in [false, true] {
        state.dispatch(Action::SetCalendarSelected {
            calendar: format!("{ALPHA}::{TEAM}"),
            selected,
        });
        assert_eq!(state.agenda_coverage(), AgendaCoverage::Unknown);
        h.runtime.request(&state);
        h.runtime.publish_status(&mut state);
        assert_eq!(state.agenda_coverage(), AgendaCoverage::Loading);
        h.runtime.settle(&mut state);
        assert_eq!(state.agenda_coverage(), AgendaCoverage::Complete);
    }
}

#[test]
fn a_missing_selected_calendar_in_one_account_is_reported() {
    let mut h = twin_over(
        TempRoot::new("sync-twin-coverage"),
        shared_then_team_world(),
    );
    let mut state = shared_then_team_state(NOW);

    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert_eq!(state.events.len(), 3, "both accounts are whole");
    assert_eq!(
        state.agenda_coverage(),
        crate::state::AgendaCoverage::Complete
    );
    assert_eq!(team_reads(&h.records), 1);
    assert!(
        !h.runtime.incomplete_coverage(NOW),
        "a covered selection is not a gap"
    );

    // Google stops returning account-a's team calendar. Both catalogues still succeed.
    lock(&h.world).catalogue(ALPHA, "Primary");
    state.now = local_time(NOW + 60);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert_eq!(
        state.agenda_coverage(),
        crate::state::AgendaCoverage::Partial
    );

    assert_eq!(
        team_reads(&h.records),
        1,
        "the calendar the catalogue stopped reporting is not read again"
    );
    assert_eq!(
        state.events.len(),
        2,
        "the selected calendar's meeting is no longer published"
    );
    assert!(
        state
            .events
            .iter()
            .all(|event| event.title != "Team meeting"),
        "the gap is real: the meeting is gone"
    );
    assert_eq!(
        state.warnings.status, None,
        "a successful catalogue reports no failure, so the gap needs its own signal"
    );
    assert!(
        h.runtime.incomplete_coverage(NOW + 60),
        "one account's explicit selection was not covered"
    );
    // The healthy account is untouched and still publishes live data.
    assert_eq!(event_of(&state, BETA).title, "account-b meeting");
    assert!(!event_of(&state, BETA).from_cache);
}

#[test]
fn incomplete_coverage_is_pending_until_a_fetch_lands() {
    let mut h = twin_over(TempRoot::new("sync-twin-pending"), shared_then_team_world());
    let mut state = shared_then_team_state(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);

    // Create and save the gap: the new snapshot replaces the coverage that held the calendar.
    lock(&h.world).catalogue(ALPHA, "Primary");
    state.now = local_time(NOW + 60);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert!(h.runtime.incomplete_coverage(NOW + 60));

    // A restart reads the cache before any fetch has landed. The stored coverage is still
    // incomplete, but no refresh has reported on it in this process yet.
    let mut restarted = h.restart();
    let mut restarted_state = shared_then_team_state(NOW + 300);
    assert!(
        !restarted.incomplete_coverage(NOW + 300),
        "nothing has been fetched in this process"
    );

    restarted.request(&restarted_state);
    restarted.settle(&mut restarted_state);
    assert!(
        restarted.incomplete_coverage(NOW + 300),
        "the first completion reports the same gap"
    );
}

#[test]
fn incomplete_coverage_ignores_an_explicit_all_off_selection() {
    let mut h = twin_over(TempRoot::new("sync-twin-all-off"), shared_then_team_world());
    let mut state = shared_then_team_state(NOW);
    for calendar in &mut state.calendars {
        calendar.selected = false;
        calendar.alert_enabled = false;
    }
    state.refresh();

    h.runtime.request(&state);
    h.runtime.settle(&mut state);

    assert!(state.events.is_empty());
    assert!(
        requests_of(&h.records, ALPHA)
            .iter()
            .chain(requests_of(&h.records, BETA).iter())
            .all(|path| path.ends_with("/calendarList")),
        "an explicit all-off selection reads no events"
    );
    assert!(
        !h.runtime.incomplete_coverage(NOW),
        "turning every calendar off is a complete, deliberate selection"
    );
}

#[test]
fn incomplete_coverage_leaves_a_failed_fetch_to_the_status_line() {
    let mut h = twin_over(
        TempRoot::new("sync-twin-coverage-failure"),
        shared_then_team_world(),
    );
    let mut state = shared_then_team_state(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);

    // Create the gap first, so the failed account is both failing and uncovered.
    lock(&h.world).catalogue(ALPHA, "Primary");
    state.now = local_time(NOW + 60);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert!(h.runtime.incomplete_coverage(NOW + 60));

    // A failed fetch is a failure, not a coverage gap: the status line already owns it.
    lock(&h.world).offline.insert(ALPHA.to_string());
    state.now = local_time(NOW + 120);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);

    assert_eq!(state.warnings.status.as_deref(), Some(REFRESH_FAILED));
    assert_eq!(
        state.agenda_coverage(),
        crate::state::AgendaCoverage::Partial
    );
    assert!(
        !h.runtime.incomplete_coverage(NOW + 120),
        "a failed account is reported by the status line, not by coverage"
    );
}

#[test]
fn incomplete_coverage_ignores_a_cache_written_after_the_clock() {
    let mut h = twin_over(
        TempRoot::new("sync-twin-coverage-clock"),
        shared_then_team_world(),
    );
    let mut state = shared_then_team_state(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);

    // Save the gap, so the cache itself is incomplete.
    lock(&h.world).catalogue(ALPHA, "Primary");
    state.now = local_time(NOW + 60);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert!(h.runtime.incomplete_coverage(NOW + 60));

    // A restart whose clock is behind the cache. The stored fetch time is in the future, so
    // only "fetched in this process" keeps the cache from raising the signal by itself.
    let mut restarted = h.restart();
    let restarted_state = shared_then_team_state(NOW - 300);
    restarted.request(&restarted_state);
    assert!(
        !restarted.incomplete_coverage(NOW - 300),
        "nothing has been fetched in this process, whatever the stored timestamps say"
    );
}

#[test]
fn incomplete_coverage_waits_for_the_fetch_that_covers_a_new_selection() {
    let mut h = twin_over(
        TempRoot::new("sync-twin-pending-tick"),
        shared_then_team_world(),
    );
    let mut state = two_account_state(NOW);
    state.calendars.push(twin_calendar(ALPHA, TEAM, false));
    state.refresh();

    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert_eq!(
        team_reads(&h.records),
        0,
        "the unselected calendar is not read"
    );
    assert!(!h.runtime.incomplete_coverage(NOW));

    // The person ticks the team calendar. Its refresh is now in flight, so the selection is
    // not covered yet — but that is pending, not a gap.
    state
        .calendars
        .iter_mut()
        .find(|calendar| calendar.account_id == ALPHA && calendar.id == TEAM)
        .expect("account-a holds the team calendar")
        .selected = true;
    state.refresh();
    state.now = local_time(NOW);
    h.runtime.request(&state);
    assert!(
        !h.runtime.incomplete_coverage(NOW),
        "a fetch for the new selection has not landed yet"
    );

    h.runtime.settle(&mut state);
    assert_eq!(team_reads(&h.records), 1, "the new selection was fetched");
    assert!(
        !h.runtime.incomplete_coverage(NOW + 60),
        "the completed fetch covers it"
    );
}

// ---------------------------------------------------------------------------------------------
// Several desktop clients behind one agenda
// ---------------------------------------------------------------------------------------------
//
// Each Google desktop client has its own provider and transport. Every test below uses two
// clients over one cache file, so a routing or trimming mistake shows up as one client's
// meeting in the other's account.

const CLIENT_ONE: &str = "client-1";
const CLIENT_TWO: &str = "client-2";

/// One client's transport gate: closed keeps its worker blocked inside a request.
type Gate = (Mutex<bool>, std::sync::Condvar);

fn closed_gate() -> Arc<Gate> {
    Arc::new((Mutex::new(false), std::sync::Condvar::new()))
}

fn opened_gate() -> Arc<Gate> {
    Arc::new((Mutex::new(true), std::sync::Condvar::new()))
}

fn open(gate: &Arc<Gate>) {
    let (lock, ready) = &**gate;
    *lock.lock().unwrap_or_else(|error| error.into_inner()) = true;
    ready.notify_all();
}

/// Holds the next request at the gate without releasing a running one.
fn close(gate: &Arc<Gate>) {
    let (lock, _) = &**gate;
    *lock.lock().unwrap_or_else(|error| error.into_inner()) = false;
}

/// A per-client transport over its own world, optionally held until the test opens the gate.
struct ClientTransport {
    twin: Twin,
    gate: Option<Arc<Gate>>,
}

impl Transport for ClientTransport {
    fn get(&mut self, request: &Request) -> Result<String, Failure> {
        if let Some(gate) = &self.gate {
            let (lock, ready) = &**gate;
            let mut open = lock.lock().unwrap_or_else(|error| error.into_inner());
            while !*open {
                open = ready.wait(open).unwrap_or_else(|error| error.into_inner());
            }
        }
        self.twin.get(request)
    }
}

struct ClientSetup {
    records: Records,
    world: Arc<Mutex<World>>,
    gate: Option<Arc<Gate>>,
    /// The account this client's provider reports as needing a sign-in again.
    reconnect: Option<(String, Arc<AtomicBool>)>,
}

fn setup(world: World) -> ClientSetup {
    ClientSetup {
        records: Records::default(),
        world: Arc::new(Mutex::new(world)),
        gate: None,
        reconnect: None,
    }
}

impl ClientSetup {
    /// Gives this client the provider signal the production transport reports after a fetch.
    fn with_reconnect(mut self, account: &str) -> Self {
        self.reconnect = Some((account.to_string(), Arc::new(AtomicBool::new(false))));
        self
    }
}

/// One account's own world: a catalogue with `primary` and one meeting on it.
fn one_client_world(account: &str, event_id: &str) -> World {
    let mut world = World::default();
    world.catalogue(account, "Primary");
    world.event(account, PRIMARY, event_id, &format!("{account} meeting"));
    world
}

struct CombinedHarness {
    root: TempRoot,
    clients: BTreeMap<&'static str, ClientSetup>,
    combined: Combined,
}

fn combined_harness() -> CombinedHarness {
    combined_with(
        TempRoot::new("sync-combined"),
        vec![
            (
                CLIENT_ONE,
                setup(one_client_world(ALPHA, "shared-alpha")).with_reconnect(ALPHA),
            ),
            (
                CLIENT_TWO,
                setup(one_client_world(BETA, "shared-beta")).with_reconnect(BETA),
            ),
        ],
    )
}

fn combined_with(root: TempRoot, clients: Vec<(&'static str, ClientSetup)>) -> CombinedHarness {
    let (combined, clients) = combined_over(&root, clients);
    CombinedHarness {
        root,
        clients,
        combined,
    }
}

/// Builds an owner over the cache already at `root`, as a relaunch would.
fn combined_over(
    root: &TempRoot,
    clients: Vec<(&'static str, ClientSetup)>,
) -> (Combined, BTreeMap<&'static str, ClientSetup>) {
    let path = root.path().join("event-cache.json");
    let cache = cache(root);
    let mut combined = Combined::new();
    let mut setups = BTreeMap::new();
    for (client, setup) in clients {
        let transport = Box::new(ClientTransport {
            twin: Twin {
                records: setup.records.clone(),
                world: Arc::clone(&setup.world),
            },
            gate: setup.gate.clone(),
        });
        let runtime = match &setup.reconnect {
            Some((account, required)) => {
                let account = account.clone();
                let required = Arc::clone(required);
                Runtime::new_with_reconnect(transport, cache.clone(), path.clone(), move || {
                    if required.load(Ordering::SeqCst) {
                        vec![account.clone()]
                    } else {
                        Vec::new()
                    }
                })
            }
            None => Runtime::new(transport, cache.clone(), path.clone()),
        };
        combined.insert(client.to_string(), runtime);
        setups.insert(client, setup);
    }
    (combined, setups)
}

impl CombinedHarness {
    fn records(&self, client: &str) -> &Records {
        &self.clients[client].records
    }

    fn world(&self, client: &str) -> Arc<Mutex<World>> {
        Arc::clone(&self.clients[client].world)
    }

    /// What the client's provider answers after a fetch: a sign-in is needed, or not.
    fn require_reconnect(&self, client: &str, required: bool) {
        let (_, flag) = self.clients[client]
            .reconnect
            .as_ref()
            .expect("the harness gives every client a reconnect signal");
        flag.store(required, Ordering::SeqCst);
    }

    /// Takes the account offline, or brings it back, without touching its saved data.
    fn set_offline(&self, client: &str, account: &str, offline: bool) {
        let world = self.world(client);
        let mut world = lock(&world);
        if offline {
            world.offline.insert(account.to_string());
        } else {
            world.offline.remove(account);
        }
    }

    fn runtime_mut(&mut self, client: &str) -> &mut Runtime {
        &mut self
            .combined
            .clients
            .get_mut(client)
            .expect("the harness inserted this client")
            .runtime
    }

    /// A new owner over the cache this harness saved, inserting only `insert`.
    fn restart(&self, insert: &[&'static str]) -> Combined {
        let clients = insert
            .iter()
            .map(|client| {
                let setup = &self.clients[client];
                (
                    *client,
                    ClientSetup {
                        records: setup.records.clone(),
                        world: Arc::clone(&setup.world),
                        gate: setup.gate.clone(),
                        reconnect: setup.reconnect.clone(),
                    },
                )
            })
            .collect();
        combined_over(&self.root, clients).0
    }
}

/// Two connected accounts, one bound to each client.
fn combined_state(now: i64) -> State {
    let mut state = two_account_state(now);
    state.seed_google_clients_for_test(
        &[CLIENT_ONE, CLIENT_TWO],
        &[(ALPHA, CLIENT_ONE), (BETA, CLIENT_TWO)],
    );
    state.refresh();
    state
}

#[test]
fn two_clients_fetch_their_own_accounts_and_publish_one_agenda() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);

    h.combined.request(&state);
    h.combined.settle(&mut state);

    assert!(
        !requests_of(h.records(CLIENT_ONE), ALPHA).is_empty(),
        "the first client fetched its own account"
    );
    assert!(
        requests_of(h.records(CLIENT_ONE), BETA).is_empty(),
        "no transport reaches the other client's account"
    );
    assert!(
        requests_of(h.records(CLIENT_TWO), ALPHA).is_empty(),
        "routing stays one client per account"
    );
    assert!(!event_of(&state, ALPHA).from_cache);
    assert!(!event_of(&state, BETA).from_cache);
    assert_eq!(state.events.len(), 2, "one agenda holds both clients");

    let saved = cache(&h.root);
    assert!(
        saved.get(ALPHA).is_some(),
        "the merged cache holds the first"
    );
    assert!(saved.get(BETA).is_some(), "and the second client's account");
}

#[test]
fn one_client_refresh_never_trims_another_clients_cache() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);
    let idle = cache(&h.root)
        .get(BETA)
        .cloned()
        .expect("the second client saved its account");

    // Only the first client fetches again; the second does not take part in this turn.
    state.now = local_time(NOW + 61);
    h.runtime_mut(CLIENT_ONE).request(&state);
    h.runtime_mut(CLIENT_ONE).settle_quiet(&mut state);
    h.combined.poll(&mut state, true);

    let saved = cache(&h.root);
    assert_eq!(
        saved.get(BETA),
        Some(&idle),
        "an idle client keeps every cached meeting"
    );
    assert_eq!(
        saved.get(ALPHA).map(|snapshot| snapshot.fetched_at),
        Some(NOW + 61),
        "the refreshing client's own account moved on"
    );
}

#[test]
fn a_failed_client_keeps_its_saved_meetings_while_the_other_stays_fresh() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);

    lock(&h.world(CLIENT_TWO)).offline.insert(BETA.to_string());
    let mut restarted = h.restart(&[CLIENT_ONE, CLIENT_TWO]);
    restarted.request(&state);
    restarted.settle(&mut state);

    assert!(
        !event_of(&state, ALPHA).from_cache,
        "the healthy client is live"
    );
    assert!(
        event_of(&state, BETA).from_cache,
        "the failed client still shows its saved meeting"
    );
    assert_eq!(
        state.warnings.status,
        Some(REFRESH_FAILED.to_string()),
        "one failing client is a visible status"
    );
    assert!(
        cache(&h.root).get(BETA).is_some(),
        "a failed fetch keeps the last known rows"
    );
}

#[test]
fn draining_a_held_fetch_never_enqueues_replacement_work() {
    let mut two = setup(one_client_world(BETA, "shared-beta"));
    let gate = closed_gate();
    two.gate = Some(Arc::clone(&gate));
    let mut h = combined_with(TempRoot::new("sync-draining"), vec![(CLIENT_TWO, two)]);
    let (wake, ready) = std::sync::mpsc::channel();
    h.combined.set_wake(Arc::new(move || {
        let _ = wake.send(());
    }));
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    assert!(!h.combined.drained(CLIENT_TWO));
    h.combined.poll(&mut state, true);
    let after_poll = h.runtime_mut(CLIENT_TWO).pending();
    h.combined.request(&state);
    h.combined.request_client(CLIENT_TWO, &state);
    let after_requests = h.runtime_mut(CLIENT_TWO).pending();
    open(&gate);
    assert_eq!((after_poll, after_requests), (1, 1));
    ready
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert!(h.combined.drained(CLIENT_TWO));
    assert!(state.events.iter().all(|event| event.account_id != BETA));
    // A refused replacement keeps the old runtime. Its next poll must resume.
    h.combined.poll(&mut state, true);
    h.combined.settle(&mut state);
    assert!(!event_of(&state, BETA).from_cache);
}

#[test]
fn a_held_client_cannot_block_another_clients_result() {
    let one = setup(one_client_world(ALPHA, "shared-alpha"));
    let mut two = setup(one_client_world(BETA, "shared-beta"));
    let gate = closed_gate();
    two.gate = Some(Arc::clone(&gate));
    let mut h = combined_with(
        TempRoot::new("sync-combined-held"),
        vec![(CLIENT_ONE, one), (CLIENT_TWO, two)],
    );
    let mut state = combined_state(NOW);
    h.combined.request(&state);

    // The first client's worker lands while the second is still inside its request.
    h.runtime_mut(CLIENT_ONE).settle_quiet(&mut state);
    h.combined.poll(&mut state, true);
    assert!(!event_of(&state, ALPHA).from_cache);
    assert!(
        !state.events.iter().any(|event| event.account_id == BETA),
        "a held client publishes nothing yet"
    );
    assert_ne!(
        state.warnings.status,
        Some(REFRESH_FAILED.to_string()),
        "held is not failed"
    );

    open(&gate);
    h.combined.settle(&mut state);
    assert!(
        !event_of(&state, BETA).from_cache,
        "the held result still lands"
    );
}

#[test]
fn removing_a_client_drops_only_its_meetings_and_cache() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);
    assert!(cache(&h.root).get(BETA).is_some());

    assert!(h.combined.drained(CLIENT_TWO));
    h.combined.remove(CLIENT_TWO);
    h.combined.poll(&mut state, true);

    assert!(
        !state.events.iter().any(|event| event.account_id == BETA),
        "a removed client publishes no meeting, even from its cache"
    );
    assert!(
        cache(&h.root).get(BETA).is_none(),
        "a removed client leaves no stale cache"
    );
    assert!(
        cache(&h.root).get(ALPHA).is_some(),
        "the other client keeps its data"
    );
    assert!(!event_of(&state, ALPHA).from_cache);

    // A later refresh and a relaunch must not resurrect the retired accounts from any copy:
    // not the remaining runtime's starting cache, and not the file this owner wrote.
    state.now = local_time(NOW + 61);
    h.combined.poll(&mut state, true);
    h.combined.settle(&mut state);
    assert!(!state.events.iter().any(|event| event.account_id == BETA));
    assert!(cache(&h.root).get(BETA).is_none());

    let mut restarted = h.restart(&[CLIENT_ONE]);
    restarted.request(&state);
    restarted.settle(&mut state);
    assert!(
        !state.events.iter().any(|event| event.account_id == BETA),
        "a restart shows nothing of the removed client"
    );
    assert!(!event_of(&state, ALPHA).from_cache);
}

#[test]
fn an_unbound_account_is_never_fetched_and_keeps_its_saved_meetings() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);

    // A relaunch that knows only the first client: the second account has no binding.
    state.seed_google_clients_for_test(&[CLIENT_ONE], &[(ALPHA, CLIENT_ONE)]);
    state.refresh();
    let mut restarted = h.restart(&[CLIENT_ONE]);
    restarted.request(&state);
    restarted.settle(&mut state);

    assert!(
        event_of(&state, BETA).from_cache,
        "an unbound account shows its saved meeting"
    );
    assert!(!event_of(&state, ALPHA).from_cache);
    assert!(
        requests_of(h.records(CLIENT_ONE), BETA).is_empty(),
        "only bound accounts are routed to a transport"
    );
    assert!(
        cache(&h.root).get(BETA).is_some(),
        "only an explicit removal drops an account's cache"
    );
}

// ---------------------------------------------------------------------------------------------
// Reconnect and same-id reconfiguration
// ---------------------------------------------------------------------------------------------

/// The status line a lapsed sign-in shows.
const NEEDS_AUTHORIZATION: &str = "Google Calendar needs authorization. Reconnect in Settings.";

#[test]
fn a_reconnected_client_refreshes_alone_and_clears_its_authorization_line() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);

    // The second client's sign-in lapses: its fetch fails and its provider asks for a
    // reconnect. The first client is untouched by that failure.
    h.require_reconnect(CLIENT_TWO, true);
    h.set_offline(CLIENT_TWO, BETA, true);
    h.combined.request_client(CLIENT_TWO, &state);
    h.combined.settle(&mut state);
    assert_eq!(
        state.warnings.status,
        Some(NEEDS_AUTHORIZATION.to_string()),
        "a lapsed sign-in is its own line"
    );
    let peer = h.records(CLIENT_ONE).count();

    // The person signs the same identity in again: same client id, same account, no new
    // runtime. The forced request must fetch again even though nothing about it changed.
    h.require_reconnect(CLIENT_TWO, false);
    h.set_offline(CLIENT_TWO, BETA, false);
    h.combined.request_client(CLIENT_TWO, &state);
    h.combined.settle(&mut state);

    assert_eq!(
        h.records(CLIENT_ONE).count(),
        peer,
        "the peer is not refreshed for another client's reconnect"
    );
    assert_eq!(state.warnings.status, None, "the line clears on success");
    assert!(
        !event_of(&state, BETA).from_cache,
        "the reconnected client's meeting is live again"
    );
}

#[test]
fn a_same_id_detach_keeps_the_latest_merged_cache_and_offline_meetings() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);
    let latest = cache(&h.root)
        .get(BETA)
        .cloned()
        .expect("the second client saved its account");

    // Same id, new configuration: the old runtime leaves, its data does not.
    assert!(h.combined.drained(CLIENT_TWO));
    h.combined.detach(CLIENT_TWO);
    h.combined.poll(&mut state, true);

    assert_eq!(
        cache(&h.root).get(BETA),
        Some(&latest),
        "the latest durable rows survive a detach"
    );
    assert!(
        event_of(&state, BETA).from_cache,
        "a detached client still publishes its saved meetings"
    );
    assert!(!event_of(&state, ALPHA).from_cache);

    // A relaunch reads them offline, with only the remaining client attached.
    h.set_offline(CLIENT_ONE, ALPHA, true);
    let mut restarted = h.restart(&[CLIENT_ONE]);
    restarted.request(&state);
    restarted.settle(&mut state);
    assert!(
        event_of(&state, BETA).from_cache,
        "a restart keeps the detached client's meetings"
    );
}

#[test]
fn a_detached_client_survives_an_inventory_failure_and_a_sibling_refresh() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);
    assert!(h.combined.drained(CLIENT_TWO));
    h.combined.detach(CLIENT_TWO);
    h.combined.poll(&mut state, true);

    // A failed inventory read presents no accounts for one turn. That is not evidence that
    // the person removed anything, so no merged row may be dropped.
    let accounts = state.accounts.clone();
    let calendars = state.calendars.clone();
    state.accounts.clear();
    h.combined.poll(&mut state, true);
    assert!(
        cache(&h.root).get(BETA).is_some(),
        "an inventory failure keeps the durable rows"
    );
    assert!(cache(&h.root).get(ALPHA).is_some());

    // The inventory comes back: both clients' offline meetings return, the detached one
    // from the merged cache.
    state.accounts = accounts;
    state.calendars = calendars;
    state.refresh();
    h.combined.poll(&mut state, true);
    assert!(
        event_of(&state, BETA).from_cache,
        "the detached client's meetings return with the inventory"
    );
    assert!(state.events.iter().any(|event| event.account_id == ALPHA));

    // A sibling refresh writes the merged cache again and must still not prune it.
    state.now = local_time(NOW + 61);
    h.combined.request_client(CLIENT_ONE, &state);
    h.combined.settle(&mut state);
    assert!(event_of(&state, BETA).from_cache);
    assert!(
        cache(&h.root).get(BETA).is_some(),
        "a sibling refresh keeps the detached client's rows"
    );
}

#[test]
fn a_same_id_reconfiguration_refreshes_the_new_runtime_without_losing_the_cache() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);
    let before = cache(&h.root)
        .get(BETA)
        .cloned()
        .expect("the second client saved its account");

    assert!(h.combined.drained(CLIENT_TWO));
    h.combined.detach(CLIENT_TWO);

    // The new configuration answers with a different meeting on the same account.
    let mut replaced = setup(one_client_world(BETA, "reconfigured-beta")).with_reconnect(BETA);
    replaced.records = h.clients[CLIENT_TWO].records.clone();
    let rows = cache(&h.root);
    let path = h.root.path().join("event-cache.json");
    let runtime = Runtime::new(
        Box::new(ClientTransport {
            twin: Twin {
                records: replaced.records.clone(),
                world: Arc::clone(&replaced.world),
            },
            gate: None,
        }),
        rows,
        path,
    );
    h.combined.insert(CLIENT_TWO.to_string(), runtime);
    h.combined.request_client(CLIENT_TWO, &state);
    h.combined.settle(&mut state);

    assert!(
        state
            .events
            .iter()
            .any(|event| event.account_id == BETA && event.title.contains("account-b meeting")),
        "the reconfigured runtime publishes the account's meeting"
    );
    let after = cache(&h.root)
        .get(BETA)
        .cloned()
        .expect("the reconfigured client saved its account");
    assert!(
        after.fetched_at >= before.fetched_at,
        "the same-id replacement refreshes the account"
    );
    assert!(
        !event_of(&state, ALPHA).from_cache,
        "the peer was not reconfigured"
    );
}

#[test]
fn removing_one_account_keeps_the_clients_other_rows_and_the_peers() {
    // One client owns two accounts; the other owns a third.
    let mut first = World::default();
    for (account, event) in [(ALPHA, "shared-alpha"), ("account-c", "shared-gamma")] {
        first.catalogue(account, "Primary");
        first.event(account, PRIMARY, event, &format!("{account} meeting"));
    }
    let mut h = combined_with(
        TempRoot::new("sync-combined-account-removal"),
        vec![
            (CLIENT_ONE, setup(first).with_reconnect(ALPHA)),
            (
                CLIENT_TWO,
                setup(one_client_world(BETA, "shared-beta")).with_reconnect(BETA),
            ),
        ],
    );
    let mut state = two_account_state(NOW);
    state.accounts.push(Account {
        id: "account-c".to_string(),
        display_name: "account-c".to_string(),
        email: "account-c@example.test".to_string(),
        enabled: true,
    });
    state.calendars.push(Calendar {
        account_id: "account-c".to_string(),
        ..twin_calendar(ALPHA, PRIMARY, true)
    });
    state.seed_google_clients_for_test(
        &[CLIENT_ONE, CLIENT_TWO],
        &[
            (ALPHA, CLIENT_ONE),
            ("account-c", CLIENT_ONE),
            (BETA, CLIENT_TWO),
        ],
    );
    state.refresh();

    h.combined.request(&state);
    h.combined.settle(&mut state);
    assert!(cache(&h.root).get("account-c").is_some());

    // A confirmed provider removal is one account, never its client or its peer.
    h.combined.remove_account("account-c");
    h.combined.poll(&mut state, true);

    assert!(
        cache(&h.root).get("account-c").is_none(),
        "the removed account leaves the merged cache"
    );
    assert!(
        cache(&h.root).get(ALPHA).is_some(),
        "the same client's other account keeps its rows"
    );
    assert!(
        cache(&h.root).get(BETA).is_some(),
        "the peer client keeps its rows"
    );
    assert!(
        !state
            .events
            .iter()
            .any(|event| event.account_id == "account-c"),
        "the removed account publishes nothing"
    );
    assert!(!event_of(&state, ALPHA).from_cache);
}

#[test]
fn removing_a_client_after_its_bindings_were_deleted_prunes_its_rows() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);
    assert!(cache(&h.root).get(BETA).is_some());

    // The person confirms the account removals first: the binding and the account go, and
    // the rows must survive that turn rather than disappear with the inventory.
    state
        .settings
        .google_account_clients
        .retain(|(_, client)| client != CLIENT_TWO);
    state.accounts.retain(|account| account.id != BETA);
    state
        .calendars
        .retain(|calendar| calendar.account_id != BETA);
    state.refresh();
    h.combined.poll(&mut state, true);
    assert!(
        cache(&h.root).get(BETA).is_some(),
        "deleting a binding is not evidence for deleting the cache"
    );

    // Confirming the now-empty client is the actual deletion.
    assert!(h.combined.drained(CLIENT_TWO));
    h.combined.remove(CLIENT_TWO);
    h.combined.poll(&mut state, true);
    assert!(
        cache(&h.root).get(BETA).is_none(),
        "removing the client prunes the accounts it used to own"
    );
    assert!(
        cache(&h.root).get(ALPHA).is_some(),
        "the peer keeps its rows"
    );
    assert!(!event_of(&state, ALPHA).from_cache);
}

#[test]
fn a_late_completion_cannot_restore_a_confirmed_account_removal() {
    // One client with two accounts; its transport can be held mid-fetch.
    let mut first = World::default();
    for (account, event) in [(ALPHA, "shared-alpha"), ("account-c", "shared-gamma")] {
        first.catalogue(account, "Primary");
        first.event(account, PRIMARY, event, &format!("{account} meeting"));
    }
    let mut one = setup(first).with_reconnect(ALPHA);
    let gate = opened_gate();
    one.gate = Some(Arc::clone(&gate));
    let mut h = combined_with(
        TempRoot::new("sync-combined-late-removal"),
        vec![
            (CLIENT_ONE, one),
            (
                CLIENT_TWO,
                setup(one_client_world(BETA, "shared-beta")).with_reconnect(BETA),
            ),
        ],
    );
    let mut state = two_account_state(NOW);
    state.accounts.push(Account {
        id: "account-c".to_string(),
        display_name: "account-c".to_string(),
        email: "account-c@example.test".to_string(),
        enabled: true,
    });
    state.calendars.push(Calendar {
        account_id: "account-c".to_string(),
        ..twin_calendar(ALPHA, PRIMARY, true)
    });
    state.seed_google_clients_for_test(
        &[CLIENT_ONE, CLIENT_TWO],
        &[
            (ALPHA, CLIENT_ONE),
            ("account-c", CLIENT_ONE),
            (BETA, CLIENT_TWO),
        ],
    );
    state.refresh();
    h.combined.request(&state);
    h.combined.settle(&mut state);
    assert!(cache(&h.root).get("account-c").is_some());

    // A fetch that still names the account is in flight when the person confirms removal.
    close(&gate);
    h.combined.request(&state);
    h.combined.remove_account("account-c");
    h.combined.poll(&mut state, true);
    assert!(
        cache(&h.root).get("account-c").is_none(),
        "a confirmed removal reaches the file on that turn"
    );

    // The held result names the account and lands after the purge. It must not apply, even
    // though the inventory has not dropped the account yet.
    open(&gate);
    h.combined.settle(&mut state);
    assert!(
        cache(&h.root).get("account-c").is_none(),
        "a late completion cannot restore a removed account"
    );

    // The inventory catches up; nothing brings the account back.
    state
        .settings
        .google_account_clients
        .retain(|(account, _)| account != "account-c");
    state.accounts.retain(|account| account.id != "account-c");
    state
        .calendars
        .retain(|calendar| calendar.account_id != "account-c");
    state.refresh();
    h.combined.poll(&mut state, true);
    h.combined.settle(&mut state);
    assert!(
        !state
            .events
            .iter()
            .any(|event| event.account_id == "account-c"),
        "the removed account publishes nothing"
    );
    assert!(!event_of(&state, ALPHA).from_cache);
}

#[test]
fn a_detached_client_keeps_its_rows_when_another_account_is_removed() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);
    assert!(h.combined.drained(CLIENT_TWO));
    h.combined.detach(CLIENT_TWO);
    h.combined.poll(&mut state, true);

    // Removing one live account is not a detach: the detached client's rows stay.
    state
        .settings
        .google_account_clients
        .retain(|(account, _)| account != ALPHA);
    state.accounts.retain(|account| account.id != ALPHA);
    state
        .calendars
        .retain(|calendar| calendar.account_id != ALPHA);
    state.refresh();
    h.combined.remove_account(ALPHA);
    h.combined.poll(&mut state, true);

    assert!(
        cache(&h.root).get(ALPHA).is_none(),
        "the removed account is gone"
    );
    assert!(
        cache(&h.root).get(BETA).is_some(),
        "a detach keeps its own rows across a peer's account removal"
    );
    assert!(
        event_of(&state, BETA).from_cache,
        "the detached client still publishes its saved meeting"
    );
}

#[test]
fn a_reconnect_clears_the_stale_line_before_its_fetch_lands() {
    let mut two = setup(one_client_world(BETA, "shared-beta")).with_reconnect(BETA);
    let gate = opened_gate();
    two.gate = Some(Arc::clone(&gate));
    let mut h = combined_with(
        TempRoot::new("sync-combined-reconnect"),
        vec![
            (
                CLIENT_ONE,
                setup(one_client_world(ALPHA, "shared-alpha")).with_reconnect(ALPHA),
            ),
            (CLIENT_TWO, two),
        ],
    );
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);

    // The sign-in lapses and its failure is published.
    h.require_reconnect(CLIENT_TWO, true);
    h.set_offline(CLIENT_TWO, BETA, true);
    h.combined.request_client(CLIENT_TWO, &state);
    h.combined.settle(&mut state);
    assert_eq!(state.warnings.status, Some(NEEDS_AUTHORIZATION.to_string()));

    // The person signs in again. The stale line must go with the request, before the new
    // fetch can land.
    h.set_offline(CLIENT_TWO, BETA, false);
    h.require_reconnect(CLIENT_TWO, false);
    close(&gate);
    h.combined.request_client(CLIENT_TWO, &state);
    h.combined.poll(&mut state, true);
    assert_ne!(
        state.warnings.status,
        Some(NEEDS_AUTHORIZATION.to_string()),
        "a reconnect clears the stale authorization line immediately"
    );

    // The fetch lands and the answer stands: no line, live meetings.
    open(&gate);
    h.combined.settle(&mut state);
    assert_eq!(state.warnings.status, None);
    assert!(!event_of(&state, BETA).from_cache);

    // If the provider still needs a sign-in, its completion puts the line back.
    h.require_reconnect(CLIENT_TWO, true);
    h.combined.request_client(CLIENT_TWO, &state);
    h.combined.settle(&mut state);
    assert_eq!(state.warnings.status, Some(NEEDS_AUTHORIZATION.to_string()));
}

#[test]
fn a_superseded_completion_still_clears_the_stale_authorization_line() {
    let mut two = setup(one_client_world(BETA, "shared-beta")).with_reconnect(BETA);
    let gate = opened_gate();
    two.gate = Some(Arc::clone(&gate));
    let mut h = combined_with(
        TempRoot::new("sync-combined-superseded-reconnect"),
        vec![
            (
                CLIENT_ONE,
                setup(one_client_world(ALPHA, "shared-alpha")).with_reconnect(ALPHA),
            ),
            (CLIENT_TWO, two),
        ],
    );
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);

    h.require_reconnect(CLIENT_TWO, true);
    h.set_offline(CLIENT_TWO, BETA, true);
    h.combined.request_client(CLIENT_TWO, &state);
    h.combined.settle(&mut state);
    assert_eq!(state.warnings.status, Some(NEEDS_AUTHORIZATION.to_string()));

    // A forced fetch is in flight; the provider now reports a working sign-in.
    h.set_offline(CLIENT_TWO, BETA, false);
    h.require_reconnect(CLIENT_TWO, false);
    close(&gate);
    h.combined.request_client(CLIENT_TWO, &state);

    // The person changes the selection, so the running generation is superseded. Its
    // payload must not apply, but its answer about the sign-in still counts.
    state
        .calendars
        .iter_mut()
        .find(|calendar| calendar.account_id == BETA)
        .expect("the second account holds its calendar")
        .selected = false;
    state.refresh();
    h.combined.poll(&mut state, true);
    open(&gate);
    h.combined.settle(&mut state);

    assert_eq!(
        state.warnings.status, None,
        "a superseded completion still proves the sign-in works"
    );
}

#[test]
fn an_account_added_again_after_removal_fetches_and_publishes_again() {
    let mut first = World::default();
    for (account, event) in [(ALPHA, "shared-alpha"), ("account-c", "shared-gamma")] {
        first.catalogue(account, "Primary");
        first.event(account, PRIMARY, event, &format!("{account} meeting"));
    }
    let mut h = combined_with(
        TempRoot::new("sync-combined-readd"),
        vec![
            (CLIENT_ONE, setup(first).with_reconnect(ALPHA)),
            (
                CLIENT_TWO,
                setup(one_client_world(BETA, "shared-beta")).with_reconnect(BETA),
            ),
        ],
    );
    let mut state = two_account_state(NOW);
    let gamma = Account {
        id: "account-c".to_string(),
        display_name: "account-c".to_string(),
        email: "account-c@example.test".to_string(),
        enabled: true,
    };
    let gamma_calendar = Calendar {
        account_id: "account-c".to_string(),
        ..twin_calendar(ALPHA, PRIMARY, true)
    };
    state.accounts.push(gamma.clone());
    state.calendars.push(gamma_calendar.clone());
    state.seed_google_clients_for_test(
        &[CLIENT_ONE, CLIENT_TWO],
        &[
            (ALPHA, CLIENT_ONE),
            ("account-c", CLIENT_ONE),
            (BETA, CLIENT_TWO),
        ],
    );
    state.refresh();
    h.combined.request(&state);
    h.combined.settle(&mut state);

    // Removed, then gone from the inventory for a turn.
    h.combined.remove_account("account-c");
    state
        .settings
        .google_account_clients
        .retain(|(account, _)| account != "account-c");
    state.accounts.retain(|account| account.id != "account-c");
    state
        .calendars
        .retain(|calendar| calendar.account_id != "account-c");
    state.refresh();
    h.combined.poll(&mut state, true);
    assert!(cache(&h.root).get("account-c").is_none());

    // Added again: a retirement is not a life sentence.
    state.accounts.push(gamma);
    state.calendars.push(gamma_calendar);
    state.seed_google_clients_for_test(
        &[CLIENT_ONE, CLIENT_TWO],
        &[
            (ALPHA, CLIENT_ONE),
            ("account-c", CLIENT_ONE),
            (BETA, CLIENT_TWO),
        ],
    );
    state.refresh();
    h.combined.poll(&mut state, true);
    h.combined.settle(&mut state);

    assert!(
        cache(&h.root).get("account-c").is_some(),
        "a re-added account fetches and caches again"
    );
    assert!(
        state
            .events
            .iter()
            .any(|event| event.account_id == "account-c"),
        "a re-added account is published again"
    );
}

// ---------------------------------------------------------------------------------------------
// Account diagnostics
//
// Every row is per account: its own last successful completion, its own failure and its own
// retry. A failed attempt and another account's success must leave the timestamp alone.
// ---------------------------------------------------------------------------------------------

#[test]
fn a_refresh_records_its_accounts_last_success() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);

    assert_eq!(
        state.diagnostics.last_success(ACCOUNT),
        Some(NOW),
        "the account's own completion is its last success"
    );
    assert_eq!(
        state.diagnostics.failure(ACCOUNT),
        None,
        "a completed fetch reports no failure"
    );
}

#[test]
fn a_failed_attempt_keeps_the_last_success_it_cannot_replace() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);

    h.fail.store(true, Ordering::SeqCst);
    state.now = local_time(NOW + 120);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);

    assert_eq!(
        state.diagnostics.last_success(ACCOUNT),
        Some(NOW),
        "a failure must not overwrite the last success"
    );
    assert!(
        state.diagnostics.failure(ACCOUNT).is_some(),
        "the failed attempt is reported"
    );
}

#[test]
fn another_accounts_success_never_advances_a_failing_account() {
    let mut h = twin_harness();
    let mut state = two_account_state(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert_eq!(state.diagnostics.last_success(ALPHA), Some(NOW));
    assert_eq!(state.diagnostics.last_success(BETA), Some(NOW));

    lock(&h.world).offline.insert(BETA.to_string());
    state.now = local_time(NOW + 120);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);

    assert_eq!(
        state.diagnostics.last_success(ALPHA),
        Some(NOW + 120),
        "the live account advances"
    );
    assert_eq!(
        state.diagnostics.last_success(BETA),
        Some(NOW),
        "the failing account keeps its own, older success"
    );
    assert_eq!(state.diagnostics.failure(ALPHA), None);
    assert!(
        state.diagnostics.failure(BETA).is_some(),
        "only the failing account reports a failure"
    );
}

#[test]
fn a_saved_last_success_is_visible_before_any_fetch_lands() {
    let mut h = twin_harness();
    let mut state = two_account_state(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);

    // A relaunch reads the cache. Its fetch is held at the gate, so the saved time is all
    // there is when the first turn publishes.
    lock(&h.world).offline.insert(ALPHA.to_string());
    let gate = closed_gate();
    let mut restarted = Runtime::new(
        Box::new(ClientTransport {
            twin: Twin {
                records: h.records.clone(),
                world: Arc::clone(&h.world),
            },
            gate: Some(Arc::clone(&gate)),
        }),
        cache(&h.root),
        h.root.path().join("event-cache.json"),
    );
    let mut relaunched = two_account_state(NOW + 600);
    restarted.poll(&mut relaunched);

    assert_eq!(
        relaunched.diagnostics.last_success(ALPHA),
        Some(NOW),
        "the cached success is shown without a fetch"
    );

    // The held attempt fails. It is reported next to the time it could not replace.
    open(&gate);
    restarted.settle(&mut relaunched);
    assert!(
        relaunched.diagnostics.failure(ALPHA).is_some(),
        "the failed attempt is reported next to the saved success"
    );
    assert_eq!(
        relaunched.diagnostics.last_success(ALPHA),
        Some(NOW),
        "and it never replaces that saved success"
    );
}

#[test]
fn a_superseded_generation_records_neither_success_nor_failure() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    h.runtime.suspend();
    // The held result lands stale; the replacement this turn requests runs afterwards.
    h.runtime.settle(&mut state);

    assert_eq!(
        state.diagnostics.last_success(ACCOUNT),
        None,
        "a discarded payload is not a success"
    );
    assert_eq!(
        state.diagnostics.failure(ACCOUNT),
        None,
        "a discarded payload is not a failure either"
    );
}

#[test]
fn a_removed_account_loses_its_last_success() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert_eq!(state.diagnostics.last_success(ACCOUNT), Some(NOW));

    state.publish_accounts(Vec::new());
    h.runtime.poll(&mut state);

    assert_eq!(
        state.diagnostics.last_success(ACCOUNT),
        None,
        "a removed account keeps no last success"
    );
    assert_eq!(state.diagnostics.failure(ACCOUNT), None);
}

#[test]
fn a_disabled_account_loses_its_last_success() {
    let mut h = harness();
    let mut state = state_at(NOW);
    h.runtime.request(&state);
    h.runtime.settle(&mut state);
    assert_eq!(state.diagnostics.last_success(ACCOUNT), Some(NOW));

    state.accounts[0].enabled = false;
    state.refresh();
    h.runtime.poll(&mut state);

    assert_eq!(
        state.diagnostics.last_success(ACCOUNT),
        None,
        "a paused account keeps no last success"
    );
}

#[test]
fn a_combined_turn_records_each_clients_last_success() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);

    assert_eq!(state.diagnostics.last_success(ALPHA), Some(NOW));
    assert_eq!(state.diagnostics.last_success(BETA), Some(NOW));

    // One client fails. Its account keeps its own time; the peer's success is not borrowed.
    h.set_offline(CLIENT_TWO, BETA, true);
    state.now = local_time(NOW + 120);
    h.combined.request_client(CLIENT_TWO, &state);
    h.combined.settle(&mut state);

    assert_eq!(
        state.diagnostics.last_success(ALPHA),
        Some(NOW),
        "a peer's refresh does not advance this account"
    );
    assert_eq!(
        state.diagnostics.last_success(BETA),
        Some(NOW),
        "the failing client keeps its account's last success"
    );
    assert!(state.diagnostics.failure(BETA).is_some());
    assert_eq!(state.diagnostics.failure(ALPHA), None);
}

#[test]
fn staggered_failed_clients_show_their_own_retry_not_the_host_wakeup() {
    let mut h = combined_harness();
    // Cross a displayed minute boundary before the first client's timer is due.
    let mut state = combined_state(NOW + 30);
    h.set_offline(CLIENT_ONE, ALPHA, true);
    h.set_offline(CLIENT_TWO, BETA, true);
    h.combined.request(&state);
    h.combined.settle(&mut state);
    state.now = local_time(NOW + 60);
    h.combined.request_client(CLIENT_TWO, &state);
    h.combined.settle(&mut state);

    let first = h.runtime_mut(CLIENT_ONE).next_refresh_at().unwrap();
    let second = h.runtime_mut(CLIENT_TWO).next_refresh_at().unwrap();
    assert_eq!(second - first, 30);
    assert_eq!(h.combined.next_refresh_at(), Some(first));
    for (id, deadline) in [(ALPHA, first), (BETA, second)] {
        let lines = crate::diagnostics::account_lines(&state, id);
        let expected = format!("Nächster Versuch: {}", local_time(deadline).format("%H:%M"));
        assert!(lines.last().unwrap().ends_with(&expected), "{lines:?}");
    }
}

#[test]
fn removing_a_client_drops_only_its_diagnostics_rows() {
    let mut h = combined_harness();
    let mut state = combined_state(NOW);
    h.combined.request(&state);
    h.combined.settle(&mut state);

    assert!(h.combined.drained(CLIENT_TWO));
    h.combined.remove(CLIENT_TWO);
    h.combined.poll(&mut state, true);

    assert_eq!(
        state.diagnostics.last_success(BETA),
        None,
        "a removed client's rows go with it, even while the inventory still lists it"
    );
    assert_eq!(
        state.diagnostics.last_success(ALPHA),
        Some(NOW),
        "the peer keeps its own row"
    );
}
