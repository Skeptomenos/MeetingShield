//! Synthetic end-to-end tests for the multiclient production path (DEV-437).
//!
//! Every test drives the real [`Session`]: the real `State`, the real account and calendar
//! runtimes, the real combined client runtime and the real storage code at a throwaway root.
//! Only the outside world is replaced, by a synthetic per-client `google::Provider`, a
//! synthetic calendar transport and a recording opener. The refresh regression runs Google
//! with an injected store and wire. No test opens a browser, reads Keychain or reaches a network.
//!
//! # The contract these tests pin
//!
//! Each test installs one client factory before `Session::initial`.
//!
//! * A saved inventory of two clients with two explicitly bound accounts each is restored,
//!   recovered per client and published as one merged inventory. Recovery for one client
//!   neither reads nor replaces another client's rows.
//! * `legacy` is `true` for the original unscoped store owner only
//!   (`settings.legacy_google_client`), so the old credential namespace stays exclusive.
//! * Each client fetches through its own runtime and transport. No client's transport is ever
//!   asked for an account bound to another client.
//! * One client's failed recovery, held sign-in or held transport never blocks a peer's
//!   progress, and the failure is reported on that client's row only.
//! * A reconnect names one client, one instance and the expected account. A wrong instance, a
//!   removed client or a replaced client is inert: no provider call, no effect, no change.
//! * Cancelling one client's sign-in leaves every other client's attempt in flight and adds
//!   nothing to the cancelled client.
//! * A confirmed account removal and a confirmed empty-client removal change exactly one
//!   binding, are durable across a restart, and leave no account, event or cache row of the
//!   removed client behind.
//!
//! # Status
//!
//! Red-first: this file was written from the published contract before the runtime existed.
//! It pins observable behaviour only — the runtimes may serialize, coalesce, hold and cancel
//! as they like, as long as what reaches [`State`], the store and the cache is what is
//! asserted here. Nothing here reaches a live service.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use chrono::Duration as Chrono;
use shield_engine::sync::{
    Account as EngineAccount, Failure as SyncFailure, Request, SyncCache, Transport,
};

use crate::google::{Cancel, ClientOwners, ClientSecrets, Config, Error, Provider};
use crate::production::{Session, accounts, sync};
use crate::state::{Account, Action, Calendar, State};

use super::{Recorder, TempRoot, poll_after, published_id, seed_fetch, services_over};

/// The two synthetic desktop clients. Public ids only; no secret is involved.
const CLIENT_A: &str = "synthetic-studio-client";
const CLIENT_B: &str = "synthetic-club-client";

/// Two accounts per client, in the shape a Google primary address takes.
const STUDIO: &str = "studio@example.com";
const STUDIO_TWO: &str = "studio-two@example.com";
const CLUB: &str = "club@example.com";
const CLUB_TWO: &str = "club-two@example.com";

/// The calendar id and provider event id every account reports.
///
/// Two identities reporting the same calendar and event ids is the case where only the
/// account may disambiguate an occurrence.
const PRIMARY: &str = "primary";
const SHARED_EVENT: &str = "shared-one";

const EVERY_ACCOUNT: [&str; 4] = [STUDIO, STUDIO_TWO, CLUB, CLUB_TWO];

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------
// The saved fixture
// ---------------------------------------------------------------------------------------------

/// The store fixture: two clients, two bound accounts each, saved through the real format.
fn saved_state() -> State {
    let mut state = crate::demo::state();
    state.accounts = vec![
        account(STUDIO, "Studio"),
        account(STUDIO_TWO, "Studio Zwei"),
        account(CLUB, "Verein"),
        account(CLUB_TWO, "Verein Zwei"),
    ];
    state.calendars = state
        .accounts
        .iter()
        .map(|account| primary_calendar(&state, &account.id))
        .collect();
    state.events.clear();
    state.alert = Default::default();
    state.fallbacks.clear();
    state.effects.clear();
    state.seed_google_clients_for_test(
        &[CLIENT_A, CLIENT_B],
        &[
            (STUDIO, CLIENT_A),
            (STUDIO_TWO, CLIENT_A),
            (CLUB, CLIENT_B),
            (CLUB_TWO, CLIENT_B),
        ],
    );
    state.refresh();
    state
}

fn account(id: &str, display_name: &str) -> Account {
    Account {
        id: id.to_string(),
        display_name: display_name.to_string(),
        email: id.to_string(),
        enabled: true,
    }
}

fn primary_calendar(state: &State, account: &str) -> Calendar {
    let mut calendar = state.calendars[0].clone();
    calendar.id = PRIMARY.to_string();
    calendar.account_id = account.to_string();
    calendar.display_name = "Primary".to_string();
    calendar.primary = true;
    calendar.selected = true;
    calendar.alert_enabled = true;
    calendar.lead_override = None;
    calendar
}

/// The client row for `id`, or a failure that prints the rows actually present.
fn row(state: &State, id: &str) -> crate::state::GoogleClient {
    state
        .google_clients()
        .into_iter()
        .find(|client| client.id == id)
        .unwrap_or_else(|| panic!("the client {id} is published: {:?}", state.google_clients()))
}

/// How many occurrences `account` currently has.
fn occurrences(state: &State, account: &str) -> usize {
    state
        .events
        .iter()
        .filter(|event| event.account_id == account)
        .count()
}

/// The published occurrence key of the shared synthetic meeting for `account`.
fn shared(account: &str) -> String {
    published_id(account, PRIMARY, SHARED_EVENT)
}

// ---------------------------------------------------------------------------------------------
// The synthetic client runtimes
// ---------------------------------------------------------------------------------------------

/// One scripted sign-in, released by the test when it is ready.
struct Plan {
    started: Sender<()>,
    release: Option<Receiver<()>>,
    outcome: Result<EngineAccount, Error>,
}

/// A sign-in the test started and can hold, release and observe.
struct Attempt {
    started: Receiver<()>,
    release: Option<Sender<()>>,
}

impl Attempt {
    /// Blocks until the provider is called, so releasing never races the start.
    fn wait_started(&self) {
        self.started
            .recv_timeout(Duration::from_secs(5))
            .expect("the synthetic provider was asked to connect");
    }

    /// Lets a held attempt finish. A dropped handle unblocks it with `Cancelled`.
    fn release(&self) {
        if let Some(release) = &self.release {
            let _ = release.send(());
        }
    }
}

/// A held calendar transport: the worker announces it arrived and waits for the release.
struct Held {
    entered: Sender<()>,
    release: Receiver<()>,
}

/// One client's provider, transport and scripted behaviour.
///
/// Cloned into the runtime the factory returns; every clone shares the inventory, the plans
/// and the records, exactly as one client's token store outlives a session restart.
#[derive(Clone, Default)]
struct FakeClient {
    id: String,
    inventory: Arc<StdMutex<Vec<EngineAccount>>>,
    recovery_errors: Arc<StdMutex<VecDeque<Error>>>,
    /// While true, every inventory read fails with the queued error.
    recovery_refused: Arc<StdMutex<bool>>,
    /// Accounts whose refresh the transport reports as needing a fresh sign-in.
    reconnect: Arc<StdMutex<Vec<String>>>,
    /// Failed reads served before a transport answers again, one per events request.
    read_failures: Arc<StdMutex<VecDeque<SyncFailure>>>,
    /// While true, every events read fails like a lapsed authorization.
    read_refused: Arc<StdMutex<bool>>,
    /// While true, every successful events read answers with a new payload.
    changing_payload: Arc<StdMutex<bool>>,
    /// How many successful events pages this client served.
    payload_seq: Arc<StdMutex<usize>>,
    /// How many events pages were actually answered, refused ones excluded.
    served: Arc<StdMutex<usize>>,
    plans: Arc<StdMutex<VecDeque<Plan>>>,
    connects: Arc<StdMutex<Vec<Option<String>>>>,
    removals: Arc<StdMutex<Vec<String>>>,
    calls: Recorder,
    /// The session-wide read log, shared so cross-client routing is visible in one place.
    shared: Recorder,
    opened: Recorder,
    hold: Arc<StdMutex<Option<Held>>>,
}

impl FakeClient {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            ..Self::default()
        }
    }

    fn with_inventory(self, accounts: &[(&str, &str)]) -> Self {
        *lock(&self.inventory) = accounts
            .iter()
            .map(|(id, display_name)| EngineAccount {
                id: (*id).to_string(),
                display_name: (*display_name).to_string(),
            })
            .collect();
        self
    }

    /// Every inventory read fails until [`FakeClient::allow_recovery`] is called.
    fn fail_recovery(&self, error: Error) {
        *lock(&self.recovery_errors) = VecDeque::from([error]);
        *lock(&self.recovery_refused) = true;
    }

    /// Lets the next inventory read answer again, like a repaired local store.
    fn allow_recovery(&self) {
        *lock(&self.recovery_refused) = false;
        lock(&self.recovery_errors).clear();
    }

    /// The transport will report these accounts as needing a fresh sign-in.
    fn require_reconnect(&self, accounts: &[&str]) {
        *lock(&self.reconnect) = accounts.iter().map(|id| (*id).to_string()).collect();
    }

    /// Every events read fails with a lapsed authorization until [`FakeClient::allow_reads`].
    fn refuse_reads(&self) {
        *lock(&self.read_refused) = true;
    }

    /// Serve a new payload on every successful events read, so a second fetch is visible.
    fn change_payload(&self) {
        *lock(&self.changing_payload) = true;
    }

    /// Scripts one sign-in. `hold` keeps it in flight until [`Attempt::release`].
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

    /// Holds the next events read until the returned release is sent.
    fn hold_transport(&self) -> (Receiver<()>, Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *lock(&self.hold) = Some(Held {
            entered: entered_tx,
            release: release_rx,
        });
        (entered_rx, release_tx)
    }

    /// The account ids this client's sign-ins asked for, `None` for a new account.
    fn connects(&self) -> Vec<Option<String>> {
        lock(&self.connects).clone()
    }

    /// The account ids this client's provider was asked to drop.
    fn removals(&self) -> Vec<String> {
        lock(&self.removals).clone()
    }

    /// Whether the local inventory was read.
    fn asked_accounts(&self) -> bool {
        self.calls.contains("accounts")
    }

    /// How many inventory reads this client's provider was asked for.
    ///
    /// A candidate provider that was built but never adopted never reaches here, so the count
    /// proves whether a refused client ever started working.
    fn inventory_reads(&self) -> usize {
        self.calls
            .events()
            .iter()
            .filter(|line| line.as_str() == "accounts")
            .count()
    }

    /// A transport for this client, bound to the accounts it owns.
    fn transport(&self) -> ClientTransport {
        ClientTransport {
            client: self.id.clone(),
            owned: Arc::clone(&self.inventory),
            reads: self.shared.clone(),
            hold: Arc::clone(&self.hold),
            failures: Arc::clone(&self.read_failures),
            read_refused: Arc::clone(&self.read_refused),
            changing_payload: Arc::clone(&self.changing_payload),
            payload_seq: Arc::clone(&self.payload_seq),
            served: Arc::clone(&self.served),
        }
    }

    /// How many events pages this client answered, refusals excluded.
    fn served(&self) -> usize {
        *lock(&self.served)
    }
}

impl Provider for FakeClient {
    fn accounts(&self) -> Result<Vec<EngineAccount>, Error> {
        self.calls.record("accounts");
        if *lock(&self.recovery_refused) {
            return Err(lock(&self.recovery_errors)
                .front()
                .copied()
                .unwrap_or(Error::Storage));
        }
        if let Some(error) = lock(&self.recovery_errors).pop_front() {
            return Err(error);
        }
        Ok(lock(&self.inventory).clone())
    }

    fn connect(
        &self,
        expected: Option<&str>,
        cancel: &Cancel,
        open: &mut dyn FnMut(&str) -> bool,
    ) -> Result<EngineAccount, Error> {
        self.calls
            .record(format!("connect {}", expected.unwrap_or("<new account>")));
        lock(&self.connects).push(expected.map(str::to_string));
        let Some(plan) = lock(&self.plans).pop_front() else {
            // Never panic on the worker thread: an unscripted call fails visibly.
            self.calls.record("connect unscripted");
            return Err(Error::Busy);
        };
        let _ = plan.started.send(());
        // The real flow opens the browser first and then waits for the callback.
        if !open("https://accounts.example.invalid/o/oauth2/auth?synthetic=1") {
            return Err(Error::Browser);
        }
        if let Some(release) = plan.release {
            // Stay in flight until released, but stop as soon as this client's attempt is
            // cancelled. A dropped sender means the attempt is over.
            loop {
                match release.recv_timeout(Duration::from_millis(20)) {
                    Ok(()) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        if cancel.is_cancelled() {
                            return Err(Error::Cancelled);
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => return Err(Error::Cancelled),
                }
            }
        }
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if plan.outcome.is_ok() {
            // The sign-in restored the authorization: the provider now needs no reconnect
            // and the transport may answer again. Nothing else can lift the refusal, so a
            // successful read after this point can only follow a real sign-in.
            *lock(&self.read_refused) = false;
            lock(&self.reconnect).clear();
        }
        if let Ok(account) = &plan.outcome {
            let mut inventory = lock(&self.inventory);
            inventory.retain(|known| known.id != account.id);
            inventory.push(account.clone());
        }
        plan.outcome
    }

    fn remove(&self, account: &str) -> Result<(), Error> {
        self.calls.record(format!("remove {account}"));
        lock(&self.removals).push(account.to_string());
        lock(&self.inventory).retain(|known| known.id != account);
        Ok(())
    }

    fn transport(&self) -> Box<dyn Transport + Send> {
        Box::new(FakeClient::transport(self))
    }

    fn reconnect_required(&self) -> Vec<String> {
        lock(&self.reconnect).clone()
    }
}

/// One client's calendar transport: it answers only the accounts that client owns.
struct ClientTransport {
    client: String,
    owned: Arc<StdMutex<Vec<EngineAccount>>>,
    reads: Recorder,
    hold: Arc<StdMutex<Option<Held>>>,
    failures: Arc<StdMutex<VecDeque<SyncFailure>>>,
    read_refused: Arc<StdMutex<bool>>,
    changing_payload: Arc<StdMutex<bool>>,
    payload_seq: Arc<StdMutex<usize>>,
    served: Arc<StdMutex<usize>>,
}

impl Transport for ClientTransport {
    fn get(&mut self, request: &Request) -> Result<String, SyncFailure> {
        let account = request.account.clone();
        let path = request.url.path().to_string();
        self.reads
            .record(format!("{} {account} {path}", self.client));
        let owned = lock(&self.owned).iter().any(|known| known.id == account);
        if !owned {
            // A fetch for another client's account would use the wrong credentials.
            self.reads
                .record(format!("{} foreign {account}", self.client));
            return Err(SyncFailure::InvalidResponse);
        }
        if path.ends_with("/calendarList") {
            return Ok(catalogue());
        }
        if path.ends_with("/events") {
            if *lock(&self.read_refused) {
                self.reads
                    .record(format!("{} {account} refused", self.client));
                return Err(SyncFailure::Unavailable);
            }
            if let Some(failure) = lock(&self.failures).pop_front() {
                self.reads
                    .record(format!("{} {account} refused", self.client));
                return Err(failure);
            }
            let held = lock(&self.hold).take();
            if let Some(held) = held {
                let _ = held.entered.send(());
                if held.release.recv().is_err() {
                    return Err(SyncFailure::Offline);
                }
            }
            *lock(&self.served) += 1;
            let changing = *lock(&self.changing_payload);
            if !changing {
                return Ok(events_page());
            }
            let mut seq = lock(&self.payload_seq);
            *seq += 1;
            return Ok(events_page_with(*seq));
        }
        Err(SyncFailure::InvalidResponse)
    }
}

/// The catalogue every synthetic account reports: one primary, selected calendar.
fn catalogue() -> String {
    r#"{"items":[{"id":"primary","summary":"Primary","primary":true,"selected":true,"accessRole":"owner"}]}"#
        .to_string()
}

/// One events page carrying the shared provider id for the asking account.
fn events_page() -> String {
    events_page_named(SHARED_EVENT, "Synthetic standup")
}

/// One events page whose provider id and title carry the fetch number.
fn events_page_with(seq: usize) -> String {
    let id = format!("fresh-{seq}");
    let title = format!("Synthetic fresh {seq}");
    events_page_named(&id, &title)
}

fn events_page_named(id: &str, title: &str) -> String {
    let now = chrono::Utc::now();
    let id = serde_json::Value::String(id.to_string());
    let title = serde_json::Value::String(title.to_string());
    format!(
        r#"{{"items":[{{"id":{id},"summary":{title},
            "start":{{"dateTime":"{}"}},"end":{{"dateTime":"{}"}},
            "attendees":[{{"self":true,"responseStatus":"accepted"}}]}}]}}"#,
        (now + Chrono::minutes(10)).to_rfc3339(),
        (now + Chrono::minutes(40)).to_rfc3339(),
    )
}

/// Every synthetic client the session may build, by public id.
#[derive(Clone, Default)]
struct FakeClients {
    clients: Arc<StdMutex<BTreeMap<String, FakeClient>>>,
    /// One line per construction: `build <id> legacy=<bool>`.
    built: Recorder,
    legacy: Arc<StdMutex<BTreeMap<String, bool>>>,
    /// Every calendar read across clients, so a scoping breach is visible in one place.
    reads: Recorder,
    /// Build each client's calendar with its provider, so a lapsed sign-in can be reported.
    wire_provider: Arc<StdMutex<bool>>,
    path: Arc<StdMutex<Option<PathBuf>>>,
    /// What [`Config::has_secret`] said on every build, per client, in build order.
    ///
    /// The value itself is never read: the contract has no accessor for it, so presence is the
    /// only thing a test may observe.
    secret_seen: Arc<StdMutex<BTreeMap<String, Vec<bool>>>>,
}

/// The factory the session carries: the one injection point these tests use.
type Factory = Box<
    dyn Fn(Config, bool, ClientOwners) -> Result<(accounts::Runtime, sync::Runtime), Error> + Send,
>;

impl FakeClients {
    fn set_path(&self, path: PathBuf) {
        *lock(&self.path) = Some(path);
    }

    /// Builds every client's calendar through its provider.
    ///
    /// Only a test that exercises a lapsed sign-in opts in: the provider's answer is what the
    /// calendar runtime reports, exactly as the live adapter does. Every other test keeps the
    /// plain injected transport.
    fn wire_provider(&self) {
        *lock(&self.wire_provider) = true;
    }

    fn register(&self, client: FakeClient) {
        let mut client = client;
        client.shared = self.reads.clone();
        lock(&self.clients).insert(client.id.clone(), client);
    }

    /// The registered client, or a fresh one so an unknown id still behaves like a provider.
    fn client(&self, id: &str) -> FakeClient {
        lock(&self.clients)
            .get(id)
            .cloned()
            .unwrap_or_else(|| FakeClient::new(id))
    }

    /// How many times the runtime built `id`'s runtimes.
    fn builds(&self, id: &str) -> usize {
        self.built
            .events()
            .iter()
            .filter(|line| line.starts_with(&format!("build {id} ")))
            .count()
    }

    /// The `has_secret()` of every configuration `id`'s runtime was built from, in order.
    fn secret_builds(&self, id: &str) -> Vec<bool> {
        lock(&self.secret_seen).get(id).cloned().unwrap_or_default()
    }

    /// The last `has_secret()` this client was built with, or `None` if it never was.
    fn last_secret(&self, id: &str) -> Option<bool> {
        self.secret_builds(id).last().copied()
    }

    /// Whether `id` was built as the exclusive original store owner.
    fn is_legacy(&self, id: &str) -> Option<bool> {
        lock(&self.legacy).get(id).copied()
    }

    /// How many events pages `client`'s transport served, for the "no fresh sync" checks.
    fn event_reads(&self, client: &str) -> usize {
        self.reads
            .events()
            .iter()
            .filter(|line| line.starts_with(&format!("{client} ")) && line.contains("/events"))
            .count()
    }

    /// Every provider call, per client, for the diagnostics of a timed-out wait.
    fn calls(&self) -> Vec<String> {
        lock(&self.clients)
            .iter()
            .flat_map(|(id, client)| {
                client
                    .calls
                    .events()
                    .into_iter()
                    .map(move |line| format!("{id}: {line}"))
            })
            .collect()
    }

    fn factory(&self) -> Factory {
        let me = self.clone();
        Box::new(move |config: Config, legacy: bool, _owners: ClientOwners| {
            let id = config.client_id().to_owned();
            me.built.record(format!("build {id} legacy={legacy}"));
            lock(&me.legacy).insert(id.clone(), legacy);
            lock(&me.secret_seen)
                .entry(id.clone())
                .or_default()
                .push(config.has_secret());
            let path = lock(&me.path).clone().ok_or(Error::Storage)?;
            let client = me.client(&id);
            // The shared cache and its path, exactly as the live factory builds one runtime
            // per client: each sees every snapshot and only its own accounts may fetch.
            let cache = SyncCache::load(&path).unwrap_or_default();
            let calendar = if *lock(&me.wire_provider) {
                // The live shape: the transport comes from the client's provider and its
                // reconnect requirement is refreshed after every fetch.
                let provider: Arc<dyn Provider> = Arc::new(client.clone());
                sync::Runtime::from_provider(provider, cache, path)
            } else {
                sync::Runtime::new(Box::new(client.transport()), cache, path)
            };
            let provider: Arc<dyn Provider> = Arc::new(client.clone());
            let opened = client.opened.clone();
            let runtimes = accounts::Runtime::new(
                provider,
                Arc::new(move |url: &str| {
                    opened.record(url.to_string());
                    true
                }),
            );
            Ok((runtimes, calendar))
        })
    }
}

// ---------------------------------------------------------------------------------------------
// The synthetic secret vault
// ---------------------------------------------------------------------------------------------

/// Markers that stand in for a desktop client secret. They are synthetic strings only: no test
/// reads, writes, compares or prints a production secret.
const SECRET_A: &str = "synthetic-secret-marker-a";
const SECRET_B: &str = "synthetic-secret-marker-b";
const SECRET_A_ROTATED: &str = "synthetic-secret-marker-a-rotated";

/// A vault that keeps one client secret per public id, in memory, where the Keychain would.
///
/// It records every call, can be told to fail a load, a save or a removal, and can check the
/// saved settings file at the moment a secret is removed. `Config` exposes presence only, and
/// no test may hold a raw value, so every assertion here is about whether a secret exists and
/// which client it belongs to.
#[derive(Clone, Default)]
struct FakeVault {
    entries: Arc<StdMutex<BTreeMap<String, Config>>>,
    calls: Recorder,
    failing_loads: Arc<StdMutex<BTreeSet<String>>>,
    failing_saves: Arc<StdMutex<BTreeSet<String>>>,
    failing_deletes: Arc<StdMutex<BTreeSet<String>>>,
    /// The settings store, so a removal can prove the saved list changed first.
    store: Arc<StdMutex<Option<crate::storage::Store>>>,
    /// One entry per removal attempt: the client, and whether the saved list still named it.
    ordering: Arc<StdMutex<Vec<(String, bool)>>>,
}

impl FakeVault {
    /// Stores one client's secret, exactly as an earlier session would have left it.
    fn seed(&self, id: &str, secret: Option<&str>) {
        lock(&self.entries).insert(
            id.to_owned(),
            Config::new(id.to_owned(), secret.map(str::to_owned)),
        );
    }

    /// Whether this id has an entry at all.
    fn holds(&self, id: &str) -> bool {
        lock(&self.entries).contains_key(id)
    }

    /// Whether the stored configuration for this id carries a secret.
    fn has_secret(&self, id: &str) -> Option<bool> {
        lock(&self.entries).get(id).map(Config::has_secret)
    }

    /// Every id the vault holds, in order.
    fn ids(&self) -> Vec<String> {
        lock(&self.entries).keys().cloned().collect()
    }

    /// The load for this id fails with [`Error::Storage`] until [`FakeVault::allow_load`].
    fn fail_load(&self, id: &str) {
        lock(&self.failing_loads).insert(id.to_owned());
    }

    fn allow_load(&self, id: &str) {
        lock(&self.failing_loads).remove(id);
    }

    /// The save for this id fails with [`Error::Storage`] until [`FakeVault::allow_save`].
    fn fail_save(&self, id: &str) {
        lock(&self.failing_saves).insert(id.to_owned());
    }

    fn allow_save(&self, id: &str) {
        lock(&self.failing_saves).remove(id);
    }

    /// Binds the settings store, so an ordering check can read what is on disk.
    fn watch(&self, store: crate::storage::Store) {
        *lock(&self.store) = Some(store);
    }

    /// Every `load <id>` line.
    fn loads(&self) -> Vec<String> {
        self.lines("load ")
    }

    /// Every `save <id> secret=<bool>` line.
    fn saves(&self) -> Vec<String> {
        self.lines("save ")
    }

    /// Every `remove <id>` line.
    fn removes(&self) -> Vec<String> {
        self.lines("remove ")
    }

    fn lines(&self, prefix: &str) -> Vec<String> {
        self.calls
            .events()
            .into_iter()
            .filter(|line| line.starts_with(prefix))
            .collect()
    }

    /// One entry per removal attempt: the client, and whether the saved list still named it.
    fn saved_list_at_removal(&self) -> Vec<(String, bool)> {
        lock(&self.ordering).clone()
    }
}

impl ClientSecrets for FakeVault {
    fn load(&self, id: &str) -> Result<Option<Config>, Error> {
        self.calls.record(format!("load {id}"));
        if lock(&self.failing_loads).contains(id) {
            return Err(Error::Storage);
        }
        Ok(lock(&self.entries).get(id).cloned())
    }

    fn save(&self, config: &Config) -> Result<(), Error> {
        let id = config.client_id().to_owned();
        self.calls
            .record(format!("save {id} secret={}", config.has_secret()));
        if lock(&self.failing_saves).contains(&id) {
            return Err(Error::Storage);
        }
        lock(&self.entries).insert(id, config.clone());
        Ok(())
    }

    fn remove(&self, id: &str) -> Result<(), Error> {
        self.calls.record(format!("remove {id}"));
        if lock(&self.failing_deletes).contains(id) {
            return Err(Error::Storage);
        }
        // The saved list must already be without this client: a crash between the two would
        // otherwise leave a saved client that has no secret to start with.
        if let Some(store) = lock(&self.store).clone() {
            let mut saved = State::default();
            let listed = store.load(&mut saved).map_or(true, |()| {
                saved
                    .settings
                    .google_client_ids
                    .iter()
                    .any(|known| known == id)
            });
            lock(&self.ordering).push((id.to_owned(), listed));
        }
        lock(&self.entries).remove(id);
        Ok(())
    }
}

/// True when a line the person can see names no client and carries no synthetic secret.
///
/// The row's feedback is client-local by contract: it may not leak an id or a secret.
fn safe(text: &str) -> bool {
    ![SECRET_A, SECRET_B, SECRET_A_ROTATED, CLIENT_A, CLIENT_B]
        .iter()
        .any(|marker| text.contains(marker))
}

/// Asserts that no synthetic secret reached anything the state can print.
fn no_secret_in_state(state: &State) {
    let rendered = format!("{state:?}");
    for marker in [SECRET_A, SECRET_B, SECRET_A_ROTATED] {
        assert!(
            !rendered.contains(marker),
            "a client secret reached the state: {marker}"
        );
    }
}

/// The saved client list, read back through the real store.
fn saved_list(f: &Fixture) -> Vec<String> {
    let mut saved = State::default();
    f.root
        .store()
        .load(&mut saved)
        .expect("the saved settings decode");
    saved.settings.google_client_ids
}

// ---------------------------------------------------------------------------------------------
// The fixture
// ---------------------------------------------------------------------------------------------

/// One production session over synthetic clients, a throwaway store and one throwaway cache.
struct Fixture {
    root: TempRoot,
    session: Session,
    state: State,
    fake: FakeClients,
    /// The injected secret vault. `None` is the legacy session that never asks for one.
    vault: Option<FakeVault>,
    /// The wake the runtimes call after queuing a result.
    woken: Receiver<()>,
    browser: Recorder,
    /// Polls advance the clock by a second each; this is the offset for the next poll.
    step: i64,
}

impl Fixture {
    fn start(label: &str) -> Self {
        Self::start_with(label, saved_state(), |_| {})
    }

    /// Starts over `seed`, letting `prepare` script the synthetic clients before launch.
    fn start_with(label: &str, seed: State, prepare: impl FnOnce(&FakeClients)) -> Self {
        Self::start_with_vault(label, seed, None, prepare)
    }

    /// Starts over `seed` with a secret vault the session may read and write.
    fn start_with_vault(
        label: &str,
        seed: State,
        vault: Option<FakeVault>,
        prepare: impl FnOnce(&FakeClients),
    ) -> Self {
        let root = TempRoot::new(label);
        let store = root.store();
        store
            .save(&seed)
            .expect("the synthetic settings are written");
        seed_fetch(&store, &seed);
        if let Some(vault) = &vault {
            // The vault checks the saved list when a secret is removed, so it needs the store.
            vault.watch(store.clone());
        }

        let fake = FakeClients::default();
        fake.set_path(store.cache_path());
        fake.register(
            FakeClient::new(CLIENT_A)
                .with_inventory(&[(STUDIO, "Studio"), (STUDIO_TWO, "Studio Zwei")]),
        );
        fake.register(
            FakeClient::new(CLIENT_B)
                .with_inventory(&[(CLUB, "Verein"), (CLUB_TWO, "Verein Zwei")]),
        );
        prepare(&fake);

        let browser = Recorder::default();
        let (session, state, woken) = launch(store, &fake, browser.clone(), vault.as_ref());
        Self {
            root,
            session,
            state,
            fake,
            vault,
            woken,
            browser,
            step: 0,
        }
    }

    /// The injected vault, or a failure for a test that forgot to install one.
    fn vault(&self) -> &FakeVault {
        self.vault
            .as_ref()
            .expect("this fixture installed a secret vault")
    }

    /// Quits and relaunches over the same store, cache and synthetic providers.
    ///
    /// The vault survives the relaunch, exactly as the Keychain does: that is the whole
    /// question a restart test asks.
    fn restart(&mut self) {
        let (session, state, woken) = launch(
            self.root.store(),
            &self.fake,
            self.browser.clone(),
            self.vault.as_ref(),
        );
        self.session = session;
        self.state = state;
        self.woken = woken;
        self.step = 0;
    }

    /// One turn of the real runtime, one second later than the last.
    fn poll(&mut self) -> bool {
        self.step += 1;
        poll_after(&mut self.session, &mut self.state, self.step)
    }

    /// Polls on every wake until `done` holds, and fails with the state after five seconds.
    ///
    /// This waits for events, not for time: every runtime calls the session's wake after it
    /// queues a completion.
    fn wait_for(&mut self, what: &str, mut done: impl FnMut(&State, &FakeClients) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if done(&self.state, &self.fake) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let _ = self
                .woken
                .recv_timeout(left.min(Duration::from_millis(250)));
            self.poll();
        }
        assert!(
            done(&self.state, &self.fake),
            "timed out waiting for {what}; clients={:?} accounts={:?} events={} warnings={:?} calls={:?} pending={:?}",
            self.state.google_clients(),
            self.state.accounts,
            self.state.events.len(),
            self.state.warnings,
            self.fake.calls(),
            self.state.pending_removal,
        );
    }

    /// Polls on every wake until the cache satisfies `done`.
    fn wait_for_cache(&mut self, what: &str, mut done: impl FnMut(&SyncCache) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if done(&self.cache()) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let _ = self
                .woken
                .recv_timeout(left.min(Duration::from_millis(250)));
            self.poll();
        }
        assert!(
            done(&self.cache()),
            "timed out waiting for the cache to show {what}",
        );
    }

    /// Polls one simulated second at a time until `done` holds.
    ///
    /// [`Fixture::wait_for`] leaps the clock ahead on every turn. A test that must observe
    /// *absent* work uses this instead, so no scheduled refresh can become due while it
    /// watches for a fetch that must not happen.
    fn wait_ticks(&mut self, what: &str, mut done: impl FnMut(&State, &FakeClients) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if done(&self.state, &self.fake) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let _ = self
                .woken
                .recv_timeout(left.min(Duration::from_millis(250)));
            poll_after(&mut self.session, &mut self.state, 1);
        }
        assert!(
            done(&self.state, &self.fake),
            "timed out waiting for {what}; clients={:?} accounts={:?} events={} warnings={:?} health={} calls={:?} reads={:?}",
            self.state.google_clients(),
            self.state.accounts,
            self.state.events.len(),
            self.state.warnings,
            self.state.health.schedule,
            self.fake.calls(),
            self.fake.reads.events(),
        );
    }

    fn cache(&self) -> SyncCache {
        SyncCache::load(&self.root.store().cache_path()).unwrap_or_default()
    }
}

/// Builds a session over `store` with the synthetic factory and the recording host.
///
/// `vault` is the one injection point for persisted client secrets: without it the session is
/// the legacy one that never asks, so every test written before this contract is unchanged.
fn launch(
    store: crate::storage::Store,
    fake: &FakeClients,
    browser: Recorder,
    vault: Option<&FakeVault>,
) -> (Session, State, Receiver<()>) {
    let (wake, woken) = mpsc::channel();
    let mut session = Session::with_services(services_over(store, browser));
    session.set_sync_wake(Arc::new(move || {
        let _ = wake.send(());
    }));
    session.clients.factory = Some(fake.factory());
    session.clients.secrets = vault.map(|vault| Arc::new(vault.clone()) as Arc<dyn ClientSecrets>);
    let state = session.initial();
    (session, state, woken)
}

/// Waits until both clients finished recovery and may start a sign-in.
fn recovered(f: &mut Fixture) {
    f.wait_for("both clients recovered", |state, fake| {
        state.accounts.len() == 4
            && state.google_clients().len() == 2
            && state.google_clients().iter().all(|client| client.ready)
            && fake.builds(CLIENT_A) >= 1
            && fake.builds(CLIENT_B) >= 1
            && fake.client(CLIENT_A).asked_accounts()
            && fake.client(CLIENT_B).asked_accounts()
    });
}

// ---------------------------------------------------------------------------------------------
// Saved store, recovery and one merged agenda
// ---------------------------------------------------------------------------------------------

#[test]
fn two_saved_clients_recover_two_accounts_each_into_one_agenda() {
    let mut f = Fixture::start("clients-recover");
    recovered(&mut f);

    let clients = f.state.google_clients();
    assert_eq!(
        clients.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        [CLIENT_A, CLIENT_B],
        "the saved order is kept"
    );
    for (account, client) in [
        (STUDIO, CLIENT_A),
        (STUDIO_TWO, CLIENT_A),
        (CLUB, CLIENT_B),
        (CLUB_TWO, CLIENT_B),
    ] {
        assert_eq!(
            f.state.account_client_id(account),
            Some(client),
            "{account} keeps its explicit owner",
        );
        assert!(f.state.account(account).is_some(), "{account} is published");
    }

    // One fetch per client, each through its own transport, for its own accounts only.
    f.wait_for("the four shared occurrences", |state, _| {
        EVERY_ACCOUNT.iter().all(|a| occurrences(state, a) == 1)
    });
    for account in EVERY_ACCOUNT {
        let event = f
            .state
            .event(&shared(account))
            .unwrap_or_else(|| panic!("{account}'s occurrence is published: {:?}", f.state.events));
        assert_eq!(event.account_id, account, "an occurrence names its account");
    }
    assert!(
        !f.fake.reads.contains("foreign"),
        "a client fetched another client's account: {:?}",
        f.fake.reads.events()
    );
    for (account, client) in [(STUDIO, CLIENT_A), (CLUB, CLIENT_B)] {
        assert!(
            f.fake.reads.contains(&format!("{client} {account} ")),
            "{client} fetched {account}"
        );
    }

    // One merged cache writer: every client's fetched snapshot lives beside the others.
    f.wait_for_cache("one merged cache with every client's fetch", |cache| {
        EVERY_ACCOUNT.iter().all(|account| {
            cache
                .get(account)
                .is_some_and(|snapshot| snapshot.events.len() == 1)
        })
    });
}

#[test]
fn the_original_store_owner_is_the_only_legacy_client() {
    let mut seed = saved_state();
    seed.settings.legacy_google_client = Some(CLIENT_A.to_string());
    let mut f = Fixture::start_with("clients-legacy", seed, |_| {});
    recovered(&mut f);

    assert_eq!(
        f.fake.is_legacy(CLIENT_A),
        Some(true),
        "the original owner keeps its exclusive credential namespace"
    );
    assert_eq!(
        f.fake.is_legacy(CLIENT_B),
        Some(false),
        "a later client must not open the original namespace"
    );
}

// ---------------------------------------------------------------------------------------------
// Client-local failure and targeted reconnect
// ---------------------------------------------------------------------------------------------

#[test]
fn a_failed_client_recovery_keeps_its_rows_and_its_peer_still_fetches() {
    let mut f = Fixture::start_with("clients-failure", saved_state(), |fake| {
        fake.client(CLIENT_B).fail_recovery(Error::Storage);
    });
    f.wait_for("both inventories asked", |_, fake| {
        fake.client(CLIENT_A).asked_accounts() && fake.client(CLIENT_B).asked_accounts()
    });
    f.wait_for("the failure on client B's row only", |state, _| {
        row(state, CLIENT_B).status.is_some()
    });

    assert_eq!(
        row(&f.state, CLIENT_A).status,
        None,
        "a peer's failure is not reported on this client"
    );
    assert!(
        !row(&f.state, CLIENT_B).ready,
        "a client that could not read its inventory starts no sign-in"
    );
    assert_eq!(
        f.state.accounts.len(),
        4,
        "a failed inventory read retains the last known rows: {:?}",
        f.state.accounts
    );
    for (account, client) in [(STUDIO, CLIENT_A), (CLUB, CLIENT_B)] {
        assert_eq!(f.state.account_client_id(account), Some(client));
    }
    // The peer is not blocked by the failure: it fetched its own meetings.
    f.wait_for("client A's meetings", |state, _| {
        occurrences(state, STUDIO) == 1 && occurrences(state, STUDIO_TWO) == 1
    });

    assert!(
        f.state.health.schedule.contains("selected calendars"),
        "a successful peer cannot mask missing coverage: {:?}",
        f.state.health
    );
    let mut excluded = f.state.clone();
    for account in &mut excluded.accounts {
        account.enabled = !matches!(account.id.as_str(), CLUB | CLUB_TWO);
    }
    assert!(!f.session.signals(&excluded).incomplete_coverage);
    let mut deselected = f.state.clone();
    for calendar in &mut deselected.calendars {
        if matches!(calendar.account_id.as_str(), CLUB | CLUB_TWO) {
            calendar.selected = false;
        }
    }
    assert!(!f.session.signals(&deselected).incomplete_coverage);

    // The local store is repaired; that client's own retry recovers it.
    f.fake.client(CLIENT_B).allow_recovery();
    f.wait_for("client B's retry", |state, _| row(state, CLIENT_B).ready);
    f.wait_ticks("client B's recovered meetings", |state, _| {
        occurrences(state, CLUB) == 1 && occurrences(state, CLUB_TWO) == 1
    });
    assert!(!f.state.health.schedule.contains("selected calendars"));
    assert_eq!(
        row(&f.state, CLIENT_B).status,
        None,
        "a successful retry clears that row's feedback"
    );

    // A reconnect names client B and its account. Only that client is asked.
    let b = row(&f.state, CLIENT_B);
    let attempt = f.fake.client(CLIENT_B).script(
        Ok(EngineAccount {
            id: CLUB.to_string(),
            display_name: "Verein neu".to_string(),
        }),
        false,
    );
    f.state.dispatch(Action::ReconnectClientAccount {
        client: CLIENT_B.to_string(),
        instance: b.instance,
        account: CLUB.to_string(),
    });
    f.poll();
    attempt.wait_started();
    f.wait_for("client B's renewed identity", |state, _| {
        state
            .account(CLUB)
            .is_some_and(|account| account.display_name == "Verein neu")
    });

    assert_eq!(
        f.fake.client(CLIENT_B).connects(),
        [Some(CLUB.to_string())],
        "client B was asked for its own account"
    );
    assert!(
        f.fake.client(CLIENT_A).connects().is_empty(),
        "the peer was never asked to sign in: {:?}",
        f.fake.client(CLIENT_A).connects()
    );
}

// ---------------------------------------------------------------------------------------------
// Concurrency: a held transport and a held sign-in
// ---------------------------------------------------------------------------------------------

#[test]
fn a_held_transport_in_one_client_never_blocks_its_peers_fetch() {
    let mut entered = None;
    let mut release = None;
    let mut f = Fixture::start_with("clients-held-transport", saved_state(), |fake| {
        let (arrived, let_go) = fake.client(CLIENT_B).hold_transport();
        entered = Some(arrived);
        release = Some(let_go);
    });

    f.wait_for("client A's meetings while client B is held", |state, _| {
        occurrences(state, STUDIO) == 1 && occurrences(state, STUDIO_TWO) == 1
    });
    entered
        .expect("the held transport was installed")
        .recv_timeout(Duration::from_secs(5))
        .expect("client B's transport reached the fetch and is held");
    assert_eq!(
        occurrences(&f.state, CLUB),
        0,
        "a held fetch publishes nothing, and nothing invented"
    );
    assert_eq!(
        f.state.account(CLUB).map(|account| account.id.as_str()),
        Some(CLUB),
        "the held client keeps its last known rows"
    );

    release
        .expect("the held transport was installed")
        .send(())
        .expect("the held fetch is released");
    f.wait_for("client B's meetings after release", |state, _| {
        occurrences(state, CLUB) == 1 && occurrences(state, CLUB_TWO) == 1
    });

    // Client B's arrival must not prune the data client A already published.
    for account in [STUDIO, STUDIO_TWO] {
        assert!(
            f.state.event(&shared(account)).is_some(),
            "{account} survives the peer's fetch"
        );
    }
    f.wait_for_cache("both clients in one cache", |cache| {
        EVERY_ACCOUNT.iter().all(|account| {
            cache
                .get(account)
                .is_some_and(|snapshot| snapshot.events.len() == 1)
        })
    });
}

#[test]
fn a_held_sign_in_blocks_only_its_own_client_and_cancels_alone() {
    let mut f = Fixture::start("clients-held-sign-in");
    recovered(&mut f);

    let a = row(&f.state, CLIENT_A);
    let b = row(&f.state, CLIENT_B);
    let held_a = f.fake.client(CLIENT_A).script(
        Ok(EngineAccount {
            id: STUDIO.to_string(),
            display_name: "Studio verbunden".to_string(),
        }),
        true,
    );
    let held_b = f.fake.client(CLIENT_B).script(
        Ok(EngineAccount {
            id: CLUB.to_string(),
            display_name: "Verein verbunden".to_string(),
        }),
        true,
    );

    f.state.dispatch(Action::ReconnectClientAccount {
        client: CLIENT_A.to_string(),
        instance: a.instance,
        account: STUDIO.to_string(),
    });
    f.state.dispatch(Action::ReconnectClientAccount {
        client: CLIENT_B.to_string(),
        instance: b.instance,
        account: CLUB.to_string(),
    });
    let a_connecting = row(&f.state, CLIENT_A);
    let b_connecting = row(&f.state, CLIENT_B);
    assert!(
        a_connecting.connecting && b_connecting.connecting,
        "each client's own row shows its attempt"
    );
    let attempt = a_connecting
        .attempt
        .expect("a connecting row captures its attempt for cancel");

    f.poll();
    held_a.wait_started();
    held_b.wait_started();

    // Cancel only client A. Client B stays in flight throughout.
    f.state.dispatch(Action::CancelClientConnect {
        client: CLIENT_A.to_string(),
        instance: a_connecting.instance,
        attempt,
    });
    f.poll();
    f.wait_for("client A's cancellation", |state, _| {
        !row(state, CLIENT_A).connecting
    });
    assert!(
        row(&f.state, CLIENT_B).connecting,
        "cancelling one client must not cancel its peer"
    );
    assert_eq!(
        f.state.account(STUDIO).map(|a| a.display_name.clone()),
        Some("Studio".to_string()),
        "a cancelled sign-in adds nothing"
    );

    held_b.release();
    f.wait_for("client B's sign-in", |state, _| {
        state
            .account(CLUB)
            .is_some_and(|account| account.display_name == "Verein verbunden")
    });
    assert_eq!(
        f.state.account(STUDIO).map(|a| a.display_name.clone()),
        Some("Studio".to_string()),
        "the cancelled client's account is untouched"
    );
}

// ---------------------------------------------------------------------------------------------
// Stale targets are inert
// ---------------------------------------------------------------------------------------------

#[test]
fn actions_for_a_wrong_target_touch_nothing() {
    let mut f = Fixture::start("clients-stale");
    recovered(&mut f);
    let a = row(&f.state, CLIENT_A);
    let wrong = a.instance.wrapping_add(1);

    f.state.dispatch(Action::ReconnectClientAccount {
        client: CLIENT_A.to_string(),
        instance: wrong,
        account: STUDIO.to_string(),
    });
    f.state.dispatch(Action::AddAccountForClient {
        client: CLIENT_A.to_string(),
        instance: wrong,
    });
    f.state.dispatch(Action::CancelClientConnect {
        client: CLIENT_A.to_string(),
        instance: wrong,
        attempt: 7,
    });
    f.state.dispatch(Action::RemoveClientAccount {
        client: CLIENT_A.to_string(),
        instance: wrong,
        account: STUDIO.to_string(),
    });
    f.state.dispatch(Action::RemoveGoogleClient {
        client: "synthetic-removed-client".to_string(),
        instance: 7,
    });
    f.poll();
    f.poll();

    assert!(
        f.fake.client(CLIENT_A).connects().is_empty(),
        "a wrong instance must not start a sign-in: {:?}",
        f.fake.client(CLIENT_A).connects()
    );
    assert!(
        f.fake.client(CLIENT_A).removals().is_empty(),
        "a wrong instance must not remove an account"
    );
    assert_eq!(f.state.accounts.len(), 4, "no account is added or dropped");
    assert!(
        f.fake.client(CLIENT_A).opened.events().is_empty(),
        "nothing opened a browser: {:?}",
        f.fake.client(CLIENT_A).opened.events()
    );
    assert!(
        f.state.pending_removal.is_none(),
        "a stale account removal starts no confirmation"
    );
    assert!(
        f.state.pending_client_removal().is_none(),
        "an unknown client starts no confirmation"
    );
    assert!(
        !row(&f.state, CLIENT_A).connecting,
        "a rejected action leaves the row idle"
    );
}

// ---------------------------------------------------------------------------------------------
// Removal and restart
// ---------------------------------------------------------------------------------------------

#[test]
fn a_confirmed_account_removal_affects_one_binding_and_survives_restart() {
    let mut f = Fixture::start("clients-remove-account");
    recovered(&mut f);
    let a = row(&f.state, CLIENT_A);

    f.state.dispatch(Action::RemoveClientAccount {
        client: CLIENT_A.to_string(),
        instance: a.instance,
        account: STUDIO.to_string(),
    });
    assert_eq!(
        f.state.pending_removal.as_deref(),
        Some(STUDIO),
        "the existing account confirmation is used"
    );
    f.state.dispatch(Action::ConfirmRemoveAccount);
    f.wait_for("the confirmed removal", |state, _| {
        state.account(STUDIO).is_none()
    });

    assert_eq!(
        f.fake.client(CLIENT_A).removals(),
        [STUDIO.to_string()],
        "the provider was asked first"
    );
    assert!(
        f.fake.client(CLIENT_B).removals().is_empty(),
        "the peer's provider was never asked"
    );
    assert!(
        f.state
            .calendars
            .iter()
            .all(|calendar| calendar.account_id != STUDIO),
        "the removed account loses its calendars: {:?}",
        f.state.calendars
    );
    assert!(
        f.state
            .settings
            .google_account_clients
            .iter()
            .all(|(account, _)| account != STUDIO),
        "the binding is gone: {:?}",
        f.state.settings.google_account_clients
    );
    assert!(
        f.state.account(STUDIO_TWO).is_some() && f.state.account(CLUB).is_some(),
        "the other bindings stay"
    );
    f.wait_for_cache("the removed account pruned", |cache| {
        cache.get(STUDIO).is_none()
    });
    assert!(
        f.cache().get(CLUB).is_some(),
        "removing one binding never prunes another client's cache"
    );

    f.restart();
    f.wait_for("the relaunched inventory", |state, _| {
        state.accounts.len() == 3
    });
    assert!(
        f.state.account(STUDIO).is_none(),
        "a restart cannot resurrect the removed account"
    );
    assert_eq!(f.state.account_client_id(STUDIO), None);
    for (account, client) in [
        (STUDIO_TWO, CLIENT_A),
        (CLUB, CLIENT_B),
        (CLUB_TWO, CLIENT_B),
    ] {
        assert_eq!(
            f.state.account_client_id(account),
            Some(client),
            "{account} survives the restart"
        );
    }
    assert!(
        f.state
            .google_clients()
            .iter()
            .any(|client| client.id == CLIENT_A),
        "removing an account never removes its client"
    );
}

#[test]
fn removing_an_empty_client_survives_restart_without_leaking() {
    let mut f = Fixture::start("clients-remove-client");
    recovered(&mut f);
    remove_studio_client(&mut f);
    check_removed_after_restart(&mut f);
}

#[test]
fn original_owner_keeps_its_namespace_on_readdition_and_restart() {
    for json in [true, false] {
        let mut seed = saved_state();
        seed.settings.legacy_google_client = Some(CLIENT_A.into());
        let mut f = Fixture::start_with("clients-readd-owner", seed, |_| {});
        recovered(&mut f);
        remove_studio_client(&mut f);
        f.poll();
        if json {
            f.session
                .desktop
                .imports
                .insert(CLIENT_A.into(), Config::new(CLIENT_A.into(), None));
        } else {
            f.state.dispatch(Action::AddGoogleClient(CLIENT_A.into()));
        }
        f.wait_for("re-added owner", |state, fake| {
            fake.builds(CLIENT_A) >= 2 && row(state, CLIENT_A).ready
        });
        assert_eq!(f.fake.is_legacy(CLIENT_A), Some(true), "json={json}");
        let a = row(&f.state, CLIENT_A);
        let attempt = f.fake.client(CLIENT_A).script(
            Ok(EngineAccount {
                id: STUDIO.into(),
                display_name: "Studio".into(),
            }),
            false,
        );
        f.state.dispatch(Action::AddAccountForClient {
            client: CLIENT_A.into(),
            instance: a.instance,
        });
        f.poll();
        attempt.wait_started();
        f.wait_for("bound account", |state, _| {
            state.account_client_id(STUDIO) == Some(CLIENT_A)
        });
        f.restart();
        f.wait_for("recovered account", |state, _| {
            row(state, CLIENT_A).ready && state.account(STUDIO).is_some()
        });
        assert_eq!(f.state.account_client_id(STUDIO), Some(CLIENT_A));
        assert_eq!(f.fake.is_legacy(CLIENT_A), Some(true));
        assert_eq!(f.fake.is_legacy(CLIENT_B), Some(false));
    }
}

fn remove_studio_client(f: &mut Fixture) {
    // A client with bound accounts cannot be removed at all.
    let a = row(&f.state, CLIENT_A);
    f.state.dispatch(Action::RemoveGoogleClient {
        client: CLIENT_A.to_string(),
        instance: a.instance,
    });
    assert!(
        f.state.pending_client_removal().is_none(),
        "a client with bound accounts is not offered for removal"
    );

    // Drop both accounts through the provider, one confirmation at a time.
    for account in [STUDIO, STUDIO_TWO] {
        f.state.dispatch(Action::RemoveClientAccount {
            client: CLIENT_A.to_string(),
            instance: a.instance,
            account: account.to_string(),
        });
        f.state.dispatch(Action::ConfirmRemoveAccount);
        f.wait_for("the confirmed account removal", |state, _| {
            state.account(account).is_none()
        });
    }

    let a = row(&f.state, CLIENT_A);
    f.state.dispatch(Action::RemoveGoogleClient {
        client: CLIENT_A.to_string(),
        instance: a.instance,
    });
    assert_eq!(
        f.state.pending_client_removal(),
        Some(CLIENT_A),
        "an empty client starts its own confirmation"
    );
    f.state.dispatch(Action::ConfirmRemoveGoogleClient {
        client: CLIENT_A.to_string(),
        instance: a.instance,
    });
    f.wait_for("the confirmed client removal", |state, _| {
        !state
            .google_clients()
            .iter()
            .any(|client| client.id == CLIENT_A)
    });

    assert_eq!(
        f.state
            .google_clients()
            .iter()
            .map(|client| client.id.as_str())
            .collect::<Vec<_>>(),
        [CLIENT_B],
        "the peer client stays"
    );
    assert_eq!(
        f.state.settings.google_client_ids,
        [CLIENT_B.to_string()],
        "the saved list holds only the remaining client"
    );
}

fn check_removed_after_restart(f: &mut Fixture) {
    // Nothing of the removed client survives a few more turns.
    f.wait_for("the peer's meeting", |state, _| {
        state.event(&shared(CLUB)).is_some()
    });
    for _ in 0..3 {
        f.poll();
    }
    assert!(
        f.state
            .events
            .iter()
            .all(|event| event.account_id != STUDIO && event.account_id != STUDIO_TWO),
        "the removed client's meetings are gone: {:?}",
        f.state.events
    );
    assert!(
        f.state.event(&shared(CLUB)).is_some(),
        "the peer's meeting stays"
    );
    f.wait_for_cache("the removed client's snapshots pruned", |cache| {
        cache.get(STUDIO).is_none() && cache.get(STUDIO_TWO).is_none()
    });
    assert!(
        f.cache().get(CLUB).is_some(),
        "the peer's snapshot stays in the merged cache"
    );

    f.restart();
    f.wait_for("the relaunched inventory", |state, _| {
        state.accounts.len() == 2
    });
    assert!(
        f.state.google_clients().iter().all(|c| c.id != CLIENT_A),
        "a restart cannot resurrect the removed client: {:?}",
        f.state.google_clients()
    );
    assert_eq!(f.state.account_client_id(CLUB), Some(CLIENT_B));
    assert_eq!(f.state.account_client_id(CLUB_TWO), Some(CLIENT_B));
    assert!(f.state.account(STUDIO).is_none());
    assert!(f.state.account(STUDIO_TWO).is_none());
    assert!(
        f.state
            .events
            .iter()
            .all(|event| event.account_id != STUDIO && event.account_id != STUDIO_TWO),
        "no removed occurrence is restored from the store or cache"
    );
    assert!(
        !f.state
            .settings
            .google_account_clients
            .iter()
            .any(|(account, client)| account == STUDIO
                || account == STUDIO_TWO
                || client == CLIENT_A),
        "no stale binding survives: {:?}",
        f.state.settings.google_account_clients
    );
}

// ---------------------------------------------------------------------------------------------
// A peer's completion keeps a paused account paused
//
// The merged inventory is rebuilt from each client's own confirmed rows. Those rows were read
// while the account was enabled, so a publish that copies them wholesale would write
// `enabled: true` over a pause the person set afterwards. Pausing is the person's decision;
// only their own switch may change it.
// ---------------------------------------------------------------------------------------------

/// A third account the peer signs in to, never bound to the fixture.
const NEW_CLUB: &str = "club-three@example.com";

#[test]
fn a_peer_sign_in_keeps_a_paused_account_paused() {
    let mut f = Fixture::start("clients-pause-sign-in");
    recovered(&mut f);

    f.state.dispatch(Action::SetAccountEnabled {
        account: STUDIO.to_string(),
        enabled: false,
    });
    f.poll();
    assert!(
        !f.state
            .account(STUDIO)
            .expect("the paused account stays")
            .enabled,
        "the fixture pauses one account first"
    );

    // The other client signs in to a new account. Its completion republishes the merged
    // inventory, which must not carry the stale `enabled` flag back into the paused row.
    let b = row(&f.state, CLIENT_B);
    let attempt = f.fake.client(CLIENT_B).script(
        Ok(EngineAccount {
            id: NEW_CLUB.to_string(),
            display_name: "Verein Drei".to_string(),
        }),
        false,
    );
    f.state.dispatch(Action::AddAccountForClient {
        client: CLIENT_B.to_string(),
        instance: b.instance,
    });
    f.poll();
    attempt.wait_started();
    f.wait_for("the peer's new account", |state, _| {
        state.account(NEW_CLUB).is_some()
    });

    assert!(
        !f.state
            .account(STUDIO)
            .expect("the paused account stays")
            .enabled,
        "a peer's sign-in keeps the pause the person set: {:?}",
        f.state.accounts
    );
}

#[test]
fn a_peer_account_removal_keeps_a_paused_account_paused() {
    let mut f = Fixture::start("clients-pause-remove");
    recovered(&mut f);

    f.state.dispatch(Action::SetAccountEnabled {
        account: STUDIO.to_string(),
        enabled: false,
    });
    f.poll();
    assert!(
        !f.state
            .account(STUDIO)
            .expect("the paused account stays")
            .enabled,
        "the fixture pauses one account first"
    );

    // The other client drops one of its accounts. Its completion republishes the merged
    // inventory; the paused row must keep the pause.
    let b = row(&f.state, CLIENT_B);
    f.state.dispatch(Action::RemoveClientAccount {
        client: CLIENT_B.to_string(),
        instance: b.instance,
        account: CLUB_TWO.to_string(),
    });
    f.state.dispatch(Action::ConfirmRemoveAccount);
    f.wait_for("the peer's removal answer", |_, fake| {
        fake.client(CLIENT_B).removals() == [CLUB_TWO.to_string()]
    });
    f.poll();
    f.poll();

    assert!(
        !f.state
            .account(STUDIO)
            .expect("the paused account stays")
            .enabled,
        "a peer's removal keeps the pause the person set: {:?}",
        f.state.accounts
    );
}
// ---------------------------------------------------------------------------------------------
// A successful identical reconnect fetches again
//
// The first refresh is refused at the transport: the authorization lapsed, so the app holds no
// meetings for that client and says a sign-in is needed. The person signs in again and the
// provider returns the same account id and display name — a success. That success restores the
// authorization and only that success does, so a read answered afterwards can only follow a
// real sign-in. The session must fetch fresh data for the client, clear the lapsed notice, and
// leave the peer's own reads untouched. The payload changes on every successful read, so
// carried-over data cannot be mistaken for a fresh fetch.
// ---------------------------------------------------------------------------------------------

#[test]
fn an_identical_reconnect_fetches_fresh_meetings() {
    // Force A's authorization failure to arrive before B publishes its meetings.
    let mut peer = None;
    let mut f = Fixture::start_with("clients-reconnect-fetch", saved_state(), |fake| {
        peer = Some(fake.client(CLIENT_B).hold_transport());
        fake.wire_provider();
        // The provider knows the account must sign in again, and every read is refused
        // until that sign-in lands.
        fake.client(CLIENT_A)
            .require_reconnect(&[STUDIO, STUDIO_TWO]);
        fake.client(CLIENT_A).refuse_reads();
        fake.client(CLIENT_A).change_payload();
    });

    f.wait_ticks("client A's lapsed authorization", |state, fake| {
        fake.reads.contains("refused")
            && state.health.schedule.contains("Reconnect Google Calendar")
    });
    assert_eq!(
        occurrences(&f.state, STUDIO),
        0,
        "a refused fetch publishes no meeting"
    );
    assert_eq!(occurrences(&f.state, STUDIO_TWO), 0);
    let (entered, release) = peer.unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    release.send(()).unwrap();
    f.wait_ticks("client B's initial meetings", |state, _| {
        occurrences(state, CLUB) == 1 && occurrences(state, CLUB_TWO) == 1
    });
    assert_eq!(
        occurrences(&f.state, CLUB),
        1,
        "the peer fetched normally through its own transport"
    );
    assert_eq!(
        f.fake.client(CLIENT_A).served(),
        0,
        "no events page of client A's was ever answered"
    );

    // Nothing of client A's is in flight: the refused reads answered and the runtime had
    // turns to settle, so any read after the sign-in is caused by the sign-in.
    for _ in 0..3 {
        poll_after(&mut f.session, &mut f.state, 1);
    }
    let peer_before = f.fake.event_reads(CLIENT_B);

    // The person signs in again. Same account id, same display name, and a working transport.
    let a = row(&f.state, CLIENT_A);
    let attempt = f.fake.client(CLIENT_A).script(
        Ok(EngineAccount {
            id: STUDIO.to_string(),
            display_name: "Studio".to_string(),
        }),
        false,
    );
    f.state.dispatch(Action::ReconnectClientAccount {
        client: CLIENT_A.to_string(),
        instance: a.instance,
        account: STUDIO.to_string(),
    });
    f.poll();
    attempt.wait_started();
    f.wait_ticks("the reconnect to settle", |state, _| {
        !row(state, CLIENT_A).connecting
    });

    // The peer's own work is untouched by the sign-in: same number of event reads.
    assert_eq!(
        f.fake.event_reads(CLIENT_B),
        peer_before,
        "an identical reconnect of one client must not touch the peer's reads: {:?}",
        f.fake.reads.events()
    );

    // The successful sign-in fetches fresh data: the first answered events page arrives only
    // after it, because the transport refuses until the provider reports the sign-in.
    f.wait_ticks(
        "client A's fetch after the successful sign-in",
        |_, fake| fake.client(CLIENT_A).served() > 0,
    );
    f.wait_ticks("client A's freshly fetched meetings", |state, _| {
        occurrences(state, STUDIO) == 1 && occurrences(state, STUDIO_TWO) == 1
    });
    for event in f
        .state
        .events
        .iter()
        .filter(|event| event.account_id == STUDIO || event.account_id == STUDIO_TWO)
    {
        assert!(
            event.title.starts_with("Synthetic fresh"),
            "the meetings come from the new fetch, not a carried-over copy: {:?}",
            event.title
        );
    }
    assert!(
        !f.state
            .health
            .schedule
            .contains("Reconnect Google Calendar"),
        "a successful sign-in clears the lapsed notice: {}",
        f.state.health.schedule
    );
    assert_eq!(
        occurrences(&f.state, CLUB),
        1,
        "the peer keeps its own meeting"
    );
}

// ---------------------------------------------------------------------------------------------
// A same-ID reimport keeps the client's meetings
//
// A new desktop JSON for an existing public id replaces only that client's session
// configuration. The client is the same person's same client, so its meetings must stay: in
// memory on the turn the replacement read fails, in the cache file right then, and after a
// restart through that same failed store. Those cached meetings are the only protection left
// when the new store cannot be read; losing them would leave the person unprotected for a
// reason that changed no calendar. The failure is armed before the file arrives, so the
// replacement's very first inventory read is guaranteed to be refused.
// ---------------------------------------------------------------------------------------------

#[test]
fn a_same_id_reimport_keeps_meetings_through_a_failed_inventory() {
    let mut f = Fixture::start("clients-reimport-retain");
    recovered(&mut f);
    f.wait_ticks("both clients' meetings", |state, _| {
        EVERY_ACCOUNT
            .iter()
            .all(|account| occurrences(state, account) == 1)
    });
    assert!(
        f.cache().get(STUDIO).is_some(),
        "the fixture starts with client A's snapshot cached"
    );

    // The replacement's first inventory read is refused: arm that before the file arrives,
    // so no read can succeed by racing the injection.
    f.fake.client(CLIENT_A).fail_recovery(Error::Reconnect);
    f.session.desktop.imports.insert(
        CLIENT_A.to_string(),
        Config::new(CLIENT_A.to_string(), Some("synthetic-marker".to_string())),
    );
    f.poll();
    f.wait_ticks("the replacement to rebuild client A", |_, fake| {
        fake.builds(CLIENT_A) >= 2
    });
    // The failed read itself must be what the replacement reports, on its own row.
    f.wait_ticks(
        "client A's replacement inventory read to fail",
        |state, _| row(state, CLIENT_A).status.is_some() && !row(state, CLIENT_A).ready,
    );

    // Retained immediately: on the turn that failed read landed, not one poll later.
    assert!(
        f.state.event(&shared(STUDIO)).is_some(),
        "a same-ID reimport retains the client's meetings in memory: {:?}",
        f.state.events
    );
    assert!(
        f.cache().get(STUDIO).is_some(),
        "and keeps the client's snapshot in the cache file"
    );
    assert!(
        f.state.event(&shared(CLUB)).is_some(),
        "the peer keeps its meetings"
    );

    // A few further turns change nothing.
    for _ in 0..3 {
        poll_after(&mut f.session, &mut f.state, 1);
    }
    assert!(f.state.event(&shared(STUDIO)).is_some());
    assert!(f.cache().get(STUDIO).is_some());

    // A restart reads the same refused store: the failed read must be reported again, and the
    // retained meetings must still protect. The peer's own cache is not evidence for A's.
    f.restart();
    f.wait_ticks("the restarted inventory read to fail", |state, _| {
        row(state, CLIENT_A).status.is_some() && !row(state, CLIENT_A).ready
    });
    assert!(
        f.state.event(&shared(STUDIO)).is_some(),
        "a restart through a failed inventory keeps client A's meetings: {:?}",
        f.state.events
    );
    assert!(
        f.cache().get(STUDIO).is_some(),
        "the cache still holds client A's snapshot after the restart"
    );
    assert!(
        f.state.event(&shared(CLUB)).is_some(),
        "the peer's meetings survive the restart too"
    );
    assert_eq!(
        f.state.account_client_id(STUDIO),
        Some(CLIENT_A),
        "the explicit binding survives: {} is still client A's",
        STUDIO
    );
}

// ---------------------------------------------------------------------------------------------
// Persisted client secrets
//
// A client secret used to live for one session. The vault is the injection point: the session
// reads one client at a time, keeps a secret only after a file was accepted, and deletes one
// only after the client left the saved list. Every secret here is a synthetic marker, and
// `Config` exposes presence only, so no test holds a raw value.
// ---------------------------------------------------------------------------------------------

#[test]
fn two_clients_reload_their_saved_secrets_after_a_restart() {
    let vault = FakeVault::default();
    vault.seed(CLIENT_A, Some(SECRET_A));
    vault.seed(CLIENT_B, Some(SECRET_B));
    let mut f = Fixture::start_with_vault(
        "clients-secrets-restart",
        saved_state(),
        Some(vault),
        |_| {},
    );
    recovered(&mut f);

    assert_eq!(
        f.fake.secret_builds(CLIENT_A),
        [true],
        "A starts from its stored secret"
    );
    assert_eq!(
        f.fake.secret_builds(CLIENT_B),
        [true],
        "B starts from its own"
    );
    assert!(
        f.vault().loads().contains(&format!("load {CLIENT_A}"))
            && f.vault().loads().contains(&format!("load {CLIENT_B}")),
        "each client is read by its exact id: {:?}",
        f.vault().loads()
    );

    // Quit and relaunch. Nothing survives in memory; the vault is the only source.
    f.restart();
    recovered(&mut f);
    assert_eq!(
        f.fake.secret_builds(CLIENT_A),
        [true, true],
        "the relaunch reads A's secret again"
    );
    assert_eq!(f.fake.secret_builds(CLIENT_B), [true, true]);
    assert_eq!(
        f.state.accounts.len(),
        4,
        "both clients still recover their accounts"
    );
    no_secret_in_state(&f.state);
}

#[test]
fn legacy_restart_rejects_an_expired_grant_with_and_without_a_client_secret() {
    use shield_engine::sync::OAuthFailure;
    for (secret, reason) in [
        (None, OAuthFailure::InvalidRequestWithoutSecret),
        (Some(SECRET_A), OAuthFailure::InvalidRequest),
    ] {
        let root = TempRoot::new("legacy-expired-refresh");
        let store = root.store();
        let mut seed = saved_state();
        seed.accounts.truncate(1);
        seed.calendars.truncate(1);
        seed.seed_google_clients_for_test(&[CLIENT_A], &[(STUDIO, CLIENT_A)]);
        seed.settings.legacy_google_client = Some(CLIENT_A.into());
        store.save(&seed).unwrap();
        let vault = FakeVault::default();
        if secret.is_some() {
            vault.seed(CLIENT_A, secret);
        }
        let path = store.cache_path();
        let mut session = Session::with_services(services_over(store, Recorder::default()));
        session.clients.secrets = Some(Arc::new(vault));
        session.clients.factory = Some(Box::new(move |config, legacy, owners| {
            assert!(legacy);
            assert_eq!(config.has_secret(), secret.is_some());
            let provider: Arc<dyn Provider> = Arc::new(crate::google::expired_google(
                config, legacy, owners, STUDIO,
            )?);
            Ok((
                accounts::Runtime::new(provider.clone(), Arc::new(|_| false)),
                sync::Runtime::from_provider(provider, SyncCache::default(), path.clone()),
            ))
        }));
        let (wake, ready) = mpsc::channel();
        session.set_sync_wake(Arc::new(move || {
            let _ = wake.send(());
        }));
        let mut state = session.initial();
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.diagnostics.failure(STUDIO).is_none() && Instant::now() < deadline {
            let _ = ready.recv_timeout(Duration::from_millis(100));
            poll_after(&mut session, &mut state, 1);
        }
        assert_eq!(
            state.diagnostics.failure(STUDIO),
            Some(SyncFailure::OAuth {
                status: Some(400),
                reason
            })
        );
        assert_eq!(state.diagnostics.last_success(STUDIO), None);
        assert!(state.account(STUDIO).is_some());
        let lines = crate::diagnostics::account_lines(&state, STUDIO).join(" ");
        assert_eq!(lines.contains("Zugangsdaten fehlen"), secret.is_none());
        assert_eq!(
            crate::diagnostics::remedy(&state, STUDIO),
            crate::diagnostics::Remedy::RenewClient
        );
        let report = crate::diagnostics::report(&state);
        assert!(report.contains("http=400"));
        for marker in [
            "synthetic-private",
            "synthetic-expired",
            CLIENT_A,
            STUDIO,
            SECRET_A,
        ] {
            assert!(!report.contains(marker) && !lines.contains(marker));
        }
        poll_after(&mut session, &mut state, 61);
        while !crate::diagnostics::report(&state).contains("failures=2")
            && Instant::now() < deadline
        {
            let _ = ready.recv_timeout(Duration::from_millis(100));
            poll_after(&mut session, &mut state, 1);
        }
        assert_eq!(
            state.diagnostics.failure(STUDIO),
            Some(SyncFailure::OAuth {
                status: Some(400),
                reason
            })
        );
        assert!(crate::diagnostics::report(&state).contains("failures=2"));
        assert_eq!(state.diagnostics.last_success(STUDIO), None);
        poll_after(&mut session, &mut state, 61);
        while state.diagnostics.last_success(STUDIO).is_none() && Instant::now() < deadline {
            let _ = ready.recv_timeout(Duration::from_millis(100));
            poll_after(&mut session, &mut state, 1);
        }
        assert!(state.diagnostics.last_success(STUDIO).is_some());
        assert_eq!(state.diagnostics.failure(STUDIO), None);
        assert!(
            !crate::diagnostics::account_lines(&state, STUDIO)
                .join(" ")
                .contains("JSON")
        );
    }
}

#[test]
fn a_client_without_a_stored_secret_is_built_without_one_and_its_peer_is_unaffected() {
    let vault = FakeVault::default();
    vault.seed(CLIENT_A, Some(SECRET_A));
    let mut f = Fixture::start_with_vault(
        "clients-secrets-partial",
        saved_state(),
        Some(vault),
        |_| {},
    );
    recovered(&mut f);

    assert_eq!(
        f.fake.last_secret(CLIENT_A),
        Some(true),
        "the known client has its secret"
    );
    assert_eq!(
        f.fake.last_secret(CLIENT_B),
        Some(false),
        "a client with no stored secret is built without one"
    );
    let missing = row(&f.state, CLIENT_B);
    let hint = missing.status.as_deref().unwrap_or_default();
    assert!(
        !hint.contains("JSON"),
        "absence alone does not establish a failed grant"
    );
    assert!(row(&f.state, CLIENT_A).status.is_none());
    assert_eq!(
        f.vault().ids(),
        [CLIENT_A.to_string()],
        "one client's secret is never offered to another: {:?}",
        f.vault().ids()
    );
    assert_eq!(f.state.accounts.len(), 4);
}

#[test]
fn a_same_id_rotation_saves_the_new_secret_and_rebuilds_only_that_client() {
    let vault = FakeVault::default();
    vault.seed(CLIENT_A, Some(SECRET_A));
    vault.seed(CLIENT_B, Some(SECRET_B));
    let mut f =
        Fixture::start_with_vault("clients-secrets-rotate", saved_state(), Some(vault), |_| {});
    recovered(&mut f);
    let a = row(&f.state, CLIENT_A);
    let b = row(&f.state, CLIENT_B);
    let (builds_a, builds_b) = (f.fake.builds(CLIENT_A), f.fake.builds(CLIENT_B));
    let saves_before = f.vault().saves().len();

    f.session.desktop.imports.insert(
        CLIENT_A.to_string(),
        Config::new(CLIENT_A.to_string(), Some(SECRET_A_ROTATED.to_string())),
    );
    // The factory builds the candidate before the save lands; only the changed instance means
    // the rotation was accepted and installed.
    f.wait_for("the rotated client", |state, _| {
        let rotated = row(state, CLIENT_A);
        rotated.instance != a.instance && rotated.ready
    });

    assert_eq!(
        f.fake.builds(CLIENT_A),
        builds_a + 1,
        "one file, one candidate build"
    );

    let saves = f.vault().saves();
    assert_eq!(
        saves.len(),
        saves_before + 1,
        "the rotation writes exactly one secret: {saves:?}"
    );
    let expected = format!("save {CLIENT_A} secret=true");
    assert_eq!(
        saves.last().map(String::as_str),
        Some(expected.as_str()),
        "the write names the rotated client and carries a secret: {saves:?}"
    );
    assert!(
        f.vault().removes().is_empty(),
        "a rotation deletes no secret: {:?}",
        f.vault().removes()
    );

    // The public id is unchanged; the controls rendered against the old instance are not.
    let rotated = row(&f.state, CLIENT_A);
    assert_eq!(rotated.id, CLIENT_A, "the public id is the same client");
    assert_ne!(
        rotated.instance, a.instance,
        "the rotation replaces the row instance, so old controls stop working"
    );
    assert_eq!(
        row(&f.state, CLIENT_B).instance,
        b.instance,
        "the peer's controls stay valid"
    );
    assert_eq!(
        f.fake.builds(CLIENT_B),
        builds_b,
        "the peer is never rebuilt by another client's rotation"
    );
    assert_eq!(f.fake.last_secret(CLIENT_A), Some(true));
    assert!(f.vault().holds(CLIENT_A) && f.vault().holds(CLIENT_B));

    // A control rendered against the replaced instance is inert.
    f.state.dispatch(Action::ReconnectClientAccount {
        client: CLIENT_A.to_string(),
        instance: a.instance,
        account: STUDIO.to_string(),
    });
    f.poll();
    assert!(
        f.fake.client(CLIENT_A).connects().is_empty(),
        "the old instance must not reach a provider: {:?}",
        f.fake.client(CLIENT_A).connects()
    );
    no_secret_in_state(&f.state);

    f.restart();
    recovered(&mut f);
    assert_eq!(
        f.fake.last_secret(CLIENT_A),
        Some(true),
        "the rotated secret is the one a restart starts from"
    );
    assert_eq!(f.fake.last_secret(CLIENT_B), Some(true));
}

#[test]
fn a_failed_secret_save_keeps_the_active_client_and_its_stored_secret() {
    let vault = FakeVault::default();
    vault.seed(CLIENT_A, Some(SECRET_A));
    vault.seed(CLIENT_B, Some(SECRET_B));
    let mut f = Fixture::start_with_vault(
        "clients-secrets-save-fails",
        saved_state(),
        Some(vault),
        |_| {},
    );
    recovered(&mut f);
    f.wait_ticks("client A's first meeting", |state, _| {
        occurrences(state, STUDIO) == 1
    });
    let a = row(&f.state, CLIENT_A);
    let b = row(&f.state, CLIENT_B);
    let builds_b = f.fake.builds(CLIENT_B);
    let reads_before = f.fake.client(CLIENT_A).inventory_reads();
    let saves_before = f.vault().saves().len();

    // The vault refuses the write. Nothing may be replaced on the strength of a failed save.
    f.vault().fail_save(CLIENT_A);
    f.session.desktop.imports.insert(
        CLIENT_A.to_string(),
        Config::new(CLIENT_A.to_string(), Some(SECRET_A_ROTATED.to_string())),
    );
    f.wait_ticks("the refused secret write to be reported", |state, _| {
        row(state, CLIENT_A).status.is_some() || state.warnings.oauth_import.is_some()
    });

    let saves = f.vault().saves();
    assert_eq!(
        saves.len(),
        saves_before + 1,
        "exactly one write was attempted: {saves:?}"
    );
    let expected = format!("save {CLIENT_A} secret=true");
    assert_eq!(
        saves.last().map(String::as_str),
        Some(expected.as_str()),
        "the attempt names the client it was for: {saves:?}"
    );
    assert_eq!(
        f.vault().ids().len(),
        2,
        "a failed write adds no entry: {:?}",
        f.vault().ids()
    );
    assert!(
        f.vault().holds(CLIENT_A) && f.vault().holds(CLIENT_B),
        "both stored secrets survive: {:?}",
        f.vault().ids()
    );
    assert_eq!(
        f.vault().has_secret(CLIENT_A),
        Some(true),
        "the client's old secret is still the one the vault holds"
    );

    // The active provider is kept, and the candidate built for the refused file never started.
    assert_eq!(
        f.fake.client(CLIENT_A).inventory_reads(),
        reads_before,
        "the refused candidate started no inventory read"
    );
    assert_eq!(
        row(&f.state, CLIENT_A).instance,
        a.instance,
        "a refused save leaves the row instance alone"
    );
    assert!(
        row(&f.state, CLIENT_A).ready,
        "the working client keeps working: {:?}",
        row(&f.state, CLIENT_A)
    );
    assert_eq!(occurrences(&f.state, STUDIO), 1);

    // The refusal is visible, client-local, and names nothing it must not.
    let feedback = row(&f.state, CLIENT_A)
        .status
        .clone()
        .or_else(|| f.state.warnings.oauth_import.clone())
        .expect("a refused save is reported");
    assert!(
        safe(&feedback),
        "the refusal names no client and carries no secret: {feedback}"
    );

    // The peer is untouched by another client's failed write.
    assert_eq!(row(&f.state, CLIENT_B).instance, b.instance);
    assert_eq!(f.fake.builds(CLIENT_B), builds_b);
    assert_eq!(
        row(&f.state, CLIENT_B).status,
        None,
        "a refused save is never reported on a peer"
    );
    no_secret_in_state(&f.state);

    // A repaired vault accepts the same file, and only then does the client change.
    f.vault().allow_save(CLIENT_A);
    f.session.desktop.imports.insert(
        CLIENT_A.to_string(),
        Config::new(CLIENT_A.to_string(), Some(SECRET_A_ROTATED.to_string())),
    );
    f.wait_for("the accepted rotation", |state, _| {
        let now = row(state, CLIENT_A);
        now.instance != a.instance && now.ready
    });
    assert!(
        f.vault().holds(CLIENT_A),
        "the accepted secret is the one the vault now keeps"
    );
    assert_eq!(f.fake.last_secret(CLIENT_A), Some(true));
    no_secret_in_state(&f.state);
}

#[test]
fn a_failed_secret_load_blocks_only_its_owner() {
    let vault = FakeVault::default();
    vault.seed(CLIENT_A, Some(SECRET_A));
    vault.seed(CLIENT_B, Some(SECRET_B));
    vault.fail_load(CLIENT_A);
    let mut f = Fixture::start_with_vault(
        "clients-secrets-load-fails",
        saved_state(),
        Some(vault),
        |_| {},
    );

    // The peer is never blocked by a failure that is not its own.
    f.wait_for("client B recovered", |state, _| row(state, CLIENT_B).ready);
    f.wait_ticks("client B's meetings", |state, _| {
        occurrences(state, CLUB) == 1 && occurrences(state, CLUB_TWO) == 1
    });
    // The failure lands on A's row one turn after the worker answers.
    f.wait_for("client A's refused load", |state, _| {
        row(state, CLIENT_A).status.is_some()
    });

    assert_eq!(
        f.fake.builds(CLIENT_A),
        0,
        "a client whose secret cannot be read is never built without it"
    );
    assert!(
        !f.fake.client(CLIENT_A).asked_accounts(),
        "a blocked client starts no provider work: {:?}",
        f.fake.client(CLIENT_A).calls.events()
    );
    assert!(
        f.fake.client(CLIENT_A).opened.events().is_empty(),
        "a blocked client opens no browser"
    );
    let blocked = row(&f.state, CLIENT_A);
    assert!(
        !blocked.ready,
        "a client that could not read its secret cannot start a sign-in"
    );
    let status = blocked
        .status
        .clone()
        .expect("the failed load is visible on its own row");
    assert!(
        safe(&status),
        "the failure names no client and carries no secret: {status}"
    );
    assert_eq!(
        row(&f.state, CLIENT_B).status,
        None,
        "the peer's row carries nothing"
    );

    // A failed read is not permission to drop what the person already had.
    assert_eq!(
        f.state.accounts.len(),
        4,
        "blocking one client keeps every known row: {:?}",
        f.state.accounts
    );
    for (account, client) in [
        (STUDIO, CLIENT_A),
        (STUDIO_TWO, CLIENT_A),
        (CLUB, CLIENT_B),
        (CLUB_TWO, CLIENT_B),
    ] {
        assert_eq!(
            f.state.account_client_id(account),
            Some(client),
            "{account} keeps its owner while its client is blocked"
        );
    }
    no_secret_in_state(&f.state);

    // The vault recovers; that client alone starts, with its secret.
    f.vault().allow_load(CLIENT_A);
    f.wait_for("client A's return", |state, _| row(state, CLIENT_A).ready);
    assert_eq!(
        f.fake.last_secret(CLIENT_A),
        Some(true),
        "the repaired read supplies the stored secret, not an empty one"
    );
    f.wait_ticks("client A's meetings", |state, _| {
        occurrences(state, STUDIO) == 1 && occurrences(state, STUDIO_TWO) == 1
    });
    assert_eq!(
        f.fake.last_secret(CLIENT_B),
        Some(true),
        "the peer was never asked to recover again"
    );
}

fn staged_in_preview(label: &str) -> (Fixture, FakeVault) {
    let vault = FakeVault::default();
    let mut seed = saved_state();
    seed.accounts.retain(|a| a.id == CLUB || a.id == CLUB_TWO);
    seed.seed_google_clients_for_test(&[CLIENT_B], &[(CLUB, CLIENT_B), (CLUB_TWO, CLIENT_B)]);
    let mut f = Fixture::start_with_vault(label, seed, Some(vault.clone()), |_| {});
    f.session.desktop.imports.insert(
        CLIENT_A.into(),
        Config::new(CLIENT_A.into(), Some(SECRET_A.into())),
    );
    f.poll();
    f.wait_for("rollback marker committed", |s, _| {
        !s.settings.staged_secret_imports.is_empty()
    });
    f.state.preview = crate::state::Preview::Alert;
    f.wait_for("staged import", |_, _| vault.holds(CLIENT_A));
    f.poll();
    assert!(
        !f.state
            .settings
            .google_client_ids
            .contains(&CLIENT_A.to_owned())
    );
    let mut disk = State::default();
    f.root.store().load(&mut disk).unwrap();
    assert!(
        disk.settings
            .pending_secret_deletions
            .contains(&CLIENT_A.to_owned())
    );
    (f, vault)
}

#[test]
fn closing_preview_commits_registration_and_cancels_cleanup_before_restart() {
    let (mut f, vault) = staged_in_preview("preview-import-commit");
    f.state.dispatch(Action::ClosePreview);
    f.poll();
    f.wait_for("registered client", |s, _| {
        s.google_clients()
            .iter()
            .any(|r| r.id == CLIENT_A && r.ready)
    });
    let mut disk = State::default();
    f.root.store().load(&mut disk).unwrap();
    assert!(disk.settings.pending_secret_deletions.is_empty());
    assert!(
        disk.settings
            .google_client_ids
            .contains(&CLIENT_A.to_owned())
    );
    f.restart();
    f.wait_for("restored import", |s, _| row(s, CLIENT_A).ready);
    assert!(vault.removes().is_empty());
    assert_eq!(f.fake.last_secret(CLIENT_A), Some(true));
}

#[test]
fn resetting_the_settings_keeps_a_denied_delete_for_the_next_start() {
    let vault = FakeVault::default();
    vault.seed(CLIENT_A, Some(SECRET_A));
    lock(&vault.failing_deletes).insert(CLIENT_A.into());
    let mut f =
        Fixture::start_with_vault("delete-reset", saved_state(), Some(vault.clone()), |_| {});
    recovered(&mut f);
    remove_studio_client(&mut f);
    f.wait_for("denied removal", |s, _| {
        s.warnings.oauth_import.is_some() && vault.removes().len() == 1
    });
    f.state.settings.default_lead = 300;
    f.state.dispatch(Action::RestoreDefaults);
    let store = f.root.store();
    f.wait_for("saved reset", |_, _| {
        let mut disk = State::default();
        store.load(&mut disk).unwrap();
        disk.settings.default_lead != 300 && disk.settings.google_client_ids == [CLIENT_B]
    });
    f.poll();
    assert!(vault.holds(CLIENT_A));
    lock(&vault.failing_deletes).clear();
    f.restart();
    f.wait_for("cleanup after the restart", |_, _| !vault.holds(CLIENT_A));
}

#[test]
fn quitting_in_preview_cleans_up_an_unregistered_import_on_restart() {
    let (mut f, vault) = staged_in_preview("preview-import-restart");
    f.restart();
    f.wait_for("orphan cleanup", |s, _| {
        !vault.holds(CLIENT_A) && s.settings.pending_secret_deletions.is_empty()
    });
    assert!(
        !f.state
            .settings
            .google_client_ids
            .contains(&CLIENT_A.to_owned())
    );
}

#[test]
fn denied_delete_survives_restart_and_cannot_erase_a_later_import() {
    let vault = FakeVault::default();
    vault.seed(CLIENT_A, Some(SECRET_A));
    lock(&vault.failing_deletes).insert(CLIENT_A.into());
    let mut f =
        Fixture::start_with_vault("delete-restart", saved_state(), Some(vault.clone()), |_| {});
    recovered(&mut f);
    remove_studio_client(&mut f);
    f.wait_for("denied removal", |s, _| {
        s.warnings.oauth_import.is_some() && vault.removes().len() == 1
    });
    let builds = f.fake.builds(CLIENT_A);
    f.restart();
    f.state.dispatch(Action::AddGoogleClient(CLIENT_A.into()));
    f.wait_for("retry after launch", |s, fake| {
        vault.removes().len() >= 2 && s.warnings.oauth_import.is_some()
            || fake.builds(CLIENT_A) > builds
    });
    assert_eq!(
        f.fake.builds(CLIENT_A),
        builds,
        "old secret must stay quarantined"
    );
    assert!(vault.holds(CLIENT_A));
    lock(&vault.failing_deletes).clear();
    f.step += 31;
    f.poll();
    f.wait_for("clean re-add", |s, _| row(s, CLIENT_A).ready);
    assert!(!vault.holds(CLIENT_A));
    assert_eq!(f.fake.last_secret(CLIENT_A), Some(false));
    let old = row(&f.state, CLIENT_A).instance;
    f.session.desktop.imports.insert(
        CLIENT_A.into(),
        Config::new(CLIENT_A.into(), Some(SECRET_A_ROTATED.into())),
    );
    f.wait_for("fresh rotation", |s, _| {
        row(s, CLIENT_A).instance != old && row(s, CLIENT_A).ready
    });
    let count = vault.removes().len();
    f.restart();
    f.wait_for("fresh restart", |s, _| row(s, CLIENT_A).ready);
    assert_eq!(vault.removes().len(), count);
    assert_eq!(f.fake.last_secret(CLIENT_A), Some(true));
}

#[test]
fn a_removed_client_loses_only_its_own_secret_after_the_removal_is_saved() {
    let vault = FakeVault::default();
    vault.seed(CLIENT_A, Some(SECRET_A));
    vault.seed(CLIENT_B, Some(SECRET_B));
    let mut f = Fixture::start_with_vault(
        "clients-secrets-client-removed",
        saved_state(),
        Some(vault),
        |_| {},
    );
    recovered(&mut f);
    let builds_a = f.fake.builds(CLIENT_A);

    remove_studio_client(&mut f);

    // The deletion runs on the vault's own worker after the settings write, so wait for the
    // answer and the entry to be gone, not for the state.
    let vault = f.vault().clone();
    f.wait_for("the deleted secret", |_, _| {
        vault.removes().len() == 1 && !vault.holds(CLIENT_A)
    });

    assert_eq!(
        vault.removes(),
        [format!("remove {CLIENT_A}")],
        "only the removed client's secret is deleted"
    );
    assert!(
        !vault.holds(CLIENT_A),
        "the removed client leaves no secret behind"
    );
    assert_eq!(
        vault.ids(),
        [CLIENT_B.to_string()],
        "the peer keeps its own secret: {:?}",
        vault.ids()
    );
    assert_eq!(vault.has_secret(CLIENT_B), Some(true));
    assert_eq!(
        saved_list(&f),
        [CLIENT_B.to_string()],
        "the saved list no longer names the removed client"
    );
    assert_eq!(
        vault.saved_list_at_removal(),
        [(CLIENT_A.to_string(), false)],
        "the saved list changed before the secret was deleted"
    );
    no_secret_in_state(&f.state);

    f.restart();
    f.wait_for("the surviving client", |state, _| {
        row(state, CLIENT_B).ready
    });
    assert!(
        f.state
            .google_clients()
            .iter()
            .all(|client| client.id != CLIENT_A),
        "a restart cannot resurrect the removed client: {:?}",
        f.state.google_clients()
    );
    assert_eq!(
        f.fake.builds(CLIENT_A),
        builds_a,
        "a removed client is never built again, so its deleted secret is never asked for"
    );
    assert_eq!(
        f.fake.last_secret(CLIENT_B),
        Some(true),
        "the peer still starts from its own secret after the restart"
    );
    no_secret_in_state(&f.state);
}

#[test]
fn removing_an_account_keeps_its_clients_secret() {
    let vault = FakeVault::default();
    vault.seed(CLIENT_A, Some(SECRET_A));
    vault.seed(CLIENT_B, Some(SECRET_B));
    let mut f = Fixture::start_with_vault(
        "clients-secrets-account-removed",
        saved_state(),
        Some(vault),
        |_| {},
    );
    recovered(&mut f);
    let a = row(&f.state, CLIENT_A);

    f.state.dispatch(Action::RemoveClientAccount {
        client: CLIENT_A.to_string(),
        instance: a.instance,
        account: STUDIO.to_string(),
    });
    f.state.dispatch(Action::ConfirmRemoveAccount);
    f.wait_for("the confirmed account removal", |state, _| {
        state.account(STUDIO).is_none()
    });

    assert_eq!(
        f.fake.client(CLIENT_A).removals(),
        [STUDIO.to_string()],
        "the provider dropped exactly the named account"
    );
    // Nothing schedules a secret deletion, now or on a later turn.
    for _ in 0..3 {
        f.poll();
    }
    assert!(
        f.vault().removes().is_empty(),
        "an account removal is not a client removal: {:?}",
        f.vault().removes()
    );
    assert_eq!(
        f.vault().has_secret(CLIENT_A),
        Some(true),
        "the client keeps the secret its remaining accounts need"
    );
    assert_eq!(f.vault().has_secret(CLIENT_B), Some(true));
    assert!(
        f.state
            .google_clients()
            .iter()
            .any(|client| client.id == CLIENT_A),
        "the client itself stays: {:?}",
        f.state.google_clients()
    );
    assert!(
        f.state.account(STUDIO_TWO).is_some(),
        "its other account stays"
    );

    f.restart();
    f.wait_for("the retained client", |state, _| row(state, CLIENT_A).ready);
    assert_eq!(
        f.fake.last_secret(CLIENT_A),
        Some(true),
        "after the restart the retained client still has its secret"
    );
    assert!(
        f.state.account(STUDIO_TWO).is_some(),
        "the remaining account recovers"
    );
    no_secret_in_state(&f.state);
}

#[test]
fn a_session_without_a_vault_never_asks_for_a_secret() {
    let mut f = Fixture::start("clients-secrets-absent");
    recovered(&mut f);

    assert!(
        f.vault.is_none(),
        "the legacy fixture installs no vault at all"
    );
    assert!(
        f.fake.secret_builds(CLIENT_A).iter().all(|has| !has),
        "a session without a vault builds a client without a secret: {:?}",
        f.fake.secret_builds(CLIENT_A)
    );
    assert!(
        f.fake.secret_builds(CLIENT_B).iter().all(|has| !has),
        "and does the same for every other client"
    );
    assert_eq!(f.state.accounts.len(), 4, "no existing behaviour changed");
}
