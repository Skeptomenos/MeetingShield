//! Synthetic end-to-end tests for the Google account lifecycle of the production session.
//!
//! Every test drives the real [`Session`]: the real `State`, the real engine adapter, the real
//! calendar refresh runtime and the real storage code at a throwaway root. Only the outside
//! world is replaced, by a synthetic `google::Provider`, a synthetic calendar transport and a
//! recording opener. No test constructs the production provider, opens a browser, reads a
//! Keychain, reaches a network or touches a user file.
//!
//! # The contract these tests pin
//!
//! ```ignore
//! session.attach_accounts(accounts::Runtime::new(provider, opener));
//! // provider: Arc<dyn crate::google::Provider>
//! // opener:   Arc<dyn Fn(&str) -> bool + Send + Sync>
//! ```
//!
//! * The opener receives the authorization URL once per attempt and returns whether the system
//!   browser opened it. The URL is never retained here and never logged.
//! * `Session::attach_accounts` before [`Session::initial`] starts one asynchronous inventory
//!   recovery ([`Provider::accounts`]). Attaching after `initial` skips recovery, so a test of a
//!   fresh sign-in starts from an empty inventory and never reads a token store.
//! * `Session::set_sync_wake` reaches the account runtime, and `attach_accounts` applies a wake
//!   that was registered before it, exactly as `Session::with_sync` does.
//! * Only a poll publishes a completion. No test sleeps or polls in a loop: each wait blocks on
//!   the wake the runtime sends after it queues a result, with a five-second bound.
//! * A sign-in that succeeds adds the account, requests a refresh in the same turn, selects the
//!   provider's default calendars **on first discovery only** (with alerts on, like Swift's
//!   `CalendarSettings.defaults(calendarID:)`), and persists.
//! * A sign-in that is cancelled, refused or superseded adds nothing, fetches nothing and says
//!   why. A reconnect bound to one account never adopts another identity.
//! * A removal asks the provider first. Until it succeeds nothing local is destroyed; when it
//!   succeeds the account, its calendars, meetings, settings entries and cache record are gone,
//!   so a restart cannot resurrect them.
//!
//! # Status
//!
//! These tests were written from the published contract as the specification for it. They pin
//! the observable behaviour, not the runtime's internals: the account runtime may serialize,
//! coalesce and cancel as it likes, as long as what reaches [`State`] and the cache is what is
//! asserted here. The file owns no production code and no real service.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use chrono::Duration as Chrono;
use shield_engine::sync::{
    Account as EngineAccount, Failure as SyncFailure, Request, SyncCache, Transport,
};

use crate::google::{Cancel, Error, Provider};
use crate::native::browser;
use crate::production::Session;
use crate::production::accounts;
use crate::production::sync;
use crate::shell::NOTIFICATION_PREFIX;
use crate::state::{Action, BrowserKind, State, Surface};

use super::{Recorder, TempRoot, poll_after, published_id, services_over, services_with};

/// The authorization URL the synthetic provider hands to the opener. Not a real endpoint.
const AUTH_URL: &str = "https://accounts.example.invalid/o/oauth2/auth?synthetic=1";

/// The one calendar the synthetic catalogue marks visible: the provider's default.
const DEFAULT_CALENDAR: &str = "work-primary";
/// A calendar the provider lists but does not select. The person opts in.
const SHARED_CALENDAR: &str = "team-shared";

const WORK_ACCOUNT: &str = "acct-work";
const OTHER_ACCOUNT: &str = "acct-other";

/// The provider's inventory entry for the synthetic work account.
fn work() -> EngineAccount {
    EngineAccount {
        id: WORK_ACCOUNT.to_string(),
        display_name: "Work".to_string(),
    }
}

/// A second identity, the one a mismatched reconnect would return.
fn other() -> EngineAccount {
    EngineAccount {
        id: OTHER_ACCOUNT.to_string(),
        display_name: "Other".to_string(),
    }
}

/// The meeting the provider's default calendar carries.
fn work_meeting() -> String {
    published_id(WORK_ACCOUNT, DEFAULT_CALENDAR, "work-one")
}

/// The same provider event, fetched for the second account.
///
/// Both accounts report the same calendar id and the same provider event id, so this pins that
/// the published occurrence still names its own account.
fn other_meeting() -> String {
    published_id(OTHER_ACCOUNT, DEFAULT_CALENDAR, "work-one")
}

/// The join link the synthetic feed publishes for each account.
fn join_link(account: &str) -> &'static str {
    match account {
        WORK_ACCOUNT => "https://meet.google.com/aaa-bbbb-ccc",
        OTHER_ACCOUNT => "https://meet.google.com/xxx-yyyy-zzz",
        other => panic!("no synthetic link for {other}"),
    }
}

/// The meeting the unselected calendar carries.
fn shared_meeting() -> String {
    published_id(WORK_ACCOUNT, SHARED_CALENDAR, "team-one")
}

fn calendar<'a>(state: &'a State, id: &str) -> &'a crate::state::Calendar {
    state
        .calendars
        .iter()
        .find(|calendar| calendar.id == id)
        .unwrap_or_else(|| panic!("the calendar {id} is published: {:?}", state.calendars))
}

/// One account's own copy of a calendar id, which another account may report too.
fn calendar_of<'a>(state: &'a State, account: &str, id: &str) -> &'a crate::state::Calendar {
    state
        .calendars
        .iter()
        .find(|calendar| calendar.account_id == account && calendar.id == id)
        .unwrap_or_else(|| panic!("{account}'s {id} is published: {:?}", state.calendars))
}

/// Where a due reminder for `id` currently sits on the alert surface.
fn alert_index(state: &State, id: &str) -> usize {
    state
        .alert
        .reminders
        .iter()
        .position(|reminder| reminder.event.id == id)
        .unwrap_or_else(|| panic!("{id} is alerting: {:?}", state.alert.reminders))
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------
// The synthetic provider
// ---------------------------------------------------------------------------------------------

/// What one scripted sign-in attempt does once the test lets it finish.
struct Plan {
    /// Signals the test that the attempt reached the provider.
    started: Sender<()>,
    /// Held until the test releases the attempt; `None` finishes immediately.
    release: Option<Receiver<()>>,
    outcome: Result<EngineAccount, Error>,
}

/// A sign-in attempt the test starts and can hold, release and observe.
struct Attempt {
    started: Receiver<()>,
    release: Option<Sender<()>>,
}

impl Attempt {
    /// Blocks until the provider is called, so cancelling or releasing never races the start.
    fn wait_started(&self) {
        self.started
            .recv_timeout(Duration::from_secs(5))
            .expect("the synthetic provider was asked to connect");
    }

    /// Lets a held attempt finish. A dropped test unblocks it with `Cancelled`.
    fn release(&self) {
        if let Some(release) = &self.release {
            let _ = release.send(());
        }
    }
}

struct CleanupWrite {
    started: Sender<()>,
    release: Receiver<()>,
    finished: Sender<()>,
}

/// A provider that answers from a script and records every question it is asked.
#[derive(Clone, Default)]
struct FakeProvider {
    /// Sign-in, recovery and removal calls, in order, for the "what was asked" checks.
    calls: Recorder,
    /// Calendar transport reads, for the "did anything fetch" checks.
    reads: Recorder,
    inventory: Arc<StdMutex<Vec<EngineAccount>>>,
    plans: Arc<StdMutex<VecDeque<Plan>>>,
    connects: Arc<StdMutex<Vec<Option<String>>>>,
    removals: Arc<StdMutex<Vec<String>>>,
    refusals: Arc<StdMutex<VecDeque<Error>>>,
    recovery_error: Arc<StdMutex<Option<Error>>>,
    cleanup: Arc<StdMutex<Option<CleanupWrite>>>,
    reconnect: Arc<StdMutex<Vec<String>>>,
}

impl FakeProvider {
    /// The inventory recovery returns.
    fn set_inventory(&self, inventory: Vec<EngineAccount>) {
        *lock(&self.inventory) = inventory;
    }

    /// Scripts one sign-in attempt. `hold` keeps it in flight until [`Attempt::release`].
    fn script(&self, outcome: Result<EngineAccount, Error>, hold: bool) -> Attempt {
        let (started, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = if hold {
            let (sender, receiver) = mpsc::channel();
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        lock(&self.plans).push_back(Plan {
            started,
            release: release_rx,
            outcome,
        });
        Attempt {
            started: started_rx,
            release: release_tx,
        }
    }

    /// Makes the next removal fail with `error`.
    fn refuse_removal(&self, error: Error) {
        lock(&self.refusals).push_back(error);
    }

    /// The account ids each sign-in asked for, `None` for a new account.
    fn connects(&self) -> Vec<Option<String>> {
        lock(&self.connects).clone()
    }

    /// The account ids removal was asked to drop, in order.
    fn removed(&self) -> Vec<String> {
        lock(&self.removals).clone()
    }

    /// How many calendar reads the injected transport served.
    fn fetches(&self) -> usize {
        self.reads.count("get ")
    }

    /// Whether any read was made on behalf of `account`.
    fn fetched_for(&self, account: &str) -> bool {
        self.reads.contains(&format!("get {account} "))
    }
}

impl Provider for FakeProvider {
    fn accounts(&self) -> Result<Vec<EngineAccount>, Error> {
        self.calls.record("accounts");
        if let Some(error) = lock(&self.recovery_error).take() {
            return Err(error);
        }
        let snapshot = lock(&self.inventory).clone();
        let cleanup = lock(&self.cleanup).take();
        if let Some(write) = cleanup {
            // A load can rewrite bookkeeping from its own inventory snapshot.
            // Hold no fake store lock across the interleaving.
            let _ = write.started.send(());
            write.release.recv().map_err(|_| Error::Cancelled)?;
            *lock(&self.inventory) = snapshot.clone();
            let _ = write.finished.send(());
        }
        Ok(snapshot)
    }

    fn connect(
        &self,
        expected: Option<&str>,
        _cancel: &Cancel,
        open: &mut dyn FnMut(&str) -> bool,
    ) -> Result<EngineAccount, Error> {
        lock(&self.connects).push(expected.map(str::to_string));
        self.calls
            .record(format!("connect {}", expected.unwrap_or("<new account>")));
        let Some(plan) = lock(&self.plans).pop_front() else {
            // Never panic on the attempt thread: an unscripted call fails visibly instead.
            self.calls.record("connect unscripted");
            return Err(Error::Busy);
        };
        let _ = plan.started.send(());
        // The real flow opens the browser first and then waits for the callback. A fake that
        // cannot open says so, exactly as the adapter would.
        if !open(AUTH_URL) {
            return Err(Error::Browser);
        }
        if let Some(release) = plan.release {
            // A dropped sender means the attempt is over; nothing may block forever.
            if release.recv().is_err() {
                return Err(Error::Cancelled);
            }
        }
        // The provider keeps the inventory: a token store lists the account it just saved.
        if let Ok(account) = &plan.outcome {
            let mut inventory = lock(&self.inventory);
            inventory.retain(|known| known.id != account.id);
            inventory.push(account.clone());
        }
        plan.outcome
    }

    fn remove(&self, account: &str) -> Result<(), Error> {
        lock(&self.removals).push(account.to_string());
        self.calls.record(format!("remove {account}"));
        match lock(&self.refusals).pop_front() {
            Some(error) => Err(error),
            None => {
                lock(&self.inventory).retain(|known| known.id != account);
                Ok(())
            }
        }
    }

    fn transport(&self) -> Box<dyn Transport + Send> {
        Box::new(FakeTransport {
            reads: self.reads.clone(),
        })
    }

    fn reconnect_required(&self) -> Vec<String> {
        lock(&self.reconnect).clone()
    }
}

// ---------------------------------------------------------------------------------------------
// The synthetic calendar transport
// ---------------------------------------------------------------------------------------------

/// One catalogue with a default calendar and one the person has not picked, plus one meeting
/// per calendar. Everything is synthetic and stays in the process.
struct FakeTransport {
    reads: Recorder,
}

impl Transport for FakeTransport {
    fn get(&mut self, request: &Request) -> Result<String, SyncFailure> {
        let path = request.url.path().to_string();
        self.reads.record(format!("get {} {path}", request.account));
        if path.ends_with("/calendarList") {
            return Ok(r#"{"items":[
                {"id":"work-primary","summary":"Work","primary":true,"selected":true,
                 "accessRole":"owner"},
                {"id":"team-shared","summary":"Team","primary":false,"selected":false,
                 "accessRole":"reader"}
            ]}"#
            .to_string());
        }
        if path.ends_with("/work-primary/events") {
            return Ok(page("work-one", "Synthetic standup"));
        }
        if path.ends_with("/team-shared/events") {
            return Ok(page("team-one", "Synthetic team sync"));
        }
        Err(SyncFailure::InvalidResponse)
    }
}

/// One events page with a meeting that starts soon and stays inside the protective window.
fn page(id: &str, title: &str) -> String {
    let now = chrono::Utc::now();
    format!(
        r#"{{"items":[{{"id":"{id}","summary":"{title}",
            "start":{{"dateTime":"{}"}},"end":{{"dateTime":"{}"}},
            "attendees":[{{"self":true,"responseStatus":"accepted"}}]}}]}}"#,
        (now + Chrono::minutes(10)).to_rfc3339(),
        (now + Chrono::minutes(40)).to_rfc3339(),
    )
}

/// The catalogue both synthetic accounts report: identical ids, one default and one not.
fn catalogue() -> String {
    r#"{"items":[
        {"id":"work-primary","summary":"Work","primary":true,"selected":true,
         "accessRole":"owner"},
        {"id":"team-shared","summary":"Team","primary":false,"selected":false,
         "accessRole":"reader"}
    ]}"#
    .to_string()
}

/// One events page whose meeting carries the join link of the account that fetched it.
///
/// The occurrence is the same on every fetch, as a provider's own record is. A page that moved
/// its timestamps from one fetch to the next would rightly make a pending launch result stale,
/// so the start and end are fixed when the feed is built and reused.
fn linked_page(id: &str, title: &str, url: &str, start: &str, end: &str) -> String {
    format!(
        r#"{{"items":[{{"id":"{id}","summary":"{title}",
            "start":{{"dateTime":"{start}"}},"end":{{"dateTime":"{end}"}},
            "conferenceData":{{"entryPoints":[
                {{"entryPointType":"video","uri":"{url}"}}]}},
            "attendees":[{{"self":true,"responseStatus":"accepted"}}]}}]}}"#
    )
}

/// A feed where two accounts report the same calendar ids, each with its own join link.
///
/// The same provider ids behind two identities are the case where a raw id is ambiguous and
/// every published occurrence, calendar and link must still name its own account.
///
/// The meeting starts one minute out, inside the default two-minute lead, so the reminder is
/// due and the alert surface, a banner and a join are all reachable.
struct SharedCatalogue {
    reads: Recorder,
    start: String,
    end: String,
}

impl SharedCatalogue {
    fn new(reads: Recorder) -> Self {
        let now = chrono::Utc::now();
        Self {
            reads,
            start: (now + Chrono::seconds(60)).to_rfc3339(),
            end: (now + Chrono::minutes(40)).to_rfc3339(),
        }
    }
}

impl Transport for SharedCatalogue {
    fn get(&mut self, request: &Request) -> Result<String, SyncFailure> {
        let path = request.url.path().to_string();
        self.reads.record(format!("get {} {path}", request.account));
        if path.ends_with("/calendarList") {
            return Ok(catalogue());
        }
        let link = join_link(&request.account);
        if path.ends_with("/work-primary/events") {
            return Ok(linked_page(
                "work-one",
                "Synthetic standup",
                link,
                &self.start,
                &self.end,
            ));
        }
        if path.ends_with("/team-shared/events") {
            return Ok(linked_page(
                "team-one",
                "Synthetic team sync",
                link,
                &self.start,
                &self.end,
            ));
        }
        Err(SyncFailure::InvalidResponse)
    }
}

/// A browser with one real profile and an executable, recording every launch.
struct ProfileBrowser {
    recorder: Recorder,
}

impl browser::Environment for ProfileBrowser {
    fn home(&self) -> std::path::PathBuf {
        std::path::PathBuf::from("/synthetic/home")
    }

    fn list(&self, _directory: &std::path::Path) -> std::io::Result<Vec<String>> {
        Ok(vec!["Default".to_string()])
    }

    fn read(&self, _path: &std::path::Path) -> std::io::Result<String> {
        Ok(r#"{"profile":{"name":"Work"}}"#.to_string())
    }

    fn executable(&self, _browser: browser::Browser) -> Option<std::path::PathBuf> {
        Some(std::path::PathBuf::from("/synthetic/Google Chrome"))
    }

    fn open_url(&self, url: &str) -> Result<(), browser::LaunchError> {
        self.recorder.record(format!("open {url}"));
        Ok(())
    }

    fn open_url_with(&self, bundle_id: &str, url: &str) -> Result<(), browser::LaunchError> {
        self.recorder.record(format!("open -b {bundle_id} {url}"));
        Ok(())
    }

    fn spawn(
        &self,
        executable: &std::path::Path,
        args: &[String],
    ) -> Result<(), browser::LaunchError> {
        self.recorder
            .record(format!("spawn {} {}", executable.display(), args.join(" ")));
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// The fixture
// ---------------------------------------------------------------------------------------------

/// One production session over synthetic services, a throwaway store and one throwaway cache.
struct Fixture {
    session: Session,
    state: State,
    root: TempRoot,
    provider: FakeProvider,
    /// Every URL the session handed to the system browser.
    opened: Recorder,
    /// What the app's own browser capability was asked to do.
    browser: Recorder,
    /// Every notification the app posted or removed.
    notifications: Recorder,
    /// The calendar reads a replaced transport served.
    reads: Recorder,
    /// The wake the runtimes call after queuing a result.
    woken: Receiver<()>,
    /// Polls advance the clock by a second each; this is the offset for the next poll.
    step: i64,
}

/// The parts a test replaces in the otherwise real wiring.
#[derive(Default)]
struct Wiring {
    /// The calendar transport; `None` uses the provider's own.
    transport: Option<Box<dyn Transport + Send>>,
    /// The browser capability; `None` records and opens nothing.
    browser: Option<Box<dyn browser::Environment + Send + Sync>>,
    /// The fetch records a replaced transport keeps, for the "did it fetch" checks.
    reads: Recorder,
}

impl Fixture {
    fn pause_inventory_cleanup(&mut self) -> (Sender<()>, Receiver<()>) {
        let (started, ready) = mpsc::channel();
        let (release, held) = mpsc::channel();
        let (finished, written) = mpsc::channel();
        *lock(&self.provider.cleanup) = Some(CleanupWrite {
            started,
            release: held,
            finished,
        });
        self.session.recover_accounts(&mut self.state);
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        (release, written)
    }

    fn allow_client_changes(&mut self) -> Recorder {
        self.state.settings.google_client_id = "original".into();
        self.session.configured_client = Some("original".into());
        let clients = Recorder::default();
        let created = clients.clone();
        let provider: Arc<dyn Provider> = Arc::new(self.provider.clone());
        let path = self.store().cache_path();
        self.session.provider_factory = Some(Box::new(move |client| {
            created.record(client.client_id());
            Ok((
                accounts::Runtime::new(provider.clone(), Arc::new(|_| true)),
                sync::Runtime::from_provider(
                    provider.clone(),
                    SyncCache::load(&path).unwrap_or_default(),
                    path.clone(),
                ),
            ))
        }));
        clients
    }

    /// A disconnected session: the inventory is empty and `initial` recovers nothing. The
    /// account runtime is attached after launch, so a test can drive a fresh sign-in.
    fn disconnected(label: &str) -> Self {
        Self::build(label, Vec::new(), false)
    }

    /// A session whose account is already stored. The runtime is attached before launch, so
    /// `initial` starts one asynchronous inventory recovery.
    fn recovered(label: &str, inventory: Vec<EngineAccount>) -> Self {
        Self::build(label, inventory, true)
    }

    /// A session whose wiring a test replaces: its own calendar feed and browser capability.
    fn wired(
        label: &str,
        inventory: Vec<EngineAccount>,
        recover_before_launch: bool,
        wiring: Wiring,
    ) -> Self {
        Self::build_with(label, inventory, recover_before_launch, wiring)
    }

    fn build(label: &str, inventory: Vec<EngineAccount>, recover_before_launch: bool) -> Self {
        Self::build_with(label, inventory, recover_before_launch, Wiring::default())
    }

    fn build_with(
        label: &str,
        inventory: Vec<EngineAccount>,
        recover_before_launch: bool,
        wiring: Wiring,
    ) -> Self {
        let root = TempRoot::new(label);
        let store = root.store();
        let cache = store.cache_path();
        let provider = FakeProvider::default();
        provider.set_inventory(inventory);

        // A build with a configured client id: the reducer refuses to start a sign-in
        // otherwise. Nothing else is seeded, so the app still starts disconnected.
        let mut configured = State::default();
        configured.settings.has_client_configuration = true;
        store
            .save(&configured)
            .expect("the synthetic settings are written");

        let opened = Recorder::default();
        let browser = Recorder::default();
        let notifications = Recorder::default();
        let reads = wiring.reads.clone();
        let (wake, woken) = mpsc::channel();

        // The refresh runtime is attached separately, exactly as the host would attach the
        // transport the provider hands over. Nothing here is a live transport.
        let runtime = match wiring.transport {
            Some(transport) => sync::Runtime::new(transport, SyncCache::default(), cache),
            None => sync::Runtime::from_provider(
                Arc::new(provider.clone()),
                SyncCache::default(),
                cache,
            ),
        };
        let environment: Box<dyn browser::Environment + Send + Sync> = match wiring.browser {
            Some(environment) => environment,
            None => Box::new(super::RecordingBrowser {
                recorder: browser.clone(),
                fail: false,
            }),
        };
        let mut session =
            Session::with_services(services_with(store, environment, notifications.clone()))
                .with_sync(runtime);
        session.set_sync_wake(Arc::new(move || {
            let _ = wake.send(());
        }));

        let opener = opener(opened.clone());
        if recover_before_launch {
            session.attach_accounts(accounts::Runtime::new(
                Arc::new(provider.clone()),
                Arc::clone(&opener),
            ));
        }
        let state = session.initial();
        if !recover_before_launch {
            session.attach_accounts(accounts::Runtime::new(Arc::new(provider.clone()), opener));
        }

        Self {
            session,
            state,
            root,
            provider,
            opened,
            browser,
            notifications,
            reads,
            woken,
            step: 0,
        }
    }

    /// One turn of the real runtime, one second later than the last.
    fn poll(&mut self) -> bool {
        self.step += 1;
        poll_after(&mut self.session, &mut self.state, self.step)
    }

    /// Polls on every wake until `done` holds, and fails with the state after five seconds.
    ///
    /// This waits for events, not for time: the account and refresh runtimes both call the
    /// session's wake after they queue a completion.
    fn wait_for(&mut self, what: &str, mut done: impl FnMut(&State, &FakeProvider) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if done(&self.state, &self.provider) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let _ = self.woken.recv_timeout(left);
            self.poll();
        }
        assert!(
            done(&self.state, &self.provider),
            "timed out waiting for {what}; accounts={:?} calendars={} events={} warnings={:?}",
            self.state.accounts,
            self.state.calendars.len(),
            self.state.events.len(),
            self.state.warnings,
        );
    }

    /// The store the session writes, for the restart checks.
    fn store(&self) -> crate::storage::Store {
        self.root.store()
    }
}

/// The browser the session receives: it records the URL and reports that it opened.
fn opener(opened: Recorder) -> Arc<dyn Fn(&str) -> bool + Send + Sync> {
    Arc::new(move |url: &str| {
        opened.record(url.to_string());
        true
    })
}

// ---------------------------------------------------------------------------------------------
// Success and default selection
// ---------------------------------------------------------------------------------------------

#[test]
fn confirmed_primary_address_reaches_state_on_sign_in_and_recovery() {
    let identity = EngineAccount {
        id: "studio@example.com".into(),
        display_name: "Team".into(),
    };
    let mut fresh = Fixture::disconnected("confirmed-primary");
    let attempt = fresh.provider.script(Ok(identity.clone()), false);
    fresh.state.dispatch(Action::ReconnectGoogle);
    fresh.poll();
    attempt.wait_started();
    let mut recovered = Fixture::recovered("recovered-primary", vec![identity.clone()]);
    for f in [&mut fresh, &mut recovered] {
        f.wait_for("confirmed address", |s, _| {
            s.account(&identity.id).is_some()
        });
        let account = f.state.account(&identity.id).unwrap();
        assert_eq!(account.email, identity.id);
        assert_eq!(account.display_identity(), identity.id);
    }
}

#[test]
fn opaque_recovered_accounts_have_distinct_safe_identities() {
    let identities = ["opaque-0001", "opaque-0002"].map(|id| EngineAccount {
        id: id.into(),
        display_name: "Team".into(),
    });
    let mut f = Fixture::recovered("opaque-primary", identities.to_vec());
    f.wait_for("both identities", |s, _| s.accounts.len() == 2);
    let labels = identities.map(|id| {
        let account = f.state.account(&id.id).unwrap();
        assert!(account.email.is_empty());
        let label = account.display_identity();
        assert!(!label.is_empty() && !label.contains(&id.id));
        label
    });
    assert_ne!(labels[0], labels[1]);
}

#[test]
fn a_first_sign_in_adds_the_account_selects_the_provider_default_and_fetches_its_meetings() {
    let mut fixture = Fixture::disconnected("accounts-connect");
    assert!(
        fixture.state.accounts.is_empty(),
        "a session with no inventory invents no account"
    );

    let attempt = fixture.provider.script(Ok(work()), false);
    fixture.state.dispatch(Action::ReconnectGoogle);
    fixture.poll();
    assert!(
        fixture.state.warnings.connecting,
        "a sign-in in flight is visible: {:?}",
        fixture.state.warnings
    );
    attempt.wait_started();

    fixture.wait_for("the account the provider returned", |state, _| {
        state.account(WORK_ACCOUNT).is_some()
    });
    assert!(
        !fixture.state.warnings.connecting,
        "a settled sign-in stops reporting progress"
    );
    assert_eq!(
        fixture.provider.connects(),
        vec![None],
        "a first sign-in asks for a new account"
    );
    assert_eq!(
        fixture.opened.events(),
        vec![AUTH_URL.to_string()],
        "the authorization URL reaches the opener exactly once"
    );
    let account = fixture
        .state
        .account(WORK_ACCOUNT)
        .expect("the account is published");
    assert_eq!(account.display_name, "Work");
    assert!(account.enabled, "a new account starts enabled");

    fixture.wait_for("the provider's first catalogue", |state, _| {
        state.calendars.len() == 2
    });
    fixture.wait_for("the default calendar's meeting", |state, _| {
        state.event(&work_meeting()).is_some()
    });

    let primary = calendar(&fixture.state, DEFAULT_CALENDAR);
    assert!(
        primary.selected && primary.alert_enabled,
        "a provider default starts selected with alerts on: {primary:?}"
    );
    let shared = calendar(&fixture.state, SHARED_CALENDAR);
    assert!(
        !shared.selected,
        "a calendar the provider does not select waits for the person: {shared:?}"
    );
    assert!(
        fixture.state.event(&shared_meeting()).is_none(),
        "an unselected calendar's meeting is not fetched: {:?}",
        fixture.state.events
    );
    assert!(
        !fixture.provider.reads.contains("/team-shared/events"),
        "an unselected calendar is never read: {:?}",
        fixture.provider.reads.events()
    );
    assert_ne!(
        fixture.state.health.title, "Calendar not connected",
        "a connected app is not reported as disconnected: {:?}",
        fixture.state.health
    );

    let mut restored = State::default();
    fixture
        .store()
        .load(&mut restored)
        .expect("the connected account is persisted");
    assert_eq!(restored.accounts, fixture.state.accounts);
}

// ---------------------------------------------------------------------------------------------
// Two accounts with the same calendar ids
//
// Both identities report `work-primary` and `team-shared`, and the default calendar carries the
// same provider event id for each. The account is part of every published key, so the two copies
// must stay independent: two calendars, two occurrences, two alert entries, one per account.
// ---------------------------------------------------------------------------------------------

/// A session where both accounts answer from the same synthetic catalogue.
fn shared_catalogue(label: &str, inventory: Vec<EngineAccount>, recovered: bool) -> Fixture {
    let reads = Recorder::default();
    Fixture::wired(
        label,
        inventory,
        recovered,
        Wiring {
            transport: Some(Box::new(SharedCatalogue::new(reads.clone()))),
            browser: None,
            reads,
        },
    )
}

#[test]
fn a_second_sign_in_publishes_its_own_copy_of_the_shared_calendar_ids() {
    let mut f = shared_catalogue("two-accounts-connect", Vec::new(), false);

    let first = f.provider.script(Ok(work()), false);
    f.state.dispatch(Action::ReconnectGoogle);
    f.poll();
    first.wait_started();
    f.wait_for("the first account's meeting", |state, _| {
        state.event(&work_meeting()).is_some()
    });
    let first_alerting: Vec<String> = f
        .state
        .alerting()
        .iter()
        .map(|event| event.id.clone())
        .collect();
    assert_eq!(f.state.surface, Surface::Alert);

    let second = f.provider.script(Ok(other()), false);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    second.wait_started();
    f.wait_for("both accounts", |state, _| {
        state.account(WORK_ACCOUNT).is_some() && state.account(OTHER_ACCOUNT).is_some()
    });
    f.wait_for("both catalogues", |state, _| state.calendars.len() == 4);
    f.wait_for("both meetings", |state, _| {
        state.event(&work_meeting()).is_some() && state.event(&other_meeting()).is_some()
    });

    assert_eq!(
        f.provider.connects(),
        vec![None, None],
        "the second sign-in is an unbound sign-in, not a renewal: {:?}",
        f.provider.calls.events()
    );
    assert!(
        f.reads.contains(&format!("get {WORK_ACCOUNT} "))
            && f.reads.contains(&format!("get {OTHER_ACCOUNT} ")),
        "both accounts were fetched: {:?}",
        f.reads.events()
    );
    assert_eq!(
        f.state.calendars.len(),
        4,
        "each account reports its own copies: {:?}",
        f.state.calendars
    );
    assert!(
        f.state.calendar_id_is_shared(DEFAULT_CALENDAR),
        "the raw id is ambiguous by design here"
    );
    for account in [WORK_ACCOUNT, OTHER_ACCOUNT] {
        let calendar = calendar_of(&f.state, account, DEFAULT_CALENDAR);
        assert!(
            calendar.selected && calendar.alert_enabled,
            "{account}'s default copy is selected with alerts on: {calendar:?}"
        );
        assert_eq!(
            f.state.calendar_selector(calendar),
            format!("{account}::{DEFAULT_CALENDAR}"),
            "a shared raw id is addressed through its account scope"
        );
        assert!(
            !calendar_of(&f.state, account, SHARED_CALENDAR).selected,
            "{account}'s unselected copy waits for the person"
        );
    }
    assert_ne!(
        work_meeting(),
        other_meeting(),
        "the same provider ids still publish distinct occurrences"
    );
    assert_eq!(
        f.state
            .event(&work_meeting())
            .map(|e| e.account_id.as_str()),
        Some(WORK_ACCOUNT)
    );
    assert_eq!(
        f.state
            .event(&other_meeting())
            .map(|e| e.account_id.as_str()),
        Some(OTHER_ACCOUNT)
    );

    let alerting: Vec<String> = f
        .state
        .alerting()
        .iter()
        .map(|event| event.id.clone())
        .collect();
    for id in [&work_meeting(), &other_meeting()] {
        assert!(alerting.contains(id), "{id} is alerting: {alerting:?}");
    }
    for id in &first_alerting {
        assert!(
            alerting.contains(id),
            "the second sign-in dropped an earlier alert: {alerting:?}"
        );
    }
    assert_eq!(
        f.state.surface,
        Surface::Alert,
        "the alert surface survives the second sign-in"
    );
    assert_eq!(
        f.state.health.title, "Protection is healthy",
        "two live accounts with alerts on read as healthy: {:?}",
        f.state.health
    );

    let mut restored = State::default();
    f.store()
        .load(&mut restored)
        .expect("both accounts are persisted");
    assert_eq!(restored.accounts.len(), 2);
    assert_eq!(
        restored.calendars.len(),
        4,
        "a restart keeps one catalogue per account: {:?}",
        restored.calendars
    );
    assert!(
        restored.calendar_id_is_shared(DEFAULT_CALENDAR),
        "the restored catalogue still holds both copies of the shared id"
    );
}

#[test]
fn two_recovered_accounts_keep_an_independent_selection_of_the_shared_calendar() {
    let mut f = shared_catalogue("two-accounts-select", vec![work(), other()], true);
    f.wait_for("both meetings", |state, _| {
        state.event(&work_meeting()).is_some() && state.event(&other_meeting()).is_some()
    });
    f.wait_for("both catalogues", |state, _| state.calendars.len() == 4);

    let work_selector = format!("{WORK_ACCOUNT}::{DEFAULT_CALENDAR}");
    let other_selector = format!("{OTHER_ACCOUNT}::{DEFAULT_CALENDAR}");
    assert_eq!(
        f.state
            .calendar_by_selector(&work_selector)
            .map(|calendar| calendar.account_id.as_str()),
        Some(WORK_ACCOUNT),
        "the scoped selector reaches the account's own copy"
    );

    // Turn the work copy off. The other account's copy of the same raw id stays on.
    f.state.dispatch(Action::SetCalendarSelected {
        calendar: work_selector.clone(),
        selected: false,
    });
    f.poll();
    f.wait_for("the work copy to stop fetching", |state, _| {
        state.event(&work_meeting()).is_none()
    });

    assert!(!calendar_of(&f.state, WORK_ACCOUNT, DEFAULT_CALENDAR).selected);
    assert!(
        calendar_of(&f.state, OTHER_ACCOUNT, DEFAULT_CALENDAR).selected,
        "one account's choice must not reach the other's copy: {:?}",
        f.state.calendars
    );
    assert!(
        f.state.event(&other_meeting()).is_some(),
        "the surviving selection keeps its meeting: {:?}",
        f.state.events
    );
    assert_eq!(
        f.state
            .alerting()
            .iter()
            .map(|e| e.id.clone())
            .collect::<Vec<_>>(),
        vec![other_meeting()],
        "only the selected account's meeting is alerting"
    );

    let mut restored = State::default();
    f.store()
        .load(&mut restored)
        .expect("the catalogue is persisted");
    assert!(
        !calendar_of(&restored, WORK_ACCOUNT, DEFAULT_CALENDAR).selected,
        "the deselection survives a restart"
    );
    assert!(
        calendar_of(&restored, OTHER_ACCOUNT, DEFAULT_CALENDAR).selected,
        "the other account's selection survives a restart"
    );
    assert_eq!(
        restored.calendar_selector(calendar_of(&restored, OTHER_ACCOUNT, DEFAULT_CALENDAR)),
        other_selector,
        "the restored shared id is still addressed through its account scope"
    );
}

#[test]
fn replacement_cannot_remove_before_old_inventory_cleanup_finishes() {
    let mut f = Fixture::disconnected("replace-cleanup");
    f.provider.set_inventory(vec![work()]);
    f.state.accounts.push(crate::state::Account {
        id: WORK_ACCOUNT.into(),
        display_name: "Work".into(),
        email: String::new(),
        enabled: true,
    });
    let clients = f.allow_client_changes();
    let (release, written) = f.pause_inventory_cleanup();
    f.state.dispatch(Action::SetGoogleClientId("next".into()));
    f.poll();
    let replaced_early = !clients.events().is_empty();
    f.state.dispatch(Action::RemoveAccount(WORK_ACCOUNT.into()));
    f.state.dispatch(Action::ConfirmRemoveAccount);
    f.poll();
    // If replacement raced ahead, force its removal to finish before the
    // paused write. A serialized worker instead queues removal behind cleanup.
    if replaced_early {
        f.wait_for("replacement removal", |s, _| s.accounts.is_empty());
    }
    release.send(()).unwrap();
    written.recv_timeout(Duration::from_secs(5)).unwrap();
    f.wait_for("confirmed removal", |s, _| s.accounts.is_empty());
    assert!(
        lock(&f.provider.inventory).is_empty(),
        "old recovery resurrected a removed account"
    );
    assert!(!replaced_early);
    f.wait_for("replacement inventory", |_, p| {
        p.calls.count("accounts") == 2
    });
    assert_eq!(clients.events(), ["next"]);
    assert_eq!(f.provider.removed(), [WORK_ACCOUNT]);
    assert!(f.state.accounts.is_empty());
}

#[test]
fn clearing_client_waits_for_inventory_cleanup_without_showing_sign_in() {
    let mut f = Fixture::disconnected("clear-cleanup");
    let clients = f.allow_client_changes();
    let (release, written) = f.pause_inventory_cleanup();
    f.state.dispatch(Action::SetGoogleClientId(String::new()));
    f.poll();
    assert!(
        f.session.accounts.is_some(),
        "cleared while recovery could still write"
    );
    assert!(!f.state.warnings.connecting);
    release.send(()).unwrap();
    written.recv_timeout(Duration::from_secs(5)).unwrap();
    f.woken.recv_timeout(Duration::from_secs(5)).unwrap();
    f.poll();
    assert!(f.session.accounts.is_none() && f.session.sync.is_none());
    assert!(clients.events().is_empty());
}

#[test]
fn import_of_the_active_id_replaces_the_provider_only_after_cleanup() {
    let mut f = Fixture::disconnected("same-id-import");
    let clients = f.allow_client_changes();
    let (release, written) = f.pause_inventory_cleanup();
    f.session.desktop.pending = Some((
        f.state.edit.client_revision,
        crate::google::Config::new("original".into(), Some("synthetic-import-marker".into())),
    ));
    f.poll();
    assert!(clients.events().is_empty());
    release.send(()).unwrap();
    written.recv_timeout(Duration::from_secs(5)).unwrap();
    f.woken.recv_timeout(Duration::from_secs(5)).unwrap();
    f.poll();
    assert_eq!(clients.events(), ["original"]);
    assert!(f.session.desktop.pending.is_none());
    assert!(
        f.state
            .warnings
            .oauth_import
            .as_deref()
            .is_some_and(|s| s.contains("restart"))
    );
    assert!(!format!("{:?}", f.state).contains("synthetic-import-marker"));
    let saved = std::fs::read_to_string(f.store().settings_path()).unwrap();
    assert!(!saved.contains("synthetic-import-marker"));
    assert!(saved.contains("original"));
    let mut restored = State::default();
    f.store().load(&mut restored).unwrap();
    assert_eq!(restored.settings.google_client_id, "original");
    assert!(restored.warnings.oauth_import.is_none());
}

#[test]
fn rejected_provider_setup_keeps_prior_calendar_refresh_armed() {
    let mut f = Fixture::recovered("failed-factory", vec![work()]);
    f.wait_for("previous meeting", |s, _| {
        s.event(&work_meeting()).is_some()
    });
    f.allow_client_changes();
    let old = f.session.accounts.as_ref().unwrap().provider().clone();
    f.session.provider_factory = Some(Box::new(|_| Err(Error::Configuration)));
    f.session.desktop.picker = Some(Arc::new(|| Ok(Some(desktop_fixture()))));
    f.state.dispatch(Action::ImportDesktopJson);
    f.poll();
    f.wait_for("failure feedback", |s, _| {
        s.warnings
            .oauth_import
            .as_deref()
            .is_some_and(|s| s.contains("previous"))
    });
    assert!(Arc::ptr_eq(
        &old,
        f.session.accounts.as_ref().unwrap().provider()
    ));
    assert_eq!(f.state.settings.google_client_id, "original");
    assert!(f.session.sync.as_ref().unwrap().next_refresh_at().is_some());
}

#[test]
fn repeated_json_selection_refreshes_the_same_id_and_manual_edits_discard_it() {
    let mut f = Fixture::disconnected("import-repeat");
    let clients = f.allow_client_changes();
    let selections = Recorder::default();
    let calls = selections.clone();
    f.session.desktop.picker = Some(Arc::new(move || {
        calls.record("pick");
        Ok(Some(desktop_fixture()))
    }));
    for expected in [1, 2] {
        f.state.dispatch(Action::ImportDesktopJson);
        f.state.dispatch(Action::ImportDesktopJson);
        f.poll();
        f.wait_for("reimport", |_, p| p.calls.count("accounts") == expected);
        assert_eq!(clients.events().len(), expected);
        assert_eq!(selections.count("pick"), expected);
    }
    f.state
        .dispatch(Action::SetGoogleClientId("manual-client".into()));
    f.poll();
    f.wait_for("manual selection", |_, p| p.calls.count("accounts") == 3);
    assert_eq!(clients.events(), [IMPORT_ID, IMPORT_ID, "manual-client"]);
    assert!(f.session.desktop.pending.is_none());
    assert!(f.state.warnings.oauth_import.is_none());
}

#[test]
fn import_caps_bytes_before_parsing_and_never_opens_in_preview() {
    let mut f = Fixture::disconnected("bounded-import");
    let clients = f.allow_client_changes();
    let calls = Recorder::default();
    let picks = calls.clone();
    f.session.desktop.picker = Some(Arc::new(move || {
        picks.record("choose");
        let mut data = desktop_fixture();
        data.resize(64 * 1024 + 1, b' ');
        Ok(Some(data))
    }));
    f.state.dispatch(Action::ImportDesktopJson);
    f.state.dispatch(Action::PreviewAlert);
    f.poll();
    assert_eq!(calls.count("choose"), 0);
    f.state.dispatch(Action::ClosePreview);
    f.state.dispatch(Action::ImportDesktopJson);
    f.poll();
    f.woken.recv_timeout(Duration::from_secs(5)).unwrap();
    f.poll();
    assert_eq!(calls.count("choose"), 1);
    assert!(
        f.state
            .warnings
            .oauth_import
            .as_deref()
            .is_some_and(|s| s.contains("64 KiB"))
    );
    assert!(clients.events().is_empty());
}

#[test]
fn cancelling_or_rejecting_json_keeps_the_existing_provider() {
    for result in [Ok(None), Err(()), Ok(Some(b"synthetic-invalid".to_vec()))] {
        let mut f = Fixture::disconnected("failed-import");
        let clients = f.allow_client_changes();
        let old = f.session.accounts.as_ref().unwrap().provider().clone();
        f.session.desktop.picker = Some(Arc::new(move || result.clone()));
        f.state.dispatch(Action::ImportDesktopJson);
        f.poll();
        f.woken.recv_timeout(Duration::from_secs(5)).unwrap();
        f.poll();
        assert!(clients.events().is_empty());
        assert!(Arc::ptr_eq(
            &old,
            f.session.accounts.as_ref().unwrap().provider()
        ));
        assert_eq!(f.state.settings.google_client_id, "original");
        assert!(
            !f.state
                .warnings
                .oauth_import
                .as_deref()
                .unwrap()
                .contains("synthetic-invalid")
        );
        assert!(
            !std::fs::read_to_string(f.store().settings_path())
                .unwrap()
                .contains("synthetic-invalid")
        );
    }
}

#[test]
fn manual_change_while_choosing_rejects_late_json_even_after_revert() {
    let mut f = Fixture::disconnected("stale-import");
    let clients = f.allow_client_changes();
    let (release, held) = mpsc::channel();
    let held = StdMutex::new(held);
    f.session.desktop.picker = Some(Arc::new(move || {
        lock(&held).recv().unwrap();
        Ok(Some(desktop_fixture()))
    }));
    f.state.dispatch(Action::ImportDesktopJson);
    f.poll();
    f.state.dispatch(Action::SetGoogleClientId("middle".into()));
    f.state
        .dispatch(Action::SetGoogleClientId("original".into()));
    release.send(()).unwrap();
    f.woken.recv_timeout(Duration::from_secs(5)).unwrap();
    f.poll();
    assert!(clients.events().is_empty());
    assert_eq!(f.state.settings.google_client_id, "original");
}

const IMPORT_ID: &str = "123456789012-synthetic.apps.googleusercontent.com";
fn desktop_fixture() -> Vec<u8> {
    br#"{"installed":{"client_id":"123456789012-synthetic.apps.googleusercontent.com","client_secret":"synthetic-import-marker","project_id":"synthetic","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token","redirect_uris":["http://localhost"]}}"#.to_vec()
}

#[test]
fn local_json_configures_an_unconnected_session_and_recovers_both_accounts() {
    let mut f = Fixture::disconnected("json-import");
    let clients = f.allow_client_changes();
    f.state.dispatch(Action::SetGoogleClientId(String::new()));
    f.poll();
    f.provider.set_inventory(vec![work(), other()]);
    let host = std::thread::current().id();
    f.session.desktop.picker = Some(Arc::new(move || {
        assert_ne!(std::thread::current().id(), host);
        Ok(Some(desktop_fixture()))
    }));
    f.state.dispatch(Action::ImportDesktopJson);
    f.poll();
    f.wait_for("both imported accounts", |s, _| s.accounts.len() == 2);
    assert_eq!(clients.events(), [IMPORT_ID]);
    assert_eq!(f.state.settings.google_client_id, IMPORT_ID);
    assert_eq!(f.state.edit.google_client_id.text, IMPORT_ID);
    assert!(f.provider.connects().is_empty());
    assert!(!format!("{:?}", f.state).contains("synthetic-import-marker"));
    assert!(
        !std::fs::read_to_string(f.store().settings_path())
            .unwrap()
            .contains("synthetic-import-marker")
    );
}

#[test]
fn applying_client_waits_for_calendar_transport_and_discards_its_result() {
    struct HeldFetch(Sender<()>, Receiver<()>);
    impl Transport for HeldFetch {
        fn get(&mut self, _: &Request) -> Result<String, SyncFailure> {
            let _ = self.0.send(());
            let _ = self.1.recv();
            Err(SyncFailure::Offline)
        }
    }
    let mut f = Fixture::recovered("replace-fetch", vec![work()]);
    f.wait_for("previous meeting", |s, _| {
        s.event(&work_meeting()).is_some()
    });
    let clients = f.allow_client_changes();
    let (started, ready) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let path = f.store().cache_path();
    f.session.attach_sync(sync::Runtime::new(
        Box::new(HeldFetch(started, held)),
        SyncCache::load(&path).unwrap(),
        path,
    ));
    f.session.request_sync(&f.state);
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    f.state.dispatch(Action::SetGoogleClientId("next".into()));
    f.poll();
    assert!(clients.events().is_empty(), "old transport can still write");
    release.send(()).unwrap();
    f.wait_for("new inventory", |_, p| p.calls.count("accounts") == 2);
    assert_eq!(clients.events(), ["next"]);
    assert!(f.state.warnings.status.is_none());
}

#[test]
fn applying_client_during_commit_recovers_only_after_the_write() {
    let mut f = Fixture::disconnected("replace-commit");
    let clients = f.allow_client_changes();
    let first = f.provider.script(Ok(work()), true);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    first.wait_started();
    for client in ["middle", "final", "final"] {
        f.state.dispatch(Action::SetGoogleClientId(client.into()));
        f.poll();
    }
    let mut saved = State::default();
    f.store().load(&mut saved).unwrap();
    assert_eq!(saved.settings.google_client_id, "final");
    assert!(clients.events().is_empty());
    assert!(f.state.warnings.connecting);
    first.release();
    f.wait_for("committed meeting after replacement", |s, _| {
        s.event(&work_meeting()).is_some()
    });
    assert_eq!(clients.events(), ["final"]);
    assert_eq!(f.provider.calls.count("accounts"), 1);
    f.store().load(&mut saved).unwrap();
    assert_eq!(saved.settings.google_client_id, "final");
    assert!(saved.account(WORK_ACCOUNT).is_some());
    f.state.dispatch(Action::SetGoogleClientId("final".into()));
    f.poll();
    assert_eq!(clients.events(), ["final"]);
}

#[test]
fn clearing_client_after_cancel_still_drains_a_same_turn_removal() {
    let mut f = Fixture::recovered("clear-drain", vec![work()]);
    f.wait_for("prior meeting", |s, _| s.event(&work_meeting()).is_some());
    let clients = f.allow_client_changes();
    let first = f.provider.script(Err(Error::Cancelled), true);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    first.wait_started();
    f.state.dispatch(Action::CancelConnect);
    f.poll();
    assert!(!f.state.warnings.connecting);
    f.state.dispatch(Action::RemoveAccount(WORK_ACCOUNT.into()));
    f.state.dispatch(Action::ConfirmRemoveAccount);
    f.state.dispatch(Action::SetGoogleClientId(String::new()));
    f.poll();
    assert!(
        f.session
            .accounts
            .as_ref()
            .is_some_and(accounts::Runtime::busy)
    );
    first.release();
    f.wait_for("confirmed removal on clear", |s, _| s.accounts.is_empty());
    assert!(clients.events().is_empty());
    assert!(f.session.accounts.is_none() && f.session.sync.is_none());
    assert_eq!(f.provider.removed(), [WORK_ACCOUNT]);
    let mut saved = State::default();
    f.store().load(&mut saved).unwrap();
    assert!(saved.settings.google_client_id.is_empty() && !saved.settings.has_client_configuration);
    assert!(saved.accounts.is_empty());
    assert!(
        SyncCache::load(&f.store().cache_path())
            .unwrap()
            .get(WORK_ACCOUNT)
            .is_none()
    );
}

#[test]
fn reverting_pending_client_keeps_the_original_worker() {
    let mut f = Fixture::disconnected("revert-client");
    let clients = f.allow_client_changes();
    let attempt = f.provider.script(Ok(work()), true);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    attempt.wait_started();
    for client in ["middle", "original"] {
        f.state.dispatch(Action::SetGoogleClientId(client.into()));
        f.poll();
    }
    attempt.release();
    f.wait_for("original client meeting", |s, _| {
        s.event(&work_meeting()).is_some()
    });
    assert!(clients.events().is_empty());
    let mut saved = State::default();
    f.store().load(&mut saved).unwrap();
    assert_eq!(saved.settings.google_client_id, "original");
}

#[test]
fn applying_client_does_not_abandon_a_queued_confirmed_removal() {
    let mut f = Fixture::recovered("replace-remove", vec![work()]);
    f.wait_for("prior meeting", |s, _| s.event(&work_meeting()).is_some());
    let clients = f.allow_client_changes();
    let first = f.provider.script(Ok(other()), true);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    first.wait_started();
    f.state.dispatch(Action::RemoveAccount(WORK_ACCOUNT.into()));
    f.state.dispatch(Action::ConfirmRemoveAccount);
    f.poll();
    f.state
        .dispatch(Action::SetGoogleClientId("replacement".into()));
    f.poll();
    first.release();
    f.wait_for("confirmed removal", |s, p| {
        !p.removed().is_empty() && s.account(WORK_ACCOUNT).is_none()
    });
    f.wait_for("replacement inventory", |s, p| {
        p.calls.count("accounts") == 2 && s.account(OTHER_ACCOUNT).is_some()
    });
    assert_eq!(clients.events(), ["replacement"]);
    assert_eq!(f.provider.removed(), [WORK_ACCOUNT]);
    assert_eq!(*lock(&f.provider.inventory), vec![other()]);
    assert!(
        SyncCache::load(&f.store().cache_path())
            .unwrap()
            .get(WORK_ACCOUNT)
            .is_none()
    );
}

#[test]
fn applying_the_client_id_attaches_one_provider_and_clearing_it_disconnects() {
    let mut fixture = Fixture::disconnected("configured-session");
    let provider = fixture.provider.clone();
    provider.set_inventory(vec![work()]);
    let path = fixture.store().cache_path();
    let factory = move |client: crate::google::Config| {
        assert_eq!(client.client_id(), "synthetic-client");
        let provider: Arc<dyn Provider> = Arc::new(provider.clone());
        let runtime =
            sync::Runtime::from_provider(provider.clone(), SyncCache::default(), path.clone());
        Ok((
            accounts::Runtime::new(provider, Arc::new(|_| false)),
            runtime,
        ))
    };
    fixture.session.provider_factory = Some(Box::new(factory));
    fixture.poll();
    assert!(fixture.session.accounts.is_none());
    fixture
        .state
        .dispatch(Action::SetGoogleClientId("synthetic-client".into()));
    fixture.poll();
    fixture.wait_for("configured account", |state, _| {
        state.event(&work_meeting()).is_some()
    });
    assert_eq!(fixture.provider.calls.count("accounts"), 1);
    fixture
        .state
        .dispatch(Action::SetGoogleClientId(String::new()));
    fixture.poll();
    assert!(fixture.session.accounts.is_none());
    assert!(fixture.session.sync.is_none());
    assert!(!fixture.state.settings.has_client_configuration);
    assert!(fixture.state.events.iter().all(|e| e.from_cache));
}

#[test]
fn failed_inventory_recovery_preserves_cache_and_refresh_retries_it() {
    let mut fixture = Fixture::recovered("inventory-retry", vec![work()]);
    fixture.wait_for("cached event", |s, _| s.event(&work_meeting()).is_some());
    let prior = fixture.state.accounts.clone();
    *lock(&fixture.provider.recovery_error) = Some(Error::Storage);
    fixture.session.recover_accounts(&mut fixture.state);
    fixture.wait_for("inventory failure", |s, _| s.warnings.status.is_some());
    assert_eq!(fixture.state.accounts, prior);
    assert!(fixture.state.event(&work_meeting()).is_some());
    fixture.provider.set_inventory(Vec::new());
    fixture.state.effects.push(crate::state::Effect::Refresh);
    fixture.poll();
    fixture.wait_for("recovered account removal", |s, _| s.accounts.is_empty());
    assert!(fixture.state.events.is_empty());
    assert!(
        SyncCache::load(&fixture.store().cache_path())
            .unwrap()
            .get(WORK_ACCOUNT)
            .is_none()
    );
}

#[test]
fn a_provider_reconnect_warning_tracks_only_current_accounts() {
    let mut fixture = Fixture::recovered("reconnect-warning", vec![work()]);
    *lock(&fixture.provider.reconnect) = vec![WORK_ACCOUNT.into()];
    fixture.wait_for("reconnect warning", |s, _| {
        s.warnings
            .status
            .as_deref()
            .is_some_and(|s| s.contains("Reconnect"))
    });
    *lock(&fixture.provider.reconnect) = vec![OTHER_ACCOUNT.into()];
    fixture.state.effects.push(crate::state::Effect::Refresh);
    fixture.poll();
    fixture.wait_for("reconnect warning cleared", |s, _| {
        s.warnings.status.is_none()
    });
}

#[test]
fn a_stored_account_is_recovered_off_the_launch_path_and_selects_its_defaults_once() {
    let mut fixture = Fixture::recovered("accounts-recover", vec![work()]);
    assert!(
        fixture.state.accounts.is_empty(),
        "recovery never blocks the launch: {:?}",
        fixture.state.accounts
    );
    assert!(
        !fixture.state.warnings.connecting,
        "recovery is not a sign-in: {:?}",
        fixture.state.warnings
    );

    fixture.wait_for("the recovered account", |state, _| {
        state.account(WORK_ACCOUNT).is_some()
    });
    assert!(
        fixture.provider.connects().is_empty(),
        "recovery never asks for a sign-in: {:?}",
        fixture.provider.calls.events()
    );
    assert!(
        fixture.opened.events().is_empty(),
        "recovery opens no browser: {:?}",
        fixture.opened.events()
    );

    fixture.wait_for("the default calendar's meeting", |state, _| {
        state.event(&work_meeting()).is_some()
    });
    assert!(
        calendar(&fixture.state, DEFAULT_CALENDAR).selected,
        "a recovered account keeps its default selection"
    );
    assert!(
        !fixture.state.warnings.connecting,
        "recovery leaves no progress line: {:?}",
        fixture.state.warnings
    );
}

// ---------------------------------------------------------------------------------------------
// Manual selection and reconnect
// ---------------------------------------------------------------------------------------------

#[test]
fn a_manual_calendar_selection_drives_the_fetch_and_survives_a_reconnect() {
    let mut fixture = Fixture::recovered("accounts-selection", vec![work()]);
    fixture.wait_for("the default calendar's meeting", |state, _| {
        state.event(&work_meeting()).is_some()
    });
    assert!(
        fixture.state.event(&shared_meeting()).is_none(),
        "the unselected calendar is not fetched: {:?}",
        fixture.state.events
    );

    // The person turns the default calendar off and the shared one on.
    fixture.state.dispatch(Action::SetCalendarSelected {
        calendar: DEFAULT_CALENDAR.to_string(),
        selected: false,
    });
    fixture.state.dispatch(Action::SetCalendarSelected {
        calendar: SHARED_CALENDAR.to_string(),
        selected: true,
    });
    fixture.poll();
    fixture.wait_for("the newly selected calendar's meeting", |state, _| {
        state.event(&shared_meeting()).is_some() && state.event(&work_meeting()).is_none()
    });
    let fetches = fixture.provider.fetches();

    // A reconnect of that one account refreshes it without touching the choice.
    let attempt = fixture.provider.script(Ok(work()), false);
    fixture
        .state
        .dispatch(Action::ReconnectAccount(WORK_ACCOUNT.to_string()));
    fixture.poll();
    attempt.wait_started();
    fixture.wait_for("the refresh a reconnect asks for", |_, provider| {
        provider.fetches() > fetches
    });

    assert_eq!(
        fixture.provider.connects(),
        vec![Some(WORK_ACCOUNT.to_string())],
        "a reconnect names the account it is for"
    );
    assert_eq!(
        fixture.state.accounts.len(),
        1,
        "a reconnect adds no second account: {:?}",
        fixture.state.accounts
    );
    assert_eq!(
        fixture.state.calendars.len(),
        2,
        "a reconnect duplicates no calendar: {:?}",
        fixture.state.calendars
    );
    assert!(
        !calendar(&fixture.state, DEFAULT_CALENDAR).selected,
        "a refresh must not re-select a calendar the person turned off"
    );
    assert!(calendar(&fixture.state, SHARED_CALENDAR).selected);
    assert!(
        !fixture.state.warnings.connecting,
        "a settled reconnect stops reporting progress"
    );
    let mut restored = State::default();
    fixture
        .store()
        .load(&mut restored)
        .expect("the selection is persisted");
    assert!(
        !restored
            .calendars
            .iter()
            .any(|c| c.id == DEFAULT_CALENDAR && c.selected)
    );
}

// ---------------------------------------------------------------------------------------------
// Cancelled, refused and superseded sign-ins
// ---------------------------------------------------------------------------------------------

#[test]
fn committed_older_attempt_keeps_newer_sign_in_cancellable() {
    let mut f = Fixture::disconnected("two-attempts");
    let first = f.provider.script(Ok(work()), true);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    first.wait_started();
    f.state.dispatch(Action::CancelConnect);
    f.poll();
    let second = f.provider.script(Err(Error::Storage), true);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    first.release();
    second.wait_started();
    f.poll();
    assert!(f.state.account(WORK_ACCOUNT).is_some());
    assert!(f.state.warnings.connecting);
    f.state.dispatch(Action::CancelConnect);
    f.poll();
    second.release();
    f.wait_for("save failure", |s, _| {
        s.warnings
            .status
            .as_deref()
            .is_some_and(|s| s.contains("storage"))
    });
    assert_eq!(f.provider.accounts().unwrap(), vec![work()]);
    assert_eq!(f.state.accounts.len(), 1);
}

#[test]
fn committed_sign_in_matches_restart_even_when_cancel_races_the_write() {
    let mut f = Fixture::disconnected("commit-cancel");
    let attempt = f.provider.script(Ok(work()), true);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    attempt.wait_started();
    f.state.dispatch(Action::CancelConnect);
    f.poll();
    attempt.release();
    f.woken.recv_timeout(Duration::from_secs(5)).unwrap();
    f.poll();
    assert_eq!(*lock(&f.provider.inventory), vec![work()]);
    let before = f.state.accounts.clone();
    let mut saved = State::default();
    f.store().load(&mut saved).unwrap();
    assert_eq!(saved.accounts, before);
    f.session = Session::with_services(services_over(f.store(), Recorder::default()));
    f.session.attach_accounts(accounts::Runtime::new(
        Arc::new(f.provider.clone()),
        Arc::new(|_| false),
    ));
    let (wake, receiver) = mpsc::channel();
    f.session.set_sync_wake(Arc::new(move || {
        let _ = wake.send(());
    }));
    f.state = f.session.initial();
    receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    f.poll();
    assert!(f.state.account(WORK_ACCOUNT).is_some());
    assert_eq!(before, f.state.accounts);
}

#[test]
fn unrelated_inventory_cannot_hide_cancel_during_sign_in() {
    let mut f = Fixture::disconnected("inventory-race");
    f.session.recover_accounts(&mut f.state);
    f.woken.recv_timeout(Duration::from_secs(5)).unwrap();
    let attempt = f.provider.script(Err(Error::Cancelled), true);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    attempt.wait_started();
    assert!(f.state.warnings.connecting);
    assert_eq!(
        f.state.dispatch(Action::CancelConnect),
        vec![crate::state::Effect::CancelConnect]
    );
    f.poll();
    attempt.release();
}

#[test]
fn inventory_failure_arms_a_bounded_automatic_retry() {
    let mut f = Fixture::disconnected("inventory-timer");
    f.provider.set_inventory(vec![work()]);
    *lock(&f.provider.recovery_error) = Some(Error::Storage);
    f.state = f.session.initial();
    f.wait_for("startup failure", |s, _| s.warnings.status.is_some());
    let deadline = f
        .state
        .derived
        .next_action_at
        .expect("inventory retry deadline");
    let delay = deadline - f.state.now.timestamp();
    assert_eq!(delay, 30);
    let start = f.state.now;
    f.session
        .poll(&mut f.state, start + Chrono::seconds(delay - 1));
    assert_eq!(f.provider.calls.count("accounts"), 1);
    *lock(&f.provider.recovery_error) = Some(Error::Storage);
    f.session.poll(&mut f.state, start + Chrono::seconds(delay));
    f.woken.recv_timeout(Duration::from_secs(5)).unwrap();
    f.poll();
    let retry = f.state.now + Chrono::seconds(30);
    assert_eq!(f.state.derived.next_action_at, Some(retry.timestamp()));
    assert_eq!(f.provider.calls.count("accounts"), 2);
    assert_eq!(f.provider.fetches(), 0);
    f.session.poll(&mut f.state, retry);
    f.wait_for("automatic recovery", |s, _| {
        s.event(&work_meeting()).is_some()
    });
    assert_eq!(f.provider.calls.count("accounts"), 3);
}

#[test]
fn a_cancelled_sign_in_adds_nothing_and_a_late_result_is_discarded() {
    let mut fixture = Fixture::disconnected("accounts-cancel");
    let attempt = fixture.provider.script(Err(Error::Cancelled), true);
    fixture.state.dispatch(Action::ReconnectGoogle);
    fixture.poll();
    attempt.wait_started();

    fixture.state.dispatch(Action::CancelConnect);
    fixture.poll();
    assert!(
        !fixture.state.warnings.connecting,
        "a cancelled sign-in stops reporting progress: {:?}",
        fixture.state.warnings
    );
    let status = fixture.state.warnings.status.clone().unwrap_or_default();
    assert!(
        status.to_lowercase().contains("cancel"),
        "the cancellation is visible: {status:?}"
    );

    // The provider cancelled before committing.
    attempt.release();
    let _ = fixture.woken.recv_timeout(Duration::from_secs(2));
    fixture.poll();
    assert!(
        fixture.state.accounts.is_empty(),
        "a cancelled sign-in added an account: {:?}",
        fixture.state.accounts
    );
    assert!(
        fixture.state.calendars.is_empty(),
        "a cancelled sign-in discovered calendars: {:?}",
        fixture.state.calendars
    );
    assert_eq!(
        fixture.provider.fetches(),
        0,
        "a cancelled sign-in fetches nothing: {:?}",
        fixture.provider.reads.events()
    );

    // The session is not stuck: the next sign-in works.
    let next = fixture.provider.script(Ok(work()), false);
    fixture.state.dispatch(Action::ReconnectGoogle);
    fixture.poll();
    next.wait_started();
    fixture.wait_for("a later sign-in", |state, _| {
        state.account(WORK_ACCOUNT).is_some()
    });
}

#[test]
fn a_failed_sign_in_adds_nothing_and_leaves_a_session_that_can_try_again() {
    for (label, error) in [
        ("accounts-network", Error::Network),
        ("accounts-configuration", Error::Configuration),
        ("accounts-denied", Error::Denied),
    ] {
        let mut fixture = Fixture::disconnected(label);
        let attempt = fixture.provider.script(Err(error), true);
        fixture.state.dispatch(Action::ReconnectGoogle);
        fixture.poll();
        attempt.wait_started();
        assert!(
            fixture.state.warnings.connecting,
            "{error:?}: a sign-in in flight is visible: {:?}",
            fixture.state.warnings
        );

        attempt.release();
        fixture.wait_for("the failure to settle", |state, _| {
            !state.warnings.connecting && state.warnings.status.is_some()
        });
        assert!(
            fixture.state.accounts.is_empty(),
            "{error:?} added an account: {:?}",
            fixture.state.accounts
        );
        assert!(
            fixture.state.calendars.is_empty(),
            "{error:?} discovered a calendar: {:?}",
            fixture.state.calendars
        );
        assert!(
            fixture.state.events.is_empty(),
            "{error:?} published a meeting"
        );
        assert_eq!(
            fixture.provider.fetches(),
            0,
            "{error:?} started a calendar read: {:?}",
            fixture.provider.reads.events()
        );
        assert_ne!(
            fixture.state.health.title, "Protection is healthy",
            "{error:?} reads as healthy: {:?}",
            fixture.state.health
        );

        let next = fixture.provider.script(Ok(work()), false);
        fixture.state.dispatch(Action::ReconnectGoogle);
        fixture.poll();
        next.wait_started();
        fixture.wait_for("a later sign-in", |state, _| {
            state.account(WORK_ACCOUNT).is_some()
        });
    }
}

#[test]
fn a_reconnect_bound_to_one_account_never_adopts_another() {
    let mut fixture = Fixture::recovered("accounts-mismatch", vec![work()]);
    fixture.wait_for("the default calendar's meeting", |state, _| {
        state.event(&work_meeting()).is_some()
    });
    let accounts = fixture.state.accounts.clone();
    let calendars = fixture.state.calendars.clone();

    // The provider reports the mismatch its contract names.
    let attempt = fixture.provider.script(Err(Error::AccountMismatch), false);
    fixture
        .state
        .dispatch(Action::ReconnectAccount(WORK_ACCOUNT.to_string()));
    fixture.poll();
    attempt.wait_started();
    fixture.wait_for("the mismatch to settle", |state, _| {
        !state.warnings.connecting && state.warnings.status.is_some()
    });
    assert_eq!(
        fixture.state.accounts, accounts,
        "a refused reconnect changed the inventory"
    );
    assert_eq!(fixture.state.calendars, calendars);

    // A provider that answers with another identity must not corrupt the inventory either.
    let attempt = fixture.provider.script(Ok(other()), false);
    fixture
        .state
        .dispatch(Action::ReconnectAccount(WORK_ACCOUNT.to_string()));
    fixture.poll();
    attempt.wait_started();
    let _ = fixture.woken.recv_timeout(Duration::from_secs(2));
    fixture.poll();
    assert!(
        fixture.state.account(OTHER_ACCOUNT).is_none(),
        "a reconnect adopted the account it was not for: {:?}",
        fixture.state.accounts
    );
    assert_eq!(
        fixture.state.accounts, accounts,
        "a mismatched identity replaced the account"
    );
    assert_eq!(
        fixture.state.calendars, calendars,
        "a mismatched identity replaced the calendars"
    );
    assert_eq!(
        fixture.provider.connects(),
        vec![
            Some(WORK_ACCOUNT.to_string()),
            Some(WORK_ACCOUNT.to_string())
        ],
        "both attempts are bound to the account they reconnect"
    );
    assert!(!fixture.state.warnings.connecting);
}

#[test]
fn a_late_result_from_a_cancelled_attempt_cannot_displace_a_later_sign_in() {
    let mut fixture = Fixture::disconnected("accounts-late");
    let first = fixture.provider.script(Err(Error::Cancelled), true);
    fixture.state.dispatch(Action::ReconnectGoogle);
    fixture.poll();
    first.wait_started();

    fixture.state.dispatch(Action::CancelConnect);
    fixture.poll();

    let second = fixture.provider.script(Ok(other()), false);
    fixture.state.dispatch(Action::ReconnectGoogle);
    fixture.poll();

    // The abandoned attempt answers. Whether the new attempt runs beside it or is queued
    // behind it, only the new one may be adopted.
    first.release();
    second.wait_started();
    fixture.wait_for("the later sign-in", |state, _| {
        state.account(OTHER_ACCOUNT).is_some()
    });
    let _ = fixture.woken.recv_timeout(Duration::from_secs(2));
    fixture.poll();

    assert!(
        fixture.state.account(WORK_ACCOUNT).is_none(),
        "the cancelled attempt's account was adopted: {:?}",
        fixture.state.accounts
    );
    assert_eq!(
        fixture.state.accounts.len(),
        1,
        "a late result added an account: {:?}",
        fixture.state.accounts
    );
    assert!(
        !fixture.provider.fetched_for(WORK_ACCOUNT),
        "a cancelled attempt's account reached the calendar: {:?}",
        fixture.provider.reads.events()
    );
    assert!(
        !fixture.state.warnings.connecting,
        "the settled session still claims a sign-in is in flight"
    );
}

// ---------------------------------------------------------------------------------------------
// Removal
// ---------------------------------------------------------------------------------------------

#[test]
fn add_account_keeps_the_first_inventory_and_uses_unbound_sign_in() {
    let mut f = Fixture::recovered("add-second", vec![work()]);
    f.wait_for("first meeting", |s, _| s.event(&work_meeting()).is_some());
    let _attempt = f.provider.script(Ok(other()), false);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    f.wait_for("second account", |s, _| s.account(OTHER_ACCOUNT).is_some());
    assert_eq!(f.provider.connects(), vec![None]);
    assert!(f.state.account(WORK_ACCOUNT).is_some());
    assert!(f.state.event(&work_meeting()).is_some());
}

#[test]
fn removal_forgets_a_mute_across_restart_and_reconnect() {
    let mut f = Fixture::recovered("remove-muted", vec![work()]);
    f.wait_for("meeting", |s, _| s.event(&work_meeting()).is_some());
    let event = f.state.event(&work_meeting()).unwrap().clone();
    f.state.engine.mute(&event);
    f.store().save(&f.state).unwrap();
    assert!(
        std::fs::read_to_string(f.store().reminders_path())
            .unwrap()
            .contains(WORK_ACCOUNT)
    );
    f.state.dispatch(Action::RemoveAccount(WORK_ACCOUNT.into()));
    f.state.dispatch(Action::ConfirmRemoveAccount);
    f.poll();
    f.wait_for("removed", |s, _| s.accounts.is_empty());
    assert!(
        !std::fs::read_to_string(f.store().reminders_path())
            .unwrap()
            .contains(WORK_ACCOUNT)
    );
    f.session = Session::with_services(services_over(f.store(), Recorder::default()));
    f.state = f.session.initial();
    assert!(f.state.accounts.is_empty());
    let (wake, receiver) = mpsc::channel();
    f.woken = receiver;
    f.session.set_sync_wake(Arc::new(move || {
        let _ = wake.send(());
    }));
    let provider = Arc::new(f.provider.clone());
    f.session.attach_sync(sync::Runtime::from_provider(
        provider.clone(),
        SyncCache::default(),
        f.store().cache_path(),
    ));
    f.session
        .attach_accounts(accounts::Runtime::new(provider, Arc::new(|_| true)));
    let _attempt = f.provider.script(Ok(work()), false);
    f.state.dispatch(Action::AddAccount);
    f.poll();
    f.wait_for("reconnected", |s, _| s.event(&work_meeting()).is_some());
    assert!(
        !serde_json::to_string(f.state.engine.scheduler())
            .unwrap()
            .contains(WORK_ACCOUNT)
    );
}

#[test]
fn removing_an_account_clears_its_calendars_meetings_cache_and_settings() {
    let mut fixture = Fixture::recovered("accounts-remove", vec![work()]);
    fixture.wait_for("the default calendar's meeting", |state, _| {
        state.event(&work_meeting()).is_some()
    });
    let cache = fixture.store().cache_path();
    assert!(
        std::fs::read_to_string(&cache)
            .expect("the fetch is cached")
            .contains(WORK_ACCOUNT),
        "the cache holds the account before removal"
    );

    // A nickname and an alias belong to the account and its calendar.
    fixture
        .state
        .dispatch(Action::BeginAccountNickname(WORK_ACCOUNT.to_string()));
    fixture
        .state
        .dispatch(Action::CommitNickname("Work".to_string()));
    fixture
        .state
        .dispatch(Action::BeginCalendarAlias(DEFAULT_CALENDAR.to_string()));
    fixture
        .state
        .dispatch(Action::CommitCalendarAlias("Deep work".to_string()));
    fixture.poll();
    assert_eq!(
        fixture.state.settings.account_nickname(WORK_ACCOUNT),
        Some("Work")
    );

    fixture
        .state
        .dispatch(Action::RemoveAccount(WORK_ACCOUNT.to_string()));
    fixture.state.dispatch(Action::ConfirmRemoveAccount);
    fixture.poll();
    fixture.wait_for("the removal", |state, _| {
        state.account(WORK_ACCOUNT).is_none()
    });

    assert_eq!(
        fixture.provider.removed(),
        vec![WORK_ACCOUNT.to_string()],
        "the provider is asked before anything local is dropped: {:?}",
        fixture.provider.calls.events()
    );
    assert!(
        fixture.state.calendars.is_empty(),
        "a removed account keeps a calendar: {:?}",
        fixture.state.calendars
    );
    assert!(
        fixture.state.events.is_empty(),
        "a removed account keeps a meeting: {:?}",
        fixture.state.events
    );
    assert_eq!(
        fixture.state.health.title, "Calendar not connected",
        "the removed account still counts as protection"
    );
    assert!(
        !fixture
            .state
            .settings
            .account_nicknames
            .iter()
            .any(|(id, _)| id == WORK_ACCOUNT),
        "a removed account keeps its nickname: {:?}",
        fixture.state.settings.account_nicknames
    );
    assert!(
        !fixture
            .state
            .settings
            .calendar_aliases
            .iter()
            .any(|(id, _)| id == DEFAULT_CALENDAR),
        "a removed calendar keeps its alias: {:?}",
        fixture.state.settings.calendar_aliases
    );

    // The cache is trimmed by the same turn that publishes the removal, so a restart cannot
    // bring the account's meetings back.
    let cache_text = std::fs::read_to_string(&cache).expect("the cache is still there");
    assert!(
        !cache_text.contains(WORK_ACCOUNT),
        "the removed account's cache record survived: {cache_text}"
    );

    let mut restarted = Session::with_services(services_over(fixture.store(), Recorder::default()));
    let state = restarted.initial();
    assert!(
        state.accounts.is_empty(),
        "a restart resurrects the removed account: {:?}",
        state.accounts
    );
    assert!(
        state.calendars.is_empty(),
        "a restart resurrects its calendars: {:?}",
        state.calendars
    );
    assert!(
        state.events.is_empty(),
        "a restart resurrects its meetings: {:?}",
        state.events
    );
}

#[test]
fn a_refused_removal_keeps_the_account_its_meetings_and_its_cache() {
    let mut fixture = Fixture::recovered("accounts-remove-refused", vec![work()]);
    fixture.wait_for("the default calendar's meeting", |state, _| {
        state.event(&work_meeting()).is_some()
    });
    let accounts = fixture.state.accounts.clone();
    let calendars = fixture.state.calendars.clone();
    let cache = fixture.store().cache_path();

    fixture.provider.refuse_removal(Error::Storage);
    fixture
        .state
        .dispatch(Action::RemoveAccount(WORK_ACCOUNT.to_string()));
    fixture.state.dispatch(Action::ConfirmRemoveAccount);
    fixture.poll();
    let _ = fixture.woken.recv_timeout(Duration::from_secs(2));
    fixture.poll();
    fixture.poll();

    assert_eq!(
        fixture.provider.removed(),
        vec![WORK_ACCOUNT.to_string()],
        "the provider is asked: {:?}",
        fixture.provider.calls.events()
    );
    assert_eq!(
        fixture.state.accounts, accounts,
        "a refused removal destroyed the account"
    );
    assert_eq!(
        fixture.state.calendars, calendars,
        "a refused removal destroyed the calendars"
    );
    assert!(
        fixture.state.event(&work_meeting()).is_some(),
        "a refused removal destroyed the saved meeting: {:?}",
        fixture.state.events
    );
    assert!(
        fixture.state.warnings.status.is_some(),
        "the refusal is invisible: {:?}",
        fixture.state.warnings
    );
    assert!(
        std::fs::read_to_string(&cache)
            .expect("the cache is still there")
            .contains(WORK_ACCOUNT),
        "a refused removal trimmed the cache"
    );
    assert!(
        fixture.state.pending_removal.is_none(),
        "the confirmation stays open after its answer: {:?}",
        fixture.state.pending_removal
    );
}

// ---------------------------------------------------------------------------------------------
// Two accounts: removal and join routing
//
// The survivor of a removal keeps its meetings, its alerts and its join routing, even though its
// calendar ids were shared while both accounts were connected. The removed account's reminder,
// banner, calendars, cache and links go with it.
// ---------------------------------------------------------------------------------------------

/// The id prefix a posted reminder banner carries.
fn banner(id: &str) -> String {
    format!("{NOTIFICATION_PREFIX}{id}")
}

#[test]
fn removing_one_of_two_accounts_keeps_the_survivors_alert_and_join() {
    let mut f = shared_catalogue("two-accounts-remove", vec![work(), other()], true);
    f.wait_for("both meetings", |state, _| {
        state.event(&work_meeting()).is_some() && state.event(&other_meeting()).is_some()
    });
    f.wait_for("both catalogues", |state, _| state.calendars.len() == 4);

    // Quiet mode: the banners are the channel, and a clicked reminder stays selected.
    f.state.presentation_mode = true;
    f.poll();
    for id in [work_meeting(), other_meeting()] {
        assert!(
            f.notifications.contains(&format!("post {}", banner(&id))),
            "each due meeting is delivered as a banner: {:?}",
            f.notifications.events()
        );
    }
    f.state.notification.request = Some(banner(&work_meeting()));
    f.poll();
    assert_eq!(f.state.surface, Surface::Alert);
    assert_eq!(
        f.state
            .alert
            .selected_reminder()
            .map(|r| r.event.account_id.as_str()),
        Some(WORK_ACCOUNT),
        "the reminder that was clicked is selected"
    );

    let marks = f.notifications.events().len();
    f.state
        .dispatch(Action::RemoveAccount(WORK_ACCOUNT.to_string()));
    f.state.dispatch(Action::ConfirmRemoveAccount);
    f.poll();
    f.wait_for("the removal", |state, _| {
        state.account(WORK_ACCOUNT).is_none()
    });
    f.poll();

    assert_eq!(
        f.provider.removed(),
        vec![WORK_ACCOUNT.to_string()],
        "only the confirmed account is asked for: {:?}",
        f.provider.calls.events()
    );
    assert!(
        f.state.account(OTHER_ACCOUNT).is_some(),
        "the other account survives: {:?}",
        f.state.accounts
    );
    assert!(
        f.state.event(&work_meeting()).is_none(),
        "the removed account keeps a meeting: {:?}",
        f.state.events
    );
    assert!(
        f.state.event(&other_meeting()).is_some(),
        "the survivor lost its meeting: {:?}",
        f.state.events
    );
    assert_eq!(
        f.state.calendars.len(),
        2,
        "only the survivor's calendars remain: {:?}",
        f.state.calendars
    );
    assert_eq!(
        f.state
            .calendar_selector(calendar_of(&f.state, OTHER_ACCOUNT, DEFAULT_CALENDAR)),
        format!("{OTHER_ACCOUNT}::{DEFAULT_CALENDAR}"),
        "a control still names the account, even once the raw id is unique again"
    );
    assert_eq!(
        f.state
            .calendar_by_selector(DEFAULT_CALENDAR)
            .map(|calendar| calendar.account_id.as_str()),
        Some(OTHER_ACCOUNT),
        "a legacy raw id resolves while exactly one account reports it"
    );
    assert_eq!(
        f.state
            .alerting()
            .iter()
            .map(|event| event.id.clone())
            .collect::<Vec<_>>(),
        vec![other_meeting()],
        "the alert list names only the survivor's meeting"
    );
    assert_eq!(
        f.state.surface,
        Surface::Agenda,
        "the quiet channel hides the window itself; it dismissed nothing: {:?}",
        f.state.alert
    );
    assert_eq!(
        f.state
            .alert
            .selected_reminder()
            .map(|r| r.event.account_id.as_str()),
        Some(OTHER_ACCOUNT),
        "the selection moves off the removed reminder, not onto a stale one"
    );
    assert!(
        f.state.notification.selected.is_none(),
        "a banner selection for the removed account is dropped: {:?}",
        f.state.notification
    );
    let after_removal = f.notifications.events()[marks..].to_vec();
    assert!(
        !after_removal
            .iter()
            .any(|line| line.contains(&work_meeting())),
        "the removed account is delivered or kept after its removal: {after_removal:?}"
    );
    assert!(
        after_removal
            .iter()
            .any(|line| line.starts_with("post ") && line.contains(&other_meeting())),
        "the survivor is delivered again: {after_removal:?}"
    );

    // Leaving the quiet mode presents the survivor's meeting, never the removed one.
    f.state.dispatch(Action::TogglePresentation(false));
    f.poll();
    assert_eq!(
        f.state.surface,
        Surface::Alert,
        "the survivor's alert is presented"
    );
    assert_eq!(
        f.state
            .alert
            .selected_reminder()
            .map(|r| r.event.account_id.as_str()),
        Some(OTHER_ACCOUNT)
    );

    // The survivor still joins through the app's browser capability.
    f.state.dispatch(Action::Join);
    f.poll();
    assert!(
        f.browser
            .contains(&format!("open {}", join_link(OTHER_ACCOUNT))),
        "the survivor's own link is opened: {:?}",
        f.browser.events()
    );
    let strip = f
        .state
        .fallbacks
        .last()
        .map(|alert| alert.state.clone())
        .unwrap_or_else(|| {
            panic!(
                "the join is reported: browser={:?} warnings={:?} due={:?}",
                f.browser.events(),
                f.state.warnings,
                f.state
                    .due()
                    .iter()
                    .map(|e| e.id.clone())
                    .collect::<Vec<_>>(),
            )
        });
    assert_eq!(strip.event_id.as_deref(), Some(other_meeting().as_str()));
    assert!(strip.error.is_none(), "strip: {strip:?}");

    let cache = SyncCache::load(&f.store().cache_path()).unwrap_or_default();
    assert!(
        cache.get(WORK_ACCOUNT).is_none(),
        "the removed account's cache record survived"
    );
    assert!(
        cache.get(OTHER_ACCOUNT).is_some(),
        "the survivor's cache record was trimmed"
    );

    let mut restored = State::default();
    f.store()
        .load(&mut restored)
        .expect("the removal is persisted");
    assert_eq!(
        restored
            .accounts
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        vec![OTHER_ACCOUNT],
        "a restart resurrects the removed account: {:?}",
        restored.accounts
    );
    assert_eq!(
        restored.calendars.len(),
        2,
        "a restart resurrects the removed calendars: {:?}",
        restored.calendars
    );
}

#[test]
fn a_join_routes_each_accounts_own_link_through_the_selected_profile() {
    let launches = Recorder::default();
    let mut f = Fixture::wired(
        "two-accounts-join",
        vec![work(), other()],
        true,
        Wiring {
            transport: Some(Box::new(SharedCatalogue::new(Recorder::default()))),
            browser: Some(Box::new(ProfileBrowser {
                recorder: launches.clone(),
            })),
            reads: Recorder::default(),
        },
    );
    f.wait_for("both meetings", |state, _| {
        state.event(&work_meeting()).is_some() && state.event(&other_meeting()).is_some()
    });
    f.wait_for("both catalogues", |state, _| state.calendars.len() == 4);

    f.state.dispatch(Action::SetBrowser(BrowserKind::Chrome));
    f.state
        .dispatch(Action::SetBrowserProfile(Some("Default".to_string())));
    f.poll();

    f.state
        .dispatch(Action::SelectAlert(alert_index(&f.state, &work_meeting())));
    f.state.dispatch(Action::Join);
    f.poll();

    let first = launches.events();
    assert!(
        first.contains(&format!(
            "spawn /synthetic/Google Chrome --profile-directory=Default {}",
            join_link(WORK_ACCOUNT)
        )),
        "the first account's link opens in the selected profile: {first:?}"
    );
    assert!(
        !first
            .iter()
            .any(|line| line.contains(join_link(OTHER_ACCOUNT))),
        "the other account's link was opened by mistake: {first:?}"
    );
    let strip = f
        .state
        .fallbacks
        .last()
        .map(|alert| alert.state.clone())
        .unwrap_or_else(|| {
            panic!(
                "the join is reported: launches={:?} warnings={:?} due={:?} alerting={:?} effects={:?}",
                launches.events(),
                f.state.warnings,
                f.state.due().iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
                f.state.alerting().iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
                f.state.effects,
            )
        });
    assert_eq!(strip.event_id.as_deref(), Some(work_meeting().as_str()));
    assert_eq!(strip.opened_in, "Google Chrome (Default)");
    assert!(
        strip.error.is_none() && strip.warning.is_none(),
        "{strip:?}"
    );
    assert!(
        !f.state.due().iter().any(|e| e.id == work_meeting()),
        "the joined occurrence is acknowledged"
    );

    let index = alert_index(&f.state, &other_meeting());
    f.state.dispatch(Action::SelectAlert(index));
    f.state.dispatch(Action::Join);
    f.poll();

    let launches = launches.events();
    assert!(
        launches.contains(&format!(
            "spawn /synthetic/Google Chrome --profile-directory=Default {}",
            join_link(OTHER_ACCOUNT)
        )),
        "the survivor's link opens in the same profile: {launches:?}"
    );
    assert_eq!(
        launches
            .iter()
            .filter(|line| line.contains("--profile-directory=Default"))
            .count(),
        2,
        "each join is one profile launch: {launches:?}"
    );
    assert!(
        f.state.due().is_empty(),
        "both joined occurrences are acknowledged: {:?}",
        f.state.due()
    );
}
