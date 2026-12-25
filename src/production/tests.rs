//! Synthetic end-to-end tests for the production runtime.
//!
//! Every test drives the real [`Session`]: the real `State`, the real engine adapter and the
//! real storage code at a throwaway root. Only the host is replaced, by recording fakes that
//! answer like macOS and touch nothing. No test constructs [`Services::system`]; that
//! constructor does not exist in a test build.
//!
//! The seeds are synthetic: [`crate::demo::state`] is the fixture the rest of the suite uses,
//! written through the real store so the restore path is the one the app uses.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use chrono::{DateTime, Duration, Local};

use shield_engine::calendar::{
    Busy as EngineBusy, EventStatus, EventType as EngineEventType, GoogleCalendarSummary,
    NormalizedEvent, Rsvp as EngineRsvp,
};
use shield_engine::links::{LinkKind as EngineLinkKind, LinkSource, MeetingLink as EngineLink};
use shield_engine::sync::{Snapshot, SyncCache};

mod accounts;
mod clients;
use super::{AUTH_UNAVAILABLE, Services, Session};
use crate::native::browser::{self, Browser, LaunchError};
use crate::native::exec::{Output, Runner};
use crate::native::login::{self, Error as LoginError, State as LoginState};
use crate::native::notifications::{self, MeetingNotification, Permission, PermissionCallback};
use crate::shell::NOTIFICATION_PREFIX;
use crate::state::{
    Action, BrowserKind, BrowserSelection, Effect, FallbackState, HealthAction, HealthLevel,
    LaunchIntent, LinkKind, Preview, State, Surface,
};
use crate::storage;

/// The provider ids the raw demo fixture and the raw cache carry.
const STANDUP_RAW: &str = "standup-2026-09-14";
const DESIGN_REVIEW_RAW: &str = "design-review-2026-09-14";
/// The ids the app publishes: the opaque occurrence key of the same occurrences.
const STANDUP: &str = "9:acct-work12:work-primary18:standup-2026-09-14-";
const DESIGN_REVIEW: &str = "9:acct-work12:work-primary24:design-review-2026-09-14-";

/// The opaque occurrence key the app publishes for one fetched occurrence.
///
/// The cache keeps the provider's raw record; only the presentation key is encoded, so a
/// fixture that names a published event builds the same key the app does.
fn published_id(account: &str, calendar: &str, provider_id: &str) -> String {
    let event = NormalizedEvent {
        id: provider_id.to_string(),
        account: account.to_string(),
        calendar: format!("{account}::{calendar}"),
        title: String::new(),
        start: 0,
        end: 0,
        time_zone: None,
        is_all_day: false,
        event_type: EngineEventType::Default,
        status: EventStatus::Confirmed,
        rsvp: EngineRsvp::Accepted,
        busy: EngineBusy::Busy,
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
    };
    crate::state::OccurrenceKey::from_event(&event).encode()
}

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

/// An explicit temporary root, removed when the test ends.
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "meeting-shield-production-{label}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&path);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn store(&self) -> storage::Store {
        storage::Store::new(&self.path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Records what a service would have done, in order.
#[derive(Clone, Default)]
struct Recorder {
    events: Arc<StdMutex<Vec<String>>>,
}

impl Recorder {
    fn record(&self, line: impl Into<String>) {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        events.push(line.into());
    }

    fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn contains(&self, needle: &str) -> bool {
        self.events().iter().any(|event| event.contains(needle))
    }

    fn count(&self, prefix: &str) -> usize {
        self.events()
            .iter()
            .filter(|event| event.starts_with(prefix))
            .count()
    }
}

/// A browser environment that reads nothing and opens nothing.
struct RecordingBrowser {
    recorder: Recorder,
    fail: bool,
}

impl browser::Environment for RecordingBrowser {
    fn home(&self) -> PathBuf {
        PathBuf::from("/synthetic/home")
    }

    fn list(&self, _directory: &Path) -> io::Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn read(&self, _path: &Path) -> io::Result<String> {
        Err(io::Error::new(io::ErrorKind::NotFound, "synthetic"))
    }

    fn executable(&self, _browser: Browser) -> Option<PathBuf> {
        None
    }

    fn open_url(&self, url: &str) -> Result<(), LaunchError> {
        self.recorder.record(format!("open {url}"));
        if self.fail {
            return Err(LaunchError::LaunchFailed(
                "Synthetic browser launch failed".to_string(),
            ));
        }
        Ok(())
    }

    fn open_url_with(&self, bundle_id: &str, url: &str) -> Result<(), LaunchError> {
        self.recorder.record(format!("open -b {bundle_id} {url}"));
        if self.fail {
            return Err(LaunchError::LaunchFailed(
                "Synthetic browser launch failed".to_string(),
            ));
        }
        Ok(())
    }

    fn spawn(&self, executable: &Path, args: &[String]) -> Result<(), LaunchError> {
        self.recorder
            .record(format!("spawn {} {}", executable.display(), args.join(" ")));
        if self.fail {
            return Err(LaunchError::LaunchFailed(
                "Synthetic browser launch failed".to_string(),
            ));
        }
        Ok(())
    }
}

/// A process runner that starts nothing.
struct RecordingRunner {
    recorder: Recorder,
}

impl Runner for RecordingRunner {
    fn run(&self, program: &str, args: &[String]) -> io::Result<Output> {
        self.recorder
            .record(format!("run {program} {}", args.join(" ")));
        Ok(Output {
            success: true,
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn spawn_detached(&self, program: &str, args: &[String]) -> io::Result<()> {
        self.recorder
            .record(format!("spawn {program} {}", args.join(" ")));
        Ok(())
    }
}

/// A login item that only records.
struct RecordingLogin {
    recorder: Recorder,
    state: LoginState,
}

impl login::Service for RecordingLogin {
    fn state(&self) -> LoginState {
        self.state
    }

    fn set_enabled(&self, enabled: bool) -> Result<LoginState, LoginError> {
        self.recorder.record(format!("set {enabled}"));
        Ok(if enabled {
            LoginState::Enabled
        } else {
            LoginState::Disabled
        })
    }

    fn open_settings(&self) -> Result<(), LoginError> {
        self.recorder.record("settings");
        Ok(())
    }
}

/// A calendar transport that refuses every read, like an unauthenticated session.
struct FailingTransport {
    recorder: Recorder,
}

impl shield_engine::sync::Transport for FailingTransport {
    fn get(
        &mut self,
        request: &shield_engine::sync::Request,
    ) -> Result<String, shield_engine::sync::Failure> {
        self.recorder.record(format!("get {}", request.url));
        Err(shield_engine::sync::Failure::Offline)
    }
}

/// A notification backend that keeps every answer in memory.
struct RecordingPoster {
    recorder: Recorder,
    permission: Permission,
    accepts: bool,
}

impl notifications::Poster for RecordingPoster {
    fn permission(&self, callback: PermissionCallback) {
        callback(self.permission);
    }

    fn request_permission(&self, sound: bool, callback: PermissionCallback) {
        self.recorder.record(format!("request {sound}"));
        callback(self.permission);
    }

    fn post(&self, notification: &MeetingNotification) -> bool {
        self.recorder.record(format!(
            "post {} {} :: {}",
            notification.id, notification.title, notification.body
        ));
        self.accepts
    }

    fn remove(&self, ids: &[String]) {
        self.recorder.record(format!("remove {}", ids.join(",")));
    }
}

/// The injected runtime: one recording fake per host capability.
struct Harness {
    session: Session,
    root: TempRoot,
    browser: Recorder,
    runner: Recorder,
    login: Recorder,
    notifications: Recorder,
}

/// How the fake host behaves for one harness.
#[derive(Clone, Copy, Debug)]
struct Host {
    permission: Permission,
    login: LoginState,
    /// The browser refuses every launch, like a browser that will not start.
    browser_fails: bool,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            permission: Permission::Allowed,
            login: LoginState::Disabled,
            browser_fails: false,
        }
    }
}

impl Harness {
    fn new(label: &str) -> Self {
        Self::with_host(label, Host::default())
    }

    fn with(label: &str, permission: Permission, login: LoginState) -> Self {
        Self::with_host(
            label,
            Host {
                permission,
                login,
                browser_fails: false,
            },
        )
    }

    /// A host whose browser refuses every launch.
    fn refusing(label: &str) -> Self {
        Self::with_host(
            label,
            Host {
                browser_fails: true,
                ..Host::default()
            },
        )
    }

    fn with_host(label: &str, host: Host) -> Self {
        let root = TempRoot::new(label);
        let browser = Recorder::default();
        let runner = Recorder::default();
        let login_recorder = Recorder::default();
        let notifications = Recorder::default();

        let services = Services::with_parts(
            Box::new(RecordingBrowser {
                recorder: browser.clone(),
                fail: host.browser_fails,
            }),
            Box::new(RecordingRunner {
                recorder: runner.clone(),
            }),
            Box::new(RecordingLogin {
                recorder: login_recorder.clone(),
                state: host.login,
            }),
            notifications::Notifications::with_poster(RecordingPoster {
                recorder: notifications.clone(),
                permission: host.permission,
                accepts: host.permission.is_allowed(),
            }),
            Box::new(root.store()),
        );

        Self {
            session: Session::with_services(services),
            root,
            browser,
            runner,
            login: login_recorder,
            notifications,
        }
    }

    fn store(&self) -> storage::Store {
        self.root.store()
    }

    /// Seed this harness's store with `state`.
    fn seed(&self, state: &State) {
        let store = self.store();
        store
            .save(state)
            .expect("the synthetic settings are written");
        seed_fetch(&store, state);
    }

    /// Every recorded host call, for the "nothing left the process" check.
    fn recorded(&self) -> Vec<String> {
        let mut lines = self.browser.events();
        lines.extend(self.runner.events());
        lines.extend(self.login.events());
        lines.extend(self.notifications.events());
        lines
    }
}

/// The synthetic seed: demo data with a deterministic browser selection.
fn seed() -> State {
    let mut state = crate::demo::state();
    state.settings.browser = BrowserSelection::default();
    state
}

/// A session whose store already holds [`seed`].
fn seeded(label: &str) -> Harness {
    let harness = Harness::new(label);
    harness.seed(&seed());
    harness
}

/// Writes the one cache the app may show: a known successful fetch.
///
/// Storage no longer writes the cache from `State::events` — only a real fetch may replace it
/// — so a production fixture seeds the engine's [`SyncCache`] exactly as the sync runtime
/// does, and the app restores it through `storage` and `sync::cache::fallback`.
fn seed_fetch(store: &storage::Store, state: &State) {
    let now = state.now.timestamp();
    let preferences = state.engine.preferences(state);
    let window =
        shield_engine::sync::timing::protective_window(now, &preferences.visibility_window)
            .expect("the synthetic fetch window resolves");
    let mut cache = SyncCache::default();
    for account in &state.accounts {
        let calendars: Vec<GoogleCalendarSummary> = state
            .calendars
            .iter()
            .filter(|calendar| calendar.account_id == account.id)
            .map(|calendar| GoogleCalendarSummary {
                id: format!("{}::{}", account.id, calendar.id),
                source_calendar_id: calendar.id.clone(),
                account: account.id.clone(),
                account_display_name: account.display_name.clone(),
                display_name: calendar.display_name.clone(),
                is_primary: calendar.primary,
                is_selected: calendar.selected,
                color_hex: calendar.color.clone(),
                access_role: None,
            })
            .collect();
        let covered: BTreeSet<String> = calendars
            .iter()
            .filter(|calendar| calendar.is_selected)
            .map(|calendar| calendar.id.clone())
            .collect();
        let events: Vec<NormalizedEvent> = state
            .events
            .iter()
            .filter(|event| event.account_id == account.id)
            .map(engine_event)
            .collect();
        cache.insert(
            account.id.clone(),
            Snapshot {
                calendars,
                events,
                fetched_at: now,
                covered,
                window,
            },
        );
    }
    cache
        .save(&store.cache_path())
        .expect("the synthetic fetch is cached");
}

/// One view event as the engine's fetched occurrence.
fn engine_event(event: &crate::state::Event) -> NormalizedEvent {
    NormalizedEvent {
        id: event.id.clone(),
        account: event.account_id.clone(),
        calendar: format!("{}::{}", event.account_id, event.calendar_id),
        title: event.title.clone(),
        start: event.start.timestamp(),
        end: event.end.timestamp(),
        time_zone: None,
        is_all_day: event.all_day,
        event_type: EngineEventType::Default,
        status: EventStatus::Confirmed,
        rsvp: EngineRsvp::Accepted,
        busy: EngineBusy::Busy,
        recurring_event_id: event.recurring_event_id.clone(),
        ical_uid: event.ical_uid.clone(),
        original_start: event.original_start,
        meeting_room: event.room.clone(),
        location: None,
        description: None,
        conference_links: event
            .links
            .iter()
            .filter_map(|link| {
                EngineLink::new(
                    &link.url,
                    engine_link_kind(link.kind),
                    LinkSource::ConferenceMetadata,
                )
            })
            .collect(),
        html_link: None,
        updated_at: None,
        organizer_domain: None,
        attendee_domains: Vec::new(),
    }
}

fn engine_link_kind(kind: LinkKind) -> EngineLinkKind {
    match kind {
        LinkKind::GoogleMeet => EngineLinkKind::GoogleMeet,
        LinkKind::Zoom => EngineLinkKind::Zoom,
        LinkKind::Teams => EngineLinkKind::Teams,
        LinkKind::Webex => EngineLinkKind::Webex,
        LinkKind::Generic => EngineLinkKind::Generic,
    }
}

/// Polls `seconds` after the state's clock.
fn poll_after(session: &mut Session, state: &mut State, seconds: i64) -> bool {
    let now = state.now + Duration::seconds(seconds);
    session.poll(state, now)
}

// ---------------------------------------------------------------------------------------------
// Start state
// ---------------------------------------------------------------------------------------------

#[test]
fn the_default_start_is_disconnected_and_invents_nothing() {
    let mut harness = Harness::new("disconnected");

    let state = harness.session.initial();

    assert!(state.accounts.is_empty(), "no account is invented");
    assert!(state.calendars.is_empty(), "no calendar is invented");
    assert!(state.events.is_empty(), "no meeting is invented");
    assert!(state.alert.is_empty());
    assert!(state.fallbacks.is_empty());
    assert_eq!(state.surface, Surface::Agenda);
    assert_eq!(state.preview, Preview::Off);
    assert!(
        state.effects.is_empty(),
        "the start queues host work: {:?}",
        state.effects
    );

    assert_eq!(state.health.level, HealthLevel::Unavailable);
    assert_eq!(state.health.title, "Calendar not connected");
    assert!(
        !state.warnings.persistence,
        "an absent store is not an error: {:?}",
        state.warnings
    );
    assert!(harness.recorded().is_empty(), "{:?}", harness.recorded());
}

#[test]
fn a_cached_reminder_is_restored_and_feeds_the_real_engine() {
    let mut harness = seeded("cached");
    let seed = seed();

    let state = harness.session.initial();

    assert!(
        state.event(STANDUP).is_some(),
        "the cached standup is restored: {:?}",
        state.events
    );
    assert_eq!(state.settings.default_lead, seed.settings.default_lead);
    assert_eq!(state.surface, Surface::Alert, "a due reminder is presented");
    assert!(
        state
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Show(Surface::Alert))),
        "the alert surface is announced: {:?}",
        state.effects
    );

    // The engine, not the store, decides what is due.
    let due: Vec<&str> = state.due().iter().map(|event| event.id.as_str()).collect();
    assert!(due.contains(&STANDUP), "due: {due:?}");
    assert!(due.contains(&DESIGN_REVIEW), "due: {due:?}");
    let overlapping = state
        .overlaps()
        .into_iter()
        .find(|cluster| cluster.len() > 1)
        .expect("the two synthetic meetings overlap");
    assert!(
        overlapping.iter().any(|event| event.id == STANDUP),
        "the engine's overlap cluster names the standup"
    );

    // Restored meetings are cached ones, and this build cannot refresh: never "healthy".
    assert_eq!(state.health.level, HealthLevel::Partial);
    assert_eq!(state.health.title, "Partly protected");
    assert!(
        state
            .health
            .schedule
            .contains("Cached meetings may be out of date."),
        "schedule: {}",
        state.health.schedule
    );
    assert!(
        state.health.coverage.contains("in today"),
        "coverage: {}",
        state.health.coverage
    );
    assert!(harness.recorded().is_empty(), "{:?}", harness.recorded());
}

// ---------------------------------------------------------------------------------------------
// Health is never optimistic
// ---------------------------------------------------------------------------------------------

#[test]
fn a_paused_account_is_never_healthy() {
    let mut paused = seed();
    for account in &mut paused.accounts {
        account.enabled = false;
    }
    let harness = Harness::new("paused");
    harness.seed(&paused);

    let mut session = harness.session;
    let state = session.initial();

    assert_eq!(state.health.level, HealthLevel::Unavailable);
    assert_eq!(state.health.title, "Accounts are paused");
    assert_eq!(
        state.health.actions,
        [HealthAction::OpenSettings],
        "a paused app offers settings, not a refresh"
    );
}

#[test]
fn incomplete_selected_calendar_coverage_is_never_healthy() {
    let mut state = seed();
    for event in &mut state.events {
        event.from_cache = false;
    }
    let mut signals = super::Signals {
        sync_available: true,
        notifications_allowed: true,
        reconnect: false,
        incomplete_coverage: false,
        multi_client: false,
    };
    assert_eq!(super::health(&state, signals).level, HealthLevel::Healthy);
    signals.incomplete_coverage = true;
    let status = super::health(&state, signals);
    assert_eq!(status.level, HealthLevel::Partial);
    assert!(status.schedule.contains("selected calendars"));
}

#[test]
fn alerts_on_only_a_paused_account_cannot_protect_an_active_account() {
    let mut state = seed();
    state.accounts[0].enabled = false;
    for calendar in &mut state.calendars {
        calendar.alert_enabled = calendar.account_id == state.accounts[0].id;
    }
    let harness = Harness::new("paused-only-alerts");
    let status = super::health(&state, harness.session.signals(&state));
    assert_eq!(status.level, HealthLevel::Unavailable);
    assert_eq!(status.title, "Alerts are off");
}

#[test]
fn one_paused_account_reads_as_partly_protected() {
    let mut partially_paused = seed();
    partially_paused.accounts[0].enabled = false;
    let harness = Harness::new("one-paused");
    harness.seed(&partially_paused);

    let mut session = harness.session;
    let state = session.initial();

    assert_eq!(state.health.level, HealthLevel::Partial);
    assert!(
        state
            .health
            .schedule
            .contains("One connected account is paused."),
        "schedule: {}",
        state.health.schedule
    );
}

#[test]
fn a_denied_notification_permission_is_never_healthy() {
    let harness = Harness::with("denied-health", Permission::Denied, LoginState::Disabled);
    harness.seed(&seed());

    let mut session = harness.session;
    let state = session.initial();

    assert_eq!(state.health.level, HealthLevel::Partial);
    assert!(
        state.health.schedule.contains("Notifications are off"),
        "schedule: {}",
        state.health.schedule
    );
    assert!(
        !state.health.actions.contains(&HealthAction::Refresh),
        "an unwired fetch is not offered: {:?}",
        state.health.actions
    );
}

#[test]
fn a_denied_permission_fails_closed_with_a_visible_reason() {
    // Quiet runtime: the banner is the only channel, so a denied permission is a real loss.
    let mut quiet = seed();
    quiet.settings.presentation_default = true;
    let harness = Harness::with("denied", Permission::Denied, LoginState::Disabled);
    harness.seed(&quiet);

    let mut session = harness.session;
    let mut state = session.initial();
    let repaint = poll_after(&mut session, &mut state, 1);

    assert!(repaint, "the warning is a repaint");
    assert_eq!(harness.notifications.count("post "), 0, "nothing is posted");
    assert_eq!(
        state.warnings.notification.as_deref(),
        Some("Notifications are turned off for Meeting Shield in System Settings.")
    );
    let alternate = state
        .notification
        .alternate
        .as_ref()
        .expect("an undelivered reminder is offered as the alternate");
    assert!(
        state.due().iter().any(|event| &event.id == alternate),
        "the alternate names a due reminder: {alternate}"
    );
}

// ---------------------------------------------------------------------------------------------
// Poll
// ---------------------------------------------------------------------------------------------

#[test]
fn provisional_delivery_needs_a_visible_alternate_during_grace() {
    let mut harness = Harness::with("provisional", Permission::Provisional, LoginState::Disabled);
    let mut state = seed();
    let now = state.now;
    harness.session.poll_with_grace(&mut state, now, true);
    assert!(state.notification.alternate.is_some());
    assert!(state.warnings.notification.is_some());
}

#[test]
fn a_manual_refresh_recovers_quiet_delivery_after_a_permission_change() {
    let mut harness = Harness::with("regrant", Permission::Denied, LoginState::Disabled);
    let mut state = seed();
    state.presentation_mode = true;
    poll_after(&mut harness.session, &mut state, 1);
    assert!(state.notification.alternate.is_some());
    harness.session.services.notifications =
        notifications::Notifications::with_poster(RecordingPoster {
            recorder: harness.notifications.clone(),
            permission: Permission::Allowed,
            accepts: true,
        });
    state.effects.push(Effect::Refresh);
    poll_after(&mut harness.session, &mut state, 1);
    assert!(state.notification.alternate.is_none());
    assert_eq!(
        harness.notifications.count("post "),
        state.derived.due.len()
    );
}

#[test]
fn quiet_due_meeting_interrupts_preview_even_when_permission_is_denied() {
    let mut harness = Harness::with("preview-denied", Permission::Denied, LoginState::Disabled);
    let mut state = seed();
    state.presentation_mode = true;
    state.dispatch(Action::PreviewAlert);
    poll_after(&mut harness.session, &mut state, 1);
    assert_eq!(state.preview, Preview::Off);
    assert!(state.notification.alternate.is_some());
}

#[test]
fn ordinary_alert_has_no_duplicate_banner() {
    let mut harness = seeded("ordinary");
    let mut state = harness.session.initial();
    poll_after(&mut harness.session, &mut state, 1);
    assert_eq!(harness.notifications.count("post "), 0);
}

#[test]
fn quiet_delivery_failure_keeps_an_actionable_private_reminder() {
    for permission in [
        Permission::Denied,
        Permission::Unavailable,
        Permission::Allowed,
    ] {
        let mut harness = Harness::with("alternate", permission, LoginState::Disabled);
        harness.session.services.notifications =
            notifications::Notifications::with_poster(RecordingPoster {
                recorder: harness.notifications.clone(),
                permission,
                accepts: false,
            });
        let mut state = seed();
        state.presentation_mode = true;
        let due = state.derived.due.clone();
        poll_after(&mut harness.session, &mut state, 1);
        assert_eq!(state.notification.alternate, due.first().cloned());
        assert_ne!(state.surface, Surface::Alert);
        assert!(!harness.runner.contains("afplay"));
        state.presentation_mode = false;
        poll_after(&mut harness.session, &mut state, 1);
        assert!(state.notification.alternate.is_none());
        assert_eq!(state.derived.due, due);
    }
}

#[test]
fn a_click_targets_only_the_still_due_occurrence() {
    let mut harness = seeded("click");
    let mut state = harness.session.initial();
    state.presentation_mode = true;
    let id = state.derived.due[1].clone();
    harness
        .session
        .services
        .notifications
        .simulate_click(&format!("{NOTIFICATION_PREFIX}{id}"));
    harness
        .session
        .services
        .notifications
        .simulate_click("unrelated");
    poll_after(&mut harness.session, &mut state, 1);
    assert_eq!(state.surface, Surface::Alert);
    assert_eq!(state.alert.selected_reminder().unwrap().event.id, id);
    poll_after(&mut harness.session, &mut state, 1);
    assert_eq!(state.surface, Surface::Alert);
    state.events.retain(|event| event.id != id);
    state.refresh();
    state.notification.request = Some(format!("{NOTIFICATION_PREFIX}{id}"));
    poll_after(&mut harness.session, &mut state, 1);
    assert_eq!(state.surface, Surface::Agenda);
    assert!(state.notification.open_agenda);
    assert!(state.notification.selected.is_none());
    assert!(harness.browser.events().is_empty());
}

#[test]
fn a_poll_posts_one_banner_per_due_meeting_without_links() {
    let mut harness = seeded("banners");
    let mut state = harness.session.initial();
    state.presentation_mode = true;
    let due: Vec<String> = state.due().iter().map(|event| event.id.clone()).collect();
    assert!(!due.is_empty());

    let repaint = poll_after(&mut harness.session, &mut state, 1);

    assert!(repaint, "a first poll with work must repaint");
    assert_eq!(
        harness.notifications.count("post "),
        due.len(),
        "one banner per due meeting: {:?}",
        harness.notifications.events()
    );
    for line in harness.notifications.events() {
        assert!(
            line.contains(NOTIFICATION_PREFIX),
            "a reminder id is stable and namespaced: {line}"
        );
        assert!(
            !line.contains("http"),
            "a lock-screen banner must not carry a link: {line}"
        );
    }
    assert!(state.effects.is_empty(), "the poll drained its queue");
}

#[test]
fn a_repeated_poll_does_nothing() {
    let mut harness = seeded("noop");
    let mut state = harness.session.initial();
    let now = state.now + Duration::seconds(1);
    assert!(harness.session.poll(&mut state, now));

    let posted = harness.notifications.count("post ");
    let repaint = harness.session.poll(&mut state, now);

    assert!(!repaint, "an unchanged state must not ask for a repaint");
    assert_eq!(
        harness.notifications.count("post "),
        posted,
        "a posted reminder is not posted again"
    );
    assert!(harness.login.events().is_empty());
}

#[test]
fn a_clean_join_opens_the_link_through_the_injected_browser_without_a_strip() {
    let mut harness = seeded("join");
    let mut state = harness.session.initial();
    let now = state.now + Duration::seconds(1);

    state.dispatch(Action::Join);
    assert!(harness.session.poll(&mut state, now));

    assert!(
        harness
            .browser
            .contains("open https://meet.google.com/abc-defg-hij"),
        "the injected browser saw the join: {:?}",
        harness.browser.events()
    );
    assert!(
        !harness.runner.contains("spawn"),
        "a system-default launch starts no process of ours: {:?}",
        harness.runner.events()
    );
    assert!(
        state.fallbacks.is_empty(),
        "the meeting window confirms a clean launch: {:?}",
        state.fallbacks
    );
    assert!(!state.due().iter().any(|event| event.id == STANDUP));
    assert_eq!(state.surface, Surface::Alert, "a sibling is still due");
}

#[test]
fn closing_a_strip_keeps_the_alert_of_a_later_meeting() {
    let mut harness = seeded("strip-timeout");
    let mut state = harness.session.initial();
    let now = state.now + Duration::seconds(1);

    state.dispatch(Action::Join);
    harness.session.poll(&mut state, now);
    state.show_fallback(crate::state::FallbackState {
        event_id: Some(STANDUP.into()),
        opened_in: "Google Chrome".into(),
        warning: Some("synthetic".into()),
        error: None,
    });

    // Eleven seconds later the strip has closed itself; the meetings it did not handle still
    // need attention.
    harness
        .session
        .poll(&mut state, now + Duration::seconds(11));

    assert!(
        state.fallbacks.is_empty(),
        "the strip owns a ten-second timer"
    );
    assert_eq!(state.surface, Surface::Alert, "the alert returns");
    let due: Vec<&str> = state
        .alerting()
        .iter()
        .map(|event| event.id.as_str())
        .collect();
    assert!(
        due.contains(&DESIGN_REVIEW),
        "the later alert survives: {due:?}"
    );
    assert!(
        !due.contains(&STANDUP),
        "the meeting that opened was acknowledged, not re-alerted: {due:?}"
    );
}

#[test]
fn impulse_due_over_settings_plays_once_then_repeats() {
    check_overlay_sound(Surface::Settings);
}

#[test]
fn impulse_due_over_fallback_plays_once_then_repeats() {
    check_overlay_sound(Surface::Fallback);
}

fn check_overlay_sound(surface: Surface) {
    let mut h = Harness::new("overlay-impulse");
    let mut s = seed();
    s.events.truncate(1);
    s.settings.default_lead = 120;
    s.events[0].start = s.now + Duration::seconds(125);
    s.dispatch(Action::SetSoundPulse(true));
    s.dispatch(Action::SetSoundRepeatSeconds(Some(15)));
    s.surface = surface;
    if surface == Surface::Fallback {
        s.show_fallback(FallbackState::default());
        s.fallbacks[0].timeout = 45;
    }
    poll_after(&mut h.session, &mut s, 0);
    assert!(s.alert.is_empty());
    assert!(!h.runner.contains("afplay"));
    poll_after(&mut h.session, &mut s, 5);
    assert_eq!(s.surface, surface);
    assert_eq!(s.alert.count(), 1);
    assert!(
        h.runner.contains("Pop.aiff"),
        "{surface:?}: {:?}",
        h.runner.events()
    );
    assert_eq!(
        h.session.sound_repeat.as_ref().unwrap().at,
        s.now.timestamp() + 15
    );
    poll_after(&mut h.session, &mut s, 14);
    assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 1);
    poll_after(&mut h.session, &mut s, 1);
    assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 2);
    s.surface = Surface::Agenda;
    poll_after(&mut h.session, &mut s, 5);
    assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 2);
    poll_after(&mut h.session, &mut s, 10);
    assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 3);
}

#[test]
fn overlay_repeat_stops_for_quiet_or_resolved_reminders() {
    for action in [
        Action::ToggleCompact,
        Action::Snooze(None),
        Action::ConfirmDismiss,
        Action::Mute,
        Action::TogglePresentation(true),
        Action::SetSound(false),
    ] {
        let mut h = Harness::new("overlay-quiet");
        let mut s = seed();
        s.events.truncate(1);
        s.surface = Surface::Settings;
        s.dispatch(Action::SetSoundPulse(true));
        s.dispatch(Action::SetSoundRepeatSeconds(Some(15)));
        poll_after(&mut h.session, &mut s, 0);
        assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 1);
        if matches!(action, Action::ConfirmDismiss) {
            s.dispatch(Action::RequestDismiss);
        }
        s.dispatch(action.clone());
        poll_after(&mut h.session, &mut s, 15);
        assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 1, "{action:?}");
        assert!(h.session.sound_repeat.is_none(), "{action:?}");
    }
}

#[test]
fn legacy_repeat_plays_once_at_the_danger_point() {
    let mut h = seeded("legacy-repeat");
    let mut s = h.session.initial();
    s.dispatch(Action::SetSound(true));
    s.dispatch(Action::SetUrgentRepeatSound(true));
    poll_after(&mut h.session, &mut s, 1);
    let next = h.session.sound_repeat.as_ref().unwrap();
    assert_eq!(
        next.at,
        next.start - shield_engine::scheduler::DANGER_POINT_SECONDS
    );
    let remaining = next.at - s.now.timestamp();
    poll_after(&mut h.session, &mut s, remaining);
    poll_after(&mut h.session, &mut s, 0);
    assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 2);
}

#[test]
fn orbit_sound_repeats_only_while_an_alert_is_audible() {
    let mut h = seeded("orbit-sound");
    let mut s = h.session.initial();
    s.dispatch(Action::SetSoundPulse(true));
    s.dispatch(Action::SetSoundRepeatSeconds(Some(15)));
    poll_after(&mut h.session, &mut s, 1);
    assert!(h.runner.contains("Pop.aiff"));
    poll_after(&mut h.session, &mut s, 14);
    assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 1);
    poll_after(&mut h.session, &mut s, 1);
    assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 2);
    s.dispatch(Action::SetSoundRepeatSeconds(Some(30)));
    poll_after(&mut h.session, &mut s, 0);
    poll_after(&mut h.session, &mut s, 29);
    assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 2);
    poll_after(&mut h.session, &mut s, 1);
    assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 3);
    s.dispatch(Action::TogglePresentation(true));
    poll_after(&mut h.session, &mut s, 30);
    assert_eq!(h.runner.count("spawn /usr/bin/afplay"), 3);
}

#[test]
fn the_alert_sound_follows_the_setting() {
    let mut quiet = seed();
    quiet.settings.sound_enabled = false;
    let quiet_harness = Harness::new("quiet");
    quiet_harness.seed(&quiet);
    let mut quiet_session = quiet_harness.session;
    let mut quiet_state = quiet_session.initial();
    poll_after(&mut quiet_session, &mut quiet_state, 1);
    assert!(
        !quiet_harness.runner.contains("afplay"),
        "sound off must not play: {:?}",
        quiet_harness.runner.events()
    );

    let mut loud = seed();
    loud.settings.sound_enabled = true;
    let loud_harness = Harness::new("loud");
    loud_harness.seed(&loud);
    let mut loud_session = loud_harness.session;
    let mut loud_state = loud_session.initial();
    poll_after(&mut loud_session, &mut loud_state, 1);
    assert_eq!(
        loud_harness.runner.count("spawn /usr/bin/afplay"),
        1,
        "sound on plays the system alert once: {:?}",
        loud_harness.runner.events()
    );
}

// ---------------------------------------------------------------------------------------------
// Preview and the real reminder pipeline
// ---------------------------------------------------------------------------------------------

#[test]
fn a_due_reminder_leaves_the_preview_and_presents_the_alert() {
    let mut harness = seeded("preview-exit");
    let mut state = harness.session.initial();

    // The person opens the synthetic alert preview.
    state.dispatch(Action::PreviewAlert);
    assert_eq!(state.preview, Preview::Alert);

    let repaint = poll_after(&mut harness.session, &mut state, 1);

    assert!(repaint);
    assert_eq!(
        state.preview,
        Preview::Off,
        "a due real reminder must not stay inside a preview: {:?}",
        state.effects
    );
    assert_eq!(state.surface, Surface::Alert, "the real alert is presented");
    assert!(state.fallbacks.is_empty());
    assert_eq!(
        harness.browser.count("open "),
        0,
        "a preview exits without opening anything"
    );
    assert!(state.effects.is_empty(), "the poll drained its queue");
}

#[test]
fn presenting_drops_the_previews_own_effect_and_keeps_real_work() {
    let mut state = crate::demo::state();
    state.surface = Surface::Settings;
    state.preview = Preview::Alert;
    state.effects.clear();
    state.effects.push(Effect::Log("alertPreview"));
    state.effects.push(Effect::SaveSettings);

    assert!(super::present(&mut state));

    assert_eq!(state.preview, Preview::Off);
    assert_eq!(state.surface, Surface::Alert);
    assert!(
        !state
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Log("alertPreview"))),
        "the preview's own effect survived: {:?}",
        state.effects
    );
    assert!(
        state.effects.contains(&Effect::SaveSettings),
        "real work is kept: {:?}",
        state.effects
    );
}

#[test]
fn a_preview_without_a_due_reminder_stays_open_and_runs_nothing() {
    let mut harness = Harness::new("preview-idle");
    let mut state = harness.session.initial();
    assert!(state.alert.is_empty(), "nothing is due in an empty store");

    state.dispatch(Action::PreviewAlert);
    assert_eq!(state.preview, Preview::Alert);

    // Even a queued join must not run while the preview is open.
    state.effects.push(Effect::OpenMeeting {
        intent: LaunchIntent::Agenda,
        event_id: STANDUP.to_string(),
        url: Some("https://meet.google.com/abc-defg-hij".to_string()),
        browser: BrowserSelection::default().browser,
        profile: None,
        urgent: true,
    });
    poll_after(&mut harness.session, &mut state, 1);

    assert_eq!(
        state.preview,
        Preview::Alert,
        "nothing is due, so the preview stays"
    );
    assert!(
        state.fallbacks.is_empty(),
        "a preview ran a queued join: {:?}",
        state.fallbacks
    );
    assert_eq!(harness.browser.count("open "), 0);
    assert_eq!(harness.notifications.count("post "), 0);
}

// ---------------------------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------------------------

#[test]
fn a_setting_is_written_through_the_real_store_at_a_temp_root() {
    let mut harness = Harness::new("write");
    let mut state = harness.session.initial();

    state.dispatch(Action::SetLead(300));
    poll_after(&mut harness.session, &mut state, 1);

    let mut restored = State::default();
    harness
        .store()
        .load(&mut restored)
        .expect("the written settings decode");
    assert_eq!(restored.settings.default_lead, 300);
    assert!(harness.store().settings_path().exists());
    assert!(
        !state.warnings.persistence,
        "a successful write clears the warning: {:?}",
        state.warnings
    );
}

#[test]
fn a_failed_read_blocks_writes_so_a_corrupt_store_is_not_overwritten() {
    let root = TempRoot::new("corrupt");
    let store = root.store();
    let _ = std::fs::create_dir_all(root.path());
    std::fs::write(store.settings_path(), b"{ not json").expect("the corrupt fixture is written");

    let mut session = Session::with_services(services_over(store.clone(), Recorder::default()));
    let mut state = session.initial();

    assert!(
        state.warnings.persistence,
        "an unreadable store is visible: {:?}",
        state.warnings
    );

    state.dispatch(Action::SetLead(300));
    poll_after(&mut session, &mut state, 1);

    assert_eq!(
        std::fs::read(store.settings_path()).expect("the corrupt file is still there"),
        b"{ not json",
        "a failed read must never be replaced with defaults"
    );
    assert!(!store.reminders_path().exists(), "no reminder write either");
    assert!(state.warnings.persistence);
}

#[test]
fn a_successful_join_never_overwrites_a_store_that_could_not_be_read() {
    let root = TempRoot::new("blocked-write");
    let store = root.store();
    let seed = seed();
    store
        .save(&seed)
        .expect("the synthetic settings are written");
    seed_fetch(&store, &seed);
    let settings_before = std::fs::read(store.settings_path()).expect("settings were written");
    // Settings and the cache are readable; only the reminder state is not. The app therefore
    // has meetings to alert, and a join would acknowledge one and queue a reminder write.
    std::fs::write(store.reminders_path(), b"{ not json").expect("the corrupt fixture is written");

    let browser = Recorder::default();
    let mut session = Session::with_services(services_over(store.clone(), browser.clone()));
    let mut state = session.initial();

    assert!(
        state.event(STANDUP).is_some(),
        "the cache was restored before the reminder file failed: {:?}",
        state.events
    );
    assert!(state.warnings.persistence, "the failed read is visible");

    state.dispatch(Action::Join);
    poll_after(&mut session, &mut state, 1);

    assert!(
        browser.contains("open "),
        "the join itself succeeded: {:?}",
        browser.events()
    );
    assert!(
        !state.due().iter().any(|event| event.id == STANDUP),
        "the meeting is acknowledged in memory"
    );
    assert_eq!(
        std::fs::read(store.reminders_path()).expect("the corrupt file is still there"),
        b"{ not json",
        "a launch acknowledgement must never overwrite state that could not be read"
    );
    assert_eq!(
        std::fs::read(store.settings_path()).expect("settings are still there"),
        settings_before,
        "no other write may replace the store either"
    );
    assert!(state.warnings.persistence);
}

#[test]
fn a_corrupt_reminder_file_does_not_block_a_read_only_refresh() {
    let root = TempRoot::new("refresh-after-read-error");
    let store = root.store();
    let mut seed = seed();
    seed.accounts.retain(|account| account.id == "acct-work");
    // Match FreshFeed exactly: a catalogue change queues a settings save
    // and a third refresh that races this test's explicit second request.
    seed.calendars
        .retain(|calendar| calendar.account_id == "acct-work" && calendar.id == "work-primary");
    seed.calendars[0].display_name = "Work".into();
    seed.calendars[0].color = None;
    seed.events.clear();
    seed.refresh();
    store.save(&seed).expect("the settings are written");
    seed_fetch(&store, &seed);
    let cache_path = store.cache_path();
    let cache_before = std::fs::read(&cache_path).expect("the seeded cache exists");
    // The reminder state is the damaged file: reads fail, writes are refused, and a fetch must
    // still run and still alert.
    std::fs::write(store.reminders_path(), b"{ not json").expect("the corrupt fixture is written");

    let feed = FreshFeed::default();
    let calls = feed.calls.clone();
    let runtime = super::sync::Runtime::new(
        Box::new(feed),
        SyncCache::load(&cache_path).unwrap_or_default(),
        cache_path.clone(),
    );
    let mut session = Session::with_services(services_over(store.clone(), Recorder::default()))
        .with_sync(runtime);
    let (wake, ready) = std::sync::mpsc::channel();
    session.set_sync_wake(std::sync::Arc::new(move || {
        let _ = wake.send(());
    }));

    let mut state = session.initial();
    assert!(
        state.warnings.persistence,
        "the read error is visible: {:?}",
        state.warnings
    );

    // The read-only fetch is not gated by the write gate: it runs, publishes and alerts.
    ready
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("a fetch runs after a failed reminder read");
    poll_after(&mut session, &mut state, 1);
    assert_eq!(
        state.surface,
        Surface::Alert,
        "a fresh reminder is presented: {:?}",
        state.events
    );
    assert!(
        state
            .event(&published_id("acct-work", "work-primary", "fresh-one"))
            .is_some_and(|event| !event.from_cache),
        "the fresh meeting is published: {:?}",
        state.events
    );

    // A later completion is applied just the same.
    session.request_sync(&state);
    ready
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("a second fetch runs");
    poll_after(&mut session, &mut state, 2);
    assert!(
        state
            .event(&published_id("acct-work", "work-primary", "fresh-two"))
            .is_some(),
        "a later completion is applied: {:?}",
        state.events
    );
    assert_eq!(
        *calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        2,
        "both fetches reached the injected transport"
    );

    // Degraded, never healthy, and nothing that could not be read is overwritten.
    assert_eq!(state.health.level, HealthLevel::Partial);
    assert!(
        state.health.schedule.contains("could not be read or saved"),
        "schedule: {}",
        state.health.schedule
    );
    assert_eq!(
        std::fs::read(store.reminders_path()).expect("the damaged file is still there"),
        b"{ not json",
        "the damaged reminder file is never overwritten"
    );
    assert_eq!(
        std::fs::read(&cache_path).expect("the cache is still there"),
        cache_before,
        "a read error blocks the cache write too"
    );
}

/// A calendar feed that answers a catalogue and one fresh meeting per fetch.
#[derive(Default)]
struct FreshFeed {
    calls: Arc<StdMutex<usize>>,
}

impl shield_engine::sync::Transport for FreshFeed {
    fn get(
        &mut self,
        request: &shield_engine::sync::Request,
    ) -> Result<String, shield_engine::sync::Failure> {
        if request.url.path().ends_with("/calendarList") {
            return Ok(r#"{"items":[{"id":"work-primary","summary":"Work","primary":true,"selected":true,"accessRole":"owner"}]}"#.to_string());
        }
        let mut calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *calls += 1;
        let (id, title) = if *calls == 1 {
            ("fresh-one", "Fresh meeting")
        } else {
            ("fresh-two", "Second fresh meeting")
        };
        let now = chrono::Utc::now();
        Ok(format!(
            r#"{{"items":[{{"id":"{id}","summary":"{title}","start":{{"dateTime":"{}"}},"end":{{"dateTime":"{}"}},"attendees":[{{"self":true,"responseStatus":"accepted"}}]}}]}}"#,
            (now + Duration::seconds(60)).to_rfc3339(),
            (now + Duration::minutes(30)).to_rfc3339(),
        ))
    }
}

/// Services with every host fake and a store bound to `store`.
fn services_over(store: storage::Store, browser: Recorder) -> Services {
    services_with(
        store,
        Box::new(RecordingBrowser {
            recorder: browser,
            fail: false,
        }),
        Recorder::default(),
    )
}

/// Services over a caller-supplied browser, whose notification recorder the test keeps.
fn services_with(
    store: storage::Store,
    browser: Box<dyn browser::Environment + Send + Sync>,
    notifications: Recorder,
) -> Services {
    Services::with_parts(
        browser,
        Box::new(RecordingRunner {
            recorder: Recorder::default(),
        }),
        Box::new(RecordingLogin {
            recorder: Recorder::default(),
            state: LoginState::Disabled,
        }),
        notifications::Notifications::with_poster(RecordingPoster {
            recorder: notifications,
            permission: Permission::Allowed,
            accepts: true,
        }),
        Box::new(store),
    )
}

// ---------------------------------------------------------------------------------------------
// Fail-closed paths
// ---------------------------------------------------------------------------------------------

#[test]
fn configured_flag_alone_never_creates_a_provider_or_opens_a_browser() {
    let mut harness = seeded("missing-client");
    harness.session.provider_factory = Some(Box::new(|_| {
        panic!("missing client must never reach provider")
    }));
    let mut state = harness.session.initial();
    assert!(!state.settings.has_client_configuration);
    assert!(harness.session.accounts.is_none());
    assert!(harness.session.sync.is_none());
    state.dispatch(Action::AddAccount);
    poll_after(&mut harness.session, &mut state, 1);
    assert!(!state.warnings.connecting);
    assert!(harness.browser.events().is_empty());
}

#[test]
fn a_calendar_transport_alone_cannot_connect_or_remove_an_account() {
    let mut harness = seeded("no-provider");
    let mut state = harness.session.initial();
    let before = state.accounts.clone();
    harness.session.attach_sync(super::sync::Runtime::new(
        Box::new(FailingTransport {
            recorder: Recorder::default(),
        }),
        Default::default(),
        harness.root.store().cache_path(),
    ));
    for action in [
        Action::ReconnectGoogle,
        Action::ReconnectAccount(before[0].id.clone()),
        Action::RemoveAccount(before[0].id.clone()),
        Action::ConfirmRemoveAccount,
    ] {
        state.dispatch(action);
        poll_after(&mut harness.session, &mut state, 1);
        assert_eq!(state.accounts, before);
        assert!(!state.warnings.connecting);
        assert_eq!(state.warnings.status.as_deref(), Some(AUTH_UNAVAILABLE));
    }
}

#[test]
fn an_offline_refresh_and_reconnect_fail_closed_with_a_status() {
    let mut harness = seeded("offline");
    let mut state = harness.session.initial();

    state.dispatch(Action::PerformHealth(HealthAction::Refresh));
    poll_after(&mut harness.session, &mut state, 1);
    assert_eq!(
        state.warnings.status.as_deref(),
        Some(AUTH_UNAVAILABLE),
        "a refresh that cannot fetch says so"
    );

    state.dispatch(Action::ReconnectGoogle);
    assert!(state.warnings.connecting);
    poll_after(&mut harness.session, &mut state, 2);
    assert!(
        !state.warnings.connecting,
        "a reconnect request never leaves the surface spinning"
    );
    assert_eq!(state.warnings.status.as_deref(), Some(AUTH_UNAVAILABLE));
    assert!(harness.recorded().iter().all(|line| !line.contains("http")));
}

#[test]
fn a_worker_wake_drives_a_fresh_meeting_through_the_session_and_into_an_alert() {
    struct CalendarFeed;
    impl shield_engine::sync::Transport for CalendarFeed {
        fn get(
            &mut self,
            request: &shield_engine::sync::Request,
        ) -> Result<String, shield_engine::sync::Failure> {
            if request.url.path().ends_with("/calendarList") {
                return Ok(r#"{"items":[{"id":"work-primary","summary":"Work","primary":true,"selected":true,"accessRole":"owner"}]}"#.into());
            }
            assert!(request.url.path().ends_with("/work-primary/events"));
            let now = chrono::Utc::now();
            Ok(serde_json::json!({"items":[{
                "id":"fresh-meeting","summary":"New meeting",
                "start":{"dateTime":(now + Duration::seconds(60)).to_rfc3339()},
                "end":{"dateTime":(now + Duration::minutes(30)).to_rfc3339()},
                "attendees":[{"self":true,"responseStatus":"accepted"}],
                "description":"discard this synthetic note"
            }]})
            .to_string())
        }
    }
    let harness = Harness::new("session-success");
    let mut seed = crate::demo::state();
    seed.accounts.retain(|a| a.id == "acct-work");
    seed.calendars.retain(|c| c.id == "work-primary");
    seed.events.clear();
    seed.refresh();
    let store = harness.store();
    store.save(&seed).unwrap();
    let path = store.cache_path();
    let runtime =
        super::sync::Runtime::new(Box::new(CalendarFeed), SyncCache::default(), path.clone());
    let mut session = harness.session;
    let (wake, ready) = std::sync::mpsc::channel();
    session.set_sync_wake(std::sync::Arc::new(move || {
        let _ = wake.send(std::thread::current().id());
    }));
    let mut session = session.with_sync(runtime);
    let mut state = session.initial();
    let worker = ready
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert_ne!(worker, std::thread::current().id());
    poll_after(&mut session, &mut state, 1);
    assert_eq!(state.surface, Surface::Alert);
    let reminder = state.alert.selected_reminder().unwrap();
    assert_eq!(reminder.event.title, "New meeting");
    assert!(!reminder.event.from_cache);
    let cache = std::fs::read_to_string(path).unwrap();
    assert!(cache.contains("fresh-meeting"));
    assert!(!cache.contains("discard this synthetic note"));
    let deadline = session.sync_mut().unwrap().next_refresh_at().unwrap();
    assert!(state.derived.next_action_at.unwrap() <= deadline);
}

#[test]
fn an_attached_sync_runtime_owns_the_refresh_status_and_the_wake() {
    let harness = seeded("sync");
    let cache_path = harness.store().cache_path();
    let cache = SyncCache::load(&cache_path).unwrap_or_default();
    let transport = Recorder::default();
    let runtime = super::sync::Runtime::new(
        Box::new(FailingTransport {
            recorder: transport.clone(),
        }),
        cache,
        cache_path,
    );
    let mut session = harness.session.with_sync(runtime);
    let mut state = session.initial();

    // The request `initial` made is in flight; settle it without a sleep or a poll loop.
    session
        .sync_mut()
        .expect("a runtime is attached")
        .settle(&mut state);
    poll_after(&mut session, &mut state, 1);

    assert!(
        transport.contains("get "),
        "the injected transport was asked: {:?}",
        transport.events()
    );
    assert!(
        state.warnings.status.is_some(),
        "a failed fetch is visible: {:?}",
        state.warnings
    );
    assert!(
        state.event(STANDUP).is_some(),
        "a failed fetch keeps the cached meetings: {:?}",
        state.events
    );
    let refresh = session
        .sync_mut()
        .and_then(|runtime| runtime.next_refresh_at());
    let refresh = refresh.expect("the runtime armed the next refresh");
    assert!(
        state
            .derived
            .next_action_at
            .is_some_and(|next| next <= refresh),
        "the host's wake must not be later than the refresh deadline: {:?} vs {refresh}",
        state.derived.next_action_at
    );
}

#[test]
fn an_unsupported_login_item_is_never_asked() {
    let harness = Harness::with("login", Permission::Allowed, LoginState::Unavailable);
    let mut session = harness.session;
    let mut state = session.initial();

    state.dispatch(Action::SetLaunchAtLogin(true));
    poll_after(&mut session, &mut state, 1);

    assert!(
        harness.login.events().is_empty(),
        "an unbundled copy must not ask the system: {:?}",
        harness.login.events()
    );
}

// ---------------------------------------------------------------------------------------------
// Presentation mode
//
// Swift `ReminderPresentationDecision.decide` (`Tests/RefreshCoordinatorTests.swift`,
// `notificationsInQuietModes`): with a reminder due, presentation mode chooses
// `.deliverNotifications` instead of `.presentFullScreen`, and `handlePresentationModeChange`
// hides a window that is already showing without touching the reminder. The port keeps the
// reminders alerting and only suppresses the full-screen window.
// ---------------------------------------------------------------------------------------------

#[test]
fn wake_grace_defers_new_alerts_and_local_sound_but_keeps_existing_alerts() {
    let mut harness = Harness::new("wake-grace");
    let mut state = seed();
    state.surface = Surface::Agenda;
    state.settings.sound_enabled = true;
    let now = state.now;
    let before = state.derived.due.clone();
    assert!(!before.is_empty());
    harness.session.poll_with_grace(&mut state, now, true);
    assert_eq!(state.surface, Surface::Agenda);
    assert_eq!(harness.notifications.count("post "), before.len());
    assert!(!harness.runner.contains("afplay"));
    harness.session.poll_with_grace(&mut state, now, false);
    assert_eq!(state.surface, Surface::Alert);
    assert!(harness.runner.contains("afplay"));
    harness.session.poll_with_grace(&mut state, now, true);
    assert_eq!(state.surface, Surface::Alert);
    assert_eq!(state.derived.due, before);
}

#[test]
fn presentation_mode_begins_quiet_and_notifies_instead_of_presenting() {
    let mut presentation = seed();
    presentation.settings.presentation_default = true;
    let harness = Harness::new("presentation-start");
    harness.seed(&presentation);
    let mut session = harness.session;

    let mut state = session.initial();

    assert!(
        state.presentation_mode,
        "the saved default starts the session quiet"
    );
    assert_eq!(
        state.surface,
        Surface::Agenda,
        "presentation mode must not open a full-screen alert"
    );
    assert!(
        !state.alert.is_empty(),
        "the reminders stay alerting: {:?}",
        state.alert
    );
    assert!(
        !state
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Show(Surface::Alert))),
        "nothing announced an alert: {:?}",
        state.effects
    );

    poll_after(&mut session, &mut state, 1);

    assert_eq!(
        state.surface,
        Surface::Agenda,
        "no alert window appears while presenting"
    );
    assert!(!state.due().is_empty(), "the meetings are still due");
    assert_eq!(
        harness.notifications.count("post "),
        state.due().len(),
        "each due reminder is delivered as a notification: {:?}",
        harness.notifications.events()
    );
}

#[test]
fn turning_presentation_mode_on_hides_the_alert_without_dismissing_it() {
    let harness = seeded("presentation-on");
    let mut session = harness.session;
    let mut state = session.initial();
    assert_eq!(state.surface, Surface::Alert);
    let before: Vec<String> = state.alerting().iter().map(|e| e.id.clone()).collect();

    state.dispatch(Action::TogglePresentation(true));
    poll_after(&mut session, &mut state, 1);

    assert_eq!(
        state.surface,
        Surface::Agenda,
        "the alert window is hidden while presenting"
    );
    let after: Vec<String> = state.alerting().iter().map(|e| e.id.clone()).collect();
    assert_eq!(after, before, "hiding the window dismisses nothing");
    assert_eq!(
        harness.notifications.count("post "),
        before.len(),
        "the quiet channel delivered them instead: {:?}",
        harness.notifications.events()
    );
}

#[test]
fn leaving_presentation_mode_presents_the_alert_again() {
    let harness = seeded("presentation-off");
    let mut session = harness.session;
    let mut state = session.initial();

    state.dispatch(Action::TogglePresentation(true));
    poll_after(&mut session, &mut state, 1);
    assert_eq!(state.surface, Surface::Agenda);

    state.dispatch(Action::TogglePresentation(false));
    poll_after(&mut session, &mut state, 2);

    assert_eq!(
        state.surface,
        Surface::Alert,
        "the alert returns when the mode ends"
    );
}

#[test]
fn a_fetched_reminder_is_quiet_while_presenting() {
    let root = TempRoot::new("presentation-fetch");
    let store = root.store();
    let mut seed = seed();
    seed.settings.presentation_default = true;
    seed.accounts.retain(|account| account.id == "acct-work");
    seed.calendars
        .retain(|calendar| calendar.account_id == "acct-work");
    seed.events.clear();
    seed.refresh();
    store.save(&seed).expect("the settings are written");
    seed_fetch(&store, &seed);
    let cache_path = store.cache_path();
    let runtime = super::sync::Runtime::new(
        Box::new(FreshFeed::default()),
        SyncCache::load(&cache_path).unwrap_or_default(),
        cache_path,
    );
    let mut session = Session::with_services(services_over(store.clone(), Recorder::default()))
        .with_sync(runtime);
    let (wake, ready) = std::sync::mpsc::channel();
    session.set_sync_wake(std::sync::Arc::new(move || {
        let _ = wake.send(());
    }));

    let mut state = session.initial();
    ready
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("a fetch runs");
    poll_after(&mut session, &mut state, 1);

    assert!(
        state
            .event(&published_id("acct-work", "work-primary", "fresh-one"))
            .is_some(),
        "the fetched meeting is published: {:?}",
        state.events
    );
    assert!(
        !state.due().is_empty(),
        "the fetched reminder is due: {:?}",
        state.events
    );
    assert_eq!(
        state.surface,
        Surface::Agenda,
        "a fetch must not open an alert while presenting"
    );
}

// ---------------------------------------------------------------------------------------------
// Launch outcomes
//
// Swift `Tests/ReminderActionTests.swift` (`failedJoinDoesNotSuppressAnySource`, line 119): a
// launch that fails leaves every reminder alerting, writes no reminder state and shows the
// failure. A launch that succeeds acknowledges exactly the occurrence it was for. The
// acknowledgement is bound to the occurrence carried by the result, never to the current
// selection, and an urgent fallback (the profile that no longer exists) is still a success.
//
// These are the class-wide regressions, written before the fix. `Action::Join` currently
// dismisses the selected meeting while it queues the launch, so several assertions below fail
// today; they must pass once the reducer stops acknowledging optimistically and the runtime
// acknowledges the captured occurrence after the result.
// ---------------------------------------------------------------------------------------------

#[test]
fn a_refused_join_keeps_the_meeting_and_its_siblings_alerting() {
    let harness = Harness::refusing("join-refused");
    harness.seed(&seed());
    let mut session = harness.session;
    let mut state = session.initial();
    let before: Vec<String> = state.alerting().iter().map(|e| e.id.clone()).collect();
    assert!(
        before.len() >= 2,
        "the seed has overlapping reminders: {before:?}"
    );

    state.dispatch(Action::Join);
    poll_after(&mut session, &mut state, 1);

    let after: Vec<String> = state.alerting().iter().map(|e| e.id.clone()).collect();
    assert_eq!(
        after, before,
        "a refused join must leave every reminder alerting"
    );
    assert!(
        harness.browser.contains("open "),
        "the launch was attempted: {:?}",
        harness.browser.events()
    );
    assert!(
        state.fallbacks.is_empty(),
        "a failed join adds no fallback: {:?}",
        state.fallbacks
    );
    assert!(
        state.warnings.status.is_some(),
        "the refusal is visible: {:?}",
        state.warnings
    );
}

#[test]
fn a_join_without_a_link_keeps_the_meeting_alerting() {
    let mut linkless = seed();
    if let Some(event) = linkless.events.iter_mut().find(|e| e.id == STANDUP_RAW) {
        event.links.clear();
    }
    let harness = Harness::new("join-no-link");
    harness.seed(&linkless);
    let mut session = harness.session;
    let mut state = session.initial();
    let index = state
        .alert
        .reminders
        .iter()
        .position(|reminder| reminder.event.id == STANDUP)
        .expect("the linkless standup is due");
    state.dispatch(Action::SelectAlert(index));

    state.dispatch(Action::Join);
    poll_after(&mut session, &mut state, 1);

    assert!(
        state.due().iter().any(|event| event.id == STANDUP),
        "a meeting with no link did not open and must stay alerting"
    );
    assert!(
        state.fallbacks.is_empty(),
        "a failed join keeps the alert and adds no fallback: {:?}",
        state.fallbacks
    );
    assert!(
        state
            .warnings
            .status
            .as_deref()
            .is_some_and(|status| status.contains("no link")),
        "the missing link is visible: {:?}",
        state.warnings
    );
}

#[test]
fn a_successful_join_acknowledges_only_the_joined_occurrence() {
    let harness = Harness::new("join-success");
    harness.seed(&seed());
    let mut session = harness.session;
    let mut state = session.initial();

    state.dispatch(Action::Join);
    poll_after(&mut session, &mut state, 1);

    let due: Vec<&str> = state.due().iter().map(|event| event.id.as_str()).collect();
    assert!(
        !due.contains(&STANDUP),
        "the meeting that opened is acknowledged: {due:?}"
    );
    assert!(
        due.contains(&DESIGN_REVIEW),
        "the sibling keeps its alert: {due:?}"
    );
    assert!(state.fallbacks.is_empty(), "{:?}", state.fallbacks);
}

#[test]
fn a_failed_join_with_a_moved_selection_acknowledges_nothing() {
    let harness = Harness::refusing("join-moved");
    harness.seed(&seed());
    let mut session = harness.session;
    let mut state = session.initial();
    let before: Vec<String> = state.alerting().iter().map(|e| e.id.clone()).collect();

    state.dispatch(Action::Join);
    // The person moves on before the result lands. The acknowledgement must follow the
    // occurrence the launch was for, not whatever is selected now.
    state.alert.selected = 1;
    poll_after(&mut session, &mut state, 1);

    let after: Vec<String> = state.alerting().iter().map(|e| e.id.clone()).collect();
    assert_eq!(
        after, before,
        "a failed launch acknowledged an occurrence from the current selection"
    );
}

#[test]
fn an_agenda_open_never_acknowledges_the_alert() {
    let harness = Harness::new("agenda-open");
    harness.seed(&seed());
    let mut session = harness.session;
    let mut state = session.initial();
    state.surface = Surface::Agenda;

    let effects = state.dispatch(Action::OpenEvent(STANDUP.to_string()));
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::OpenMeeting { urgent: false, event_id, .. } if event_id == STANDUP
        )),
        "opening from the agenda is not urgent: {effects:?}"
    );

    poll_after(&mut session, &mut state, 1);

    assert!(
        state.due().iter().any(|event| event.id == STANDUP),
        "opening a meeting from the agenda is not an acknowledgement"
    );
}

#[test]
fn a_failed_reopen_updates_its_strip_and_keeps_the_reminder() {
    let harness = Harness::refusing("reopen-failed");
    harness.seed(&seed());
    let mut session = harness.session;
    let mut state = session.initial();
    state.show_fallback(FallbackState {
        event_id: Some(STANDUP.to_string()),
        opened_in: "Google Chrome".to_string(),
        warning: None,
        error: None,
    });

    state.dispatch(Action::FallbackOpenAgainAt(0));
    poll_after(&mut session, &mut state, 1);

    assert_eq!(
        state.fallbacks.len(),
        1,
        "a reopen updates its strip instead of stacking another: {:?}",
        state.fallbacks
    );
    assert!(
        state.fallbacks[0].state.error.is_some(),
        "the failed reopen is visible on the strip: {:?}",
        state.fallbacks[0]
    );
    assert!(
        state.due().iter().any(|event| event.id == STANDUP),
        "a failed reopen keeps the reminder alerting"
    );
}

#[test]
fn a_successful_reopen_acknowledges_its_occurrence() {
    let harness = Harness::new("reopen-ok");
    harness.seed(&seed());
    let mut session = harness.session;
    let mut state = session.initial();
    state.show_fallback(FallbackState {
        event_id: Some(STANDUP.to_string()),
        opened_in: "Google Chrome".to_string(),
        warning: Some("synthetic".into()),
        error: None,
    });
    state.show_fallback(FallbackState {
        event_id: Some(DESIGN_REVIEW.to_string()),
        ..FallbackState::default()
    });

    state.dispatch(Action::FallbackOpenAgainAt(0));
    poll_after(&mut session, &mut state, 1);

    let due: Vec<&str> = state.due().iter().map(|event| event.id.as_str()).collect();
    assert!(
        !due.contains(&STANDUP),
        "a successful reopen acknowledges its occurrence: {due:?}"
    );
    assert!(
        due.contains(&DESIGN_REVIEW),
        "the sibling keeps its alert: {due:?}"
    );
    let left: Vec<_> = state
        .fallbacks
        .iter()
        .map(|strip| strip.state.event_id.as_deref())
        .collect();
    assert_eq!(left, [Some(DESIGN_REVIEW)], "only its own strip goes away");
}

#[test]
fn failed_browser_choice_cannot_reopen_a_changed_occurrence() {
    let h = Harness::refusing("stale-browser-choice");
    h.seed(&seed());
    let mut session = h.session;
    let mut s = session.initial();
    s.settings.show_event_titles = false;
    s.dispatch(Action::Join);
    poll_after(&mut session, &mut s, 1);
    let failure = s.browser_failure().unwrap();
    let id = failure.event_id.clone();
    assert_ne!(failure.title, s.event(&id).unwrap().title);
    s.events.iter_mut().find(|e| e.id == id).unwrap().start += Duration::minutes(1);
    s.refresh();
    assert!(s.browser_failure().is_none());
    assert!(s.dispatch(Action::UseSystemBrowser).is_empty());
}

#[test]
fn browser_failures_never_authorize_an_automatic_fallback_or_suppress_alerts() {
    for ask in [false, true] {
        let harness = Harness::refusing("browser-choice");
        let mut original = seed();
        original.settings.browser.browser = BrowserKind::Safari;
        original.settings.ask_on_browser_failure = ask;
        harness.seed(&original);
        let mut session = harness.session;
        let mut state = session.initial();
        let before = state.derived.due.clone();
        state.dispatch(Action::Join);
        poll_after(&mut session, &mut state, 1);
        assert_eq!(harness.browser.count("open "), 1);
        assert_eq!(state.browser_failure().is_some(), ask);
        assert!(state.warnings.status.is_some());
        state.dispatch(Action::CancelBrowserRetry);
        assert!(state.dispatch(Action::UseSystemBrowser).is_empty());
        assert_eq!(state.derived.due, before);
    }
}

#[test]
fn missing_profile_waits_for_explicit_system_browser_consent() {
    let mut with_profile = seed();
    with_profile.settings.browser = BrowserSelection {
        browser: BrowserKind::Chrome,
        profile: Some("profile-work".to_string()),
    };
    let harness = Harness::new("join-profile-fallback");
    harness.seed(&with_profile);
    let mut session = harness.session;
    let mut state = session.initial();

    state.dispatch(Action::Join);
    poll_after(&mut session, &mut state, 1);

    assert!(harness.browser.events().is_empty());
    assert_eq!(state.browser_failure().unwrap().event_id, STANDUP);
    assert!(state.due().iter().any(|e| e.id == STANDUP));
    state.dispatch(Action::RetryBrowser);
    poll_after(&mut session, &mut state, 1);
    assert!(harness.browser.events().is_empty());
    state.dispatch(Action::UseSystemBrowser);
    poll_after(&mut session, &mut state, 1);
    assert_eq!(harness.browser.count("open "), 1);
    assert!(state.browser_failure().is_none());
    assert_eq!(state.settings.browser.browser, BrowserKind::Chrome);
    assert!(state.fallbacks.is_empty(), "the person chose this browser");
    assert!(
        !state.due().iter().any(|event| event.id == STANDUP),
        "the meeting did open, so the reminder is acknowledged"
    );
}

#[test]
fn a_refused_profile_join_keeps_the_reminder() {
    let mut with_profile = seed();
    with_profile.settings.browser = BrowserSelection {
        browser: BrowserKind::Chrome,
        profile: Some("profile-work".to_string()),
    };
    let harness = Harness::refusing("join-profile-refused");
    harness.seed(&with_profile);
    let mut session = harness.session;
    let mut state = session.initial();

    state.dispatch(Action::Join);
    poll_after(&mut session, &mut state, 1);

    assert!(
        state.due().iter().any(|event| event.id == STANDUP),
        "a refusal is not an acknowledgement"
    );
    assert!(
        state.fallbacks.is_empty(),
        "a failed join adds no fallback: {:?}",
        state.fallbacks
    );
    assert!(
        state.warnings.status.is_some(),
        "the refusal is visible: {:?}",
        state.warnings
    );
}

#[test]
fn a_queued_launch_survives_until_the_poll() {
    let harness = Harness::new("queued-launch");
    harness.seed(&seed());
    let mut session = harness.session;
    let mut state = session.initial();

    state.dispatch(Action::Join);
    // The person moves on before the next poll; the queued launch must still be carried.
    state.dispatch(Action::SelectAlert(1));
    poll_after(&mut session, &mut state, 1);

    assert!(
        harness.browser.contains("open "),
        "a queued launch was dropped by the next action: {:?}",
        harness.browser.events()
    );
}

// ---------------------------------------------------------------------------------------------
// Sanity: the fixtures themselves are inert
// ---------------------------------------------------------------------------------------------

#[test]
fn the_recording_services_never_name_a_host_program() {
    let mut harness = seeded("inert");
    let mut state = harness.session.initial();
    state.dispatch(Action::OpenEvent(STANDUP.to_string()));
    poll_after(&mut harness.session, &mut state, 1);

    let events = harness.recorded();
    assert!(
        events.iter().any(|line| line.starts_with("open ")),
        "the fakes recorded the run: {events:?}"
    );
    for line in events {
        for host in ["SMAppService", "osascript", "keyring"] {
            assert!(!line.contains(host), "a host call leaked: {line}");
        }
    }
}

#[test]
fn the_seed_is_relative_to_a_real_clock() {
    // The seed is only meaningful while its meetings are still ahead of the wall clock; this
    // guard keeps a future edit from freezing timestamps into the fixture.
    let state = seed();
    let now: DateTime<Local> = Local::now();
    let standup = state
        .event(STANDUP_RAW)
        .expect("the seed holds the standup");
    assert!(standup.start > now, "the seed is stale: {standup:?}");
    assert!(
        state.event(DESIGN_REVIEW_RAW).is_some(),
        "the raw demo fixture is what goes into the cache: {:?}",
        state.events
    );
}
