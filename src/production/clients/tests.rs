//! Synthetic checks for the multi-client runtime. No credential, no live transport, no
//! network: every provider is a fake and every calendar read fails closed.
//!
//! Each test prepares its answers **before** the session starts, so a provider's first read
//! is deterministic and nothing depends on a thread's timing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use chrono::Local;
use shield_engine::sync::{Account as Identity, Failure, Request, SyncCache, Transport};

use super::Runtime;
use crate::google::{Cancel, ClientOwners, Config, Error, Provider};
use crate::state::{Account, Action, ClientCommand, Effect, State};

const A: &str = "100000000001-alpha.apps.googleusercontent.com";
const B: &str = "100000000002-beta.apps.googleusercontent.com";
const HOLD: &str = "synthetic-hold-marker";

#[test]
fn rejected_import_does_not_add_a_half_configured_client() {
    let mut runtime = Runtime {
        factory: Some(Box::new(|_, _, _| Err(Error::Storage))),
        ..Default::default()
    };
    let mut state = State::default();
    let mut imports = BTreeMap::from([(A.to_owned(), Config::new(A.into(), Some(HOLD.into())))]);
    runtime.poll(&mut state, &mut imports, true);
    assert!(state.settings.google_client_ids.is_empty());
    assert!(state.warnings.oauth_import.is_some());
}

#[test]
fn failed_builds_retry_on_their_deadline_only() {
    let (send, calls) = mpsc::channel();
    let mut runtime = Runtime {
        factory: Some(Box::new(move |_, _, _| {
            send.send(()).unwrap();
            Err(Error::Storage)
        })),
        ..Default::default()
    };
    let mut state = State::default();
    state.seed_google_clients_for_test(&[A], &[]);
    let deadline = state.now.timestamp() + super::RETRY_SECONDS;
    runtime.start(&mut state);
    for _ in 0..5 {
        runtime.poll(&mut state, &mut BTreeMap::new(), false);
    }
    assert_eq!(calls.try_iter().count(), 1);
    assert_eq!(runtime.next_wake(), Some(deadline));
    let row = state.google_client_mut(A).unwrap();
    assert!(!row.ready && row.status.is_some());
    state.now += chrono::Duration::seconds(super::RETRY_SECONDS);
    runtime.poll(&mut state, &mut BTreeMap::new(), false);
    assert_eq!(calls.try_iter().count(), 1);
}

/// A transport that never succeeds: these tests are about routing, not fetching.
struct NoRead;

impl Transport for NoRead {
    fn get(&mut self, _request: &Request) -> Result<String, Failure> {
        Err(Failure::Offline)
    }
}

/// What each synthetic provider answers, keyed by the client's public id.
#[derive(Default)]
struct Answers {
    inventories: Mutex<BTreeMap<String, Result<Vec<Identity>, Error>>>,
    /// How often each client read its inventory.
    recoveries: Mutex<BTreeMap<String, usize>>,
    connects: Mutex<BTreeMap<String, Result<Identity, Error>>>,
    started: Mutex<Vec<(String, Option<String>)>>,
    removals: Mutex<Vec<(String, String)>>,
    /// Clients whose next removal fails, and with which error.
    remove_errors: Mutex<BTreeMap<String, Error>>,
    stop_on_remove: Mutex<bool>,
    /// Clients whose sign-in waits for a cancellation.
    hold: Mutex<BTreeSet<String>>,
    entered: Mutex<Option<Sender<()>>>,
}

/// One client's fake provider.
struct Fake {
    id: String,
    answers: Arc<Answers>,
}

impl Provider for Fake {
    fn accounts(&self) -> Result<Vec<Identity>, Error> {
        *self
            .answers
            .recoveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(self.id.clone())
            .or_default() += 1;
        let inventories = self
            .answers
            .inventories
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match inventories.get(&self.id) {
            Some(Ok(rows)) => Ok(rows.clone()),
            Some(Err(error)) => Err(*error),
            None => Ok(Vec::new()),
        }
    }

    fn connect(
        &self,
        expected: Option<&str>,
        cancel: &Cancel,
        open: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Identity, Error> {
        self.answers
            .started
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((self.id.clone(), expected.map(str::to_owned)));
        open("https://accounts.example.test/authorize");
        if let Some(entered) = self
            .answers
            .entered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            let _ = entered.send(());
        }
        let held = self
            .answers
            .hold
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&self.id);
        while held && !cancel.is_cancelled() {
            std::thread::sleep(Duration::from_millis(2));
        }
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.answers
            .connects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&self.id)
            .cloned()
            .unwrap_or(Err(Error::Configuration))
    }

    fn remove(&self, account: &str) -> Result<(), Error> {
        let stop = *self.answers.stop_on_remove.lock().unwrap();
        assert!(!stop, "synthetic worker loss");
        if let Some(error) = self
            .answers
            .remove_errors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id)
        {
            return Err(error);
        }
        self.answers
            .removals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((self.id.clone(), account.to_owned()));
        if let Some(Ok(rows)) = self
            .answers
            .inventories
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&self.id)
        {
            rows.retain(|row| row.id != account);
        }
        Ok(())
    }

    fn transport(&self) -> Box<dyn Transport + Send> {
        Box::new(NoRead)
    }

    fn reconnect_required(&self) -> Vec<String> {
        Vec::new()
    }
}

/// One session's runtime over synthetic providers, with the event wake a host provides.
struct Harness {
    runtime: Runtime,
    state: State,
    imports: BTreeMap<String, Config>,
    answers: Arc<Answers>,
    woken: Receiver<()>,
    /// Seconds added to the wall clock on each poll, so a retry deadline is reachable.
    offset: i64,
}

impl Harness {
    fn new(clients: &[&str], bindings: &[(&str, &str)]) -> Self {
        Self::build(clients, bindings, |_| {})
    }

    /// Builds the session after `prepare` has fixed every provider's first answer.
    fn build(clients: &[&str], bindings: &[(&str, &str)], prepare: impl FnOnce(&Answers)) -> Self {
        let answers = Arc::new(Answers::default());
        prepare(&answers);
        let (wake, woken) = mpsc::channel();
        let path = cache_path();
        let shared = Arc::clone(&answers);
        let factory: super::Factory = Box::new(
            move |config: Config, _legacy: bool, _owners: ClientOwners| {
                let id = config.client_id().to_owned();
                let provider: Arc<dyn Provider> = Arc::new(Fake {
                    id,
                    answers: Arc::clone(&shared),
                });
                Ok((
                    crate::production::accounts::Runtime::new(provider, Arc::new(|_| true)),
                    crate::production::sync::Runtime::new(
                        Box::new(NoRead),
                        SyncCache::default(),
                        path.clone(),
                    ),
                ))
            },
        );
        let mut runtime = Runtime {
            factory: Some(factory),
            ..Runtime::default()
        };
        runtime.set_wake(Arc::new(move || {
            let _ = wake.send(());
        }));

        let mut state = State::default();
        state.seed_google_clients_for_test(clients, bindings);
        // A restored row is not ready: only a finished recovery may start a sign-in.
        for row in &mut state.edit.google_clients {
            row.ready = false;
        }
        state.accounts = bindings
            .iter()
            .map(|(account, _)| Account {
                id: (*account).to_owned(),
                display_name: (*account).to_owned(),
                // A synthetic marker, so a leak of account data would be visible.
                email: format!("{account}@{HOLD}.example"),
                enabled: true,
            })
            .collect();
        runtime.start(&mut state);
        Self {
            runtime,
            state,
            imports: BTreeMap::new(),
            answers,
            woken,
            offset: 0,
        }
    }

    fn recoveries(&self, client: &str) -> usize {
        self.answers
            .recoveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(client)
            .copied()
            .unwrap_or_default()
    }

    fn removals(&self) -> Vec<(String, String)> {
        self.answers
            .removals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn started(&self) -> Vec<(String, Option<String>)> {
        self.answers
            .started
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn poll(&mut self) -> bool {
        self.state.now = Local::now() + chrono::Duration::seconds(self.offset);
        self.runtime.poll(&mut self.state, &mut self.imports, false)
    }

    /// Polls on every wake until `done` holds, and fails with the last state.
    fn wait(&mut self, what: &str, mut done: impl FnMut(&State) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.poll();
            if done(&self.state) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let _ = self.woken.recv_timeout(left);
        }
        assert!(
            done(&self.state),
            "timed out waiting for {what}; clients={:?} accounts={:?}",
            self.state.google_clients(),
            self.state.accounts
        );
    }

    fn recovered(&mut self) {
        self.wait("every recovery to settle", |state| {
            state.google_clients().iter().all(|row| row.ready)
        });
    }

    fn row(&self, client: &str) -> crate::state::GoogleClient {
        self.state
            .google_clients()
            .into_iter()
            .find(|row| row.id == client)
            .expect("the client is saved")
    }

    fn instance(&self, client: &str) -> u64 {
        self.row(client).instance
    }

    fn ids(&self) -> Vec<String> {
        self.state
            .accounts
            .iter()
            .map(|account| account.id.clone())
            .collect()
    }
}

/// A cache path in a throwaway directory. Nothing is written: the gate stays closed.
fn cache_path() -> PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    std::env::temp_dir().join(format!(
        "meeting-shield-clients-{}-{unique}.json",
        std::process::id()
    ))
}

fn identity(id: &str) -> Identity {
    Identity {
        id: id.to_owned(),
        display_name: format!("Konto {id}"),
    }
}

fn rows(ids: &[&str]) -> Vec<Identity> {
    ids.iter().map(|id| identity(id)).collect()
}

#[test]
fn two_clients_publish_their_own_accounts_through_one_inventory() {
    let mut harness = Harness::build(&[A, B], &[("acct-a", A), ("acct-b", B)], |answers| {
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(A.to_owned(), Ok(rows(&["acct-a"])));
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(B.to_owned(), Ok(rows(&["acct-b"])));
    });
    harness.recovered();
    let mut ids = harness.ids();
    ids.sort();
    assert_eq!(ids, ["acct-a", "acct-b"]);
    assert_eq!(
        harness.state.account_client_id("acct-a"),
        Some(A),
        "each account keeps the client that owns it"
    );
    assert_eq!(harness.state.account_client_id("acct-b"), Some(B));
    assert!(harness.runtime.has_sync(), "both calendars joined");
    assert_eq!(harness.row(A).status, None);
    assert_eq!(harness.row(B).status, None);
}

#[test]
fn an_ambiguous_recovery_is_rejected_as_a_whole() {
    let mut harness = Harness::build(&[A, B], &[("acct-a", A), ("acct-solo", B)], |answers| {
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(A.to_owned(), Ok(rows(&["acct-a"])));
        // The second client reports an identity the person bound to the first.
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(B.to_owned(), Ok(rows(&["acct-a", "acct-solo"])));
    });
    harness.wait("the refused read", |state| {
        state
            .google_clients()
            .iter()
            .any(|row| row.id == B && row.status.is_some())
    });
    assert_eq!(
        harness.state.account_client_id("acct-a"),
        Some(A),
        "nothing transferred the identity"
    );
    assert_eq!(
        harness.ids(),
        ["acct-a", "acct-solo"],
        "a rejected read keeps the rows the person had"
    );
    assert_eq!(
        harness
            .state
            .account("acct-solo")
            .map(|account| account.display_name.clone()),
        Some("acct-solo".to_owned()),
        "no part of the ambiguous report reached the inventory"
    );
    assert_eq!(
        harness.row(B).status.as_deref(),
        Some(super::CONFLICT),
        "the refusal is visible on the client that reported it"
    );
    assert!(!harness.row(B).ready, "an ambiguous client cannot sign in");
    harness.wait("the healthy client", |state| {
        state
            .google_clients()
            .iter()
            .any(|row| row.id == A && row.ready)
    });
    assert_eq!(harness.row(A).status, None);
}

#[test]
fn a_failed_read_keeps_the_rows_and_does_not_ready_the_client() {
    let mut harness = Harness::build(&[A, B], &[("acct-a", A)], |answers| {
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(A.to_owned(), Ok(rows(&["acct-a"])));
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(B.to_owned(), Err(Error::Network));
    });
    harness.wait("the failed read", |state| {
        state
            .google_clients()
            .iter()
            .any(|row| row.id == B && row.status.is_some())
    });
    assert_eq!(
        harness.row(B).status.as_deref(),
        Some(super::OFFLINE),
        "a client-local failure is reported on its own row"
    );
    assert!(
        !harness.row(B).ready,
        "an unvalidated client cannot sign in"
    );
    harness.wait("the healthy client", |state| {
        state
            .google_clients()
            .iter()
            .any(|row| row.id == A && row.ready)
    });
    assert_eq!(harness.ids(), ["acct-a"], "the healthy row is untouched");
}

#[test]
fn a_cancelled_sign_in_ends_only_its_client() {
    let mut harness = Harness::build(&[A, B], &[], |answers| {
        answers
            .connects
            .lock()
            .unwrap()
            .insert(B.to_owned(), Ok(identity("acct-b")));
    });
    harness.recovered();
    harness
        .answers
        .hold
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(A.to_owned());
    let (entered, started) = mpsc::channel();
    *harness
        .answers
        .entered
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(entered);

    harness.state.dispatch(Action::AddAccountForClient {
        client: A.to_owned(),
        instance: harness.instance(A),
    });
    harness.poll();
    let attempt = harness
        .row(A)
        .attempt
        .expect("the row captures its attempt");
    started
        .recv_timeout(Duration::from_secs(5))
        .expect("the sign-in started");
    assert!(harness.row(A).connecting);

    harness.state.dispatch(Action::CancelClientConnect {
        client: A.to_owned(),
        instance: harness.instance(A),
        attempt,
    });
    harness.wait("the cancelled attempt", |state| {
        state
            .google_clients()
            .iter()
            .any(|row| row.id == A && !row.connecting && row.status.is_some())
    });
    assert_eq!(harness.row(A).status.as_deref(), Some(super::CANCELLED));
    assert_eq!(harness.row(A).attempt, None);
    assert_eq!(harness.row(B).status, None, "the other client is untouched");
    assert!(harness.row(B).ready);

    // The second client still signs in, and its account is bound to it.
    harness.state.dispatch(Action::AddAccountForClient {
        client: B.to_owned(),
        instance: harness.instance(B),
    });
    harness.wait("the other client's sign-in", |state| {
        state.accounts.iter().any(|account| account.id == "acct-b")
    });
    assert_eq!(harness.state.account_client_id("acct-b"), Some(B));
    assert_eq!(harness.row(B).status, None);
    assert_eq!(harness.started().len(), 2, "one sign-in per client");
}

#[test]
fn a_conflicting_sign_in_is_refused_with_safe_feedback() {
    let mut harness = Harness::build(&[A, B], &[], |answers| {
        answers
            .connects
            .lock()
            .unwrap()
            .insert(A.to_owned(), Err(Error::Conflict));
    });
    harness.recovered();
    harness.state.dispatch(Action::AddAccountForClient {
        client: A.to_owned(),
        instance: harness.instance(A),
    });
    harness.wait("the refused sign-in", |state| {
        state
            .google_clients()
            .iter()
            .any(|row| row.id == A && row.status.is_some())
    });
    assert_eq!(harness.row(A).status.as_deref(), Some(super::CONFLICT));
    let report = crate::diagnostics::report(&harness.state);
    assert!(report.contains("event=client_recovery result=ok"));
    assert!(report.contains("event=authentication result=conflict"));
    assert!(!harness.row(A).connecting);
    assert!(harness.state.accounts.is_empty(), "nothing was adopted");
    assert_eq!(harness.row(B).status, None);
    assert!(!format!("{:?}", harness.state).contains(HOLD));
}

#[test]
fn a_new_import_waits_for_durable_storage_and_rejects_overlapping_rotation() {
    struct Held {
        entered: Sender<()>,
        release: Mutex<Receiver<()>>,
    }
    impl crate::google::ClientSecrets for Held {
        fn load(&self, _: &str) -> Result<Option<Config>, Error> {
            Ok(None)
        }
        fn save(&self, config: &Config) -> Result<(), Error> {
            assert_eq!(config.client_id(), A);
            self.entered.send(()).unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            Ok(())
        }
        fn remove(&self, _: &str) -> Result<(), Error> {
            Err(Error::Storage)
        }
    }
    let mut h = Harness::new(&[], &[]);
    let (entered, started) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    h.runtime.secrets = Some(Arc::new(Held {
        entered,
        release: Mutex::new(wait),
    }));
    let import = || Config::new(A.into(), Some(HOLD.into()));
    h.imports.insert(A.into(), import());
    h.runtime.poll(&mut h.state, &mut h.imports, true);
    h.woken.recv_timeout(Duration::from_secs(5)).unwrap();
    h.runtime.poll(&mut h.state, &mut h.imports, true);
    assert!(started.try_recv().is_err());
    h.runtime.settings_result(&mut h.state, true);
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(h.state.google_clients().is_empty());
    assert_eq!(h.recoveries(A), 0);
    h.imports.insert(A.into(), import());
    h.runtime.poll(&mut h.state, &mut h.imports, true);
    let queued = !h.imports.is_empty();
    h.state.preview = crate::state::Preview::Alert;
    release.send(()).unwrap();
    h.woken.recv_timeout(Duration::from_secs(5)).unwrap();
    h.runtime.poll(&mut h.state, &mut h.imports, true);
    assert!(h.state.google_clients().is_empty());
    assert!(!h.runtime.clients.contains_key(A));
    assert_ne!(
        h.state.warnings.oauth_import.as_deref(),
        Some(super::IMPORT_APPLIED)
    );
    h.state.preview = crate::state::Preview::Off;
    h.runtime.poll(&mut h.state, &mut h.imports, true);
    assert!(h.state.google_client_mut(A).is_some());
    assert!(!h.runtime.clients.contains_key(A));
    h.runtime.settings_result(&mut h.state, false);
    assert!(!h.runtime.clients.contains_key(A));
    assert_ne!(
        h.state.warnings.oauth_import.as_deref(),
        Some(super::IMPORT_APPLIED)
    );
    h.runtime.settings_result(&mut h.state, true);
    assert!(
        !queued,
        "a second file cannot silently replace the pending import"
    );
    h.wait("first import", |state| {
        state.google_clients().iter().any(|row| row.ready)
    });
    assert_eq!(h.recoveries(A), 1);
    assert_eq!(
        h.state.warnings.oauth_import.as_deref(),
        Some(super::IMPORT_APPLIED)
    );

    // While a renewal is being stored, its own row offers no second file.
    assert!(!h.row(A).importing);
    h.imports.insert(A.into(), import());
    h.runtime.poll(&mut h.state, &mut h.imports, true);
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(h.row(A).importing);
    h.state.dispatch(Action::ReimportGoogleClientJson {
        client: A.into(),
        instance: h.instance(A),
    });
    assert!(h.state.take_client_commands().is_empty());
    release.send(()).unwrap();
    h.wait("renewal", |state| {
        state
            .google_clients()
            .iter()
            .any(|row| row.ready && !row.importing)
    });
    assert!(!format!("{:?}", h.state).contains(HOLD));
}

#[test]
fn an_import_replaces_only_the_client_it_names() {
    let mut harness = Harness::new(&[A, B], &[]);
    harness.recovered();
    let before = (harness.instance(A), harness.instance(B));
    let recoveries = (harness.recoveries(A), harness.recoveries(B));
    harness.imports.insert(
        A.to_owned(),
        Config::new(A.to_owned(), Some(HOLD.to_owned())),
    );

    harness.poll();
    assert!(
        harness.imports.is_empty(),
        "a consumed file is dropped: {:?}",
        harness.imports.keys().collect::<Vec<_>>()
    );
    assert_ne!(
        harness.instance(A),
        before.0,
        "the reconfigured client gets a new instance key"
    );
    assert_eq!(
        harness.instance(B),
        before.1,
        "the other client's controls stay valid"
    );
    harness.recovered();
    assert_eq!(
        harness.recoveries(A),
        recoveries.0 + 1,
        "only the named client reads its inventory again"
    );
    assert_eq!(harness.recoveries(B), recoveries.1);
    assert!(!format!("{:?}", harness.state).contains(HOLD));
    assert!(
        harness
            .state
            .warnings
            .oauth_import
            .as_deref()
            .is_some_and(|message| !message.contains(HOLD)),
        "feedback never carries the secret"
    );
}

#[test]
fn a_removed_client_is_retired_and_its_import_cannot_bring_it_back() {
    let mut harness = Harness::build(&[A, B], &[("acct-b", B)], |answers| {
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(B.to_owned(), Ok(rows(&["acct-b"])));
    });
    harness.recovered();
    let instance = harness.instance(A);
    // The empty client is removed through the reducer, exactly as the surface does it.
    harness.state.dispatch(Action::RemoveGoogleClient {
        client: A.to_owned(),
        instance,
    });
    harness.state.dispatch(Action::ConfirmRemoveGoogleClient {
        client: A.to_owned(),
        instance,
    });
    assert_eq!(harness.state.settings.google_client_ids, [B.to_owned()]);
    harness.imports.insert(
        A.to_owned(),
        Config::new(A.to_owned(), Some(HOLD.to_owned())),
    );

    harness.poll();
    assert!(
        harness.imports.is_empty(),
        "a file for a removed client is discarded"
    );
    assert_eq!(
        harness.state.settings.google_client_ids,
        [B.to_owned()],
        "nothing resurrected the client"
    );
    assert!(harness.row(B).ready, "the surviving client still works");
    assert_eq!(harness.ids(), ["acct-b"]);
}

#[test]
fn a_stale_command_never_reaches_a_client() {
    let mut harness = Harness::new(&[A, B], &[]);
    harness.recovered();
    harness
        .state
        .edit
        .client_commands
        .push(ClientCommand::Connect {
            client: A.to_owned(),
            instance: harness.instance(A) + 7,
            attempt: 1,
            account: None,
        });
    harness.poll();
    assert!(
        harness.state.edit.client_commands.is_empty(),
        "a stale command is dropped, not queued forever"
    );
    assert!(harness.started().is_empty(), "no provider saw the request");
    assert!(!harness.row(A).connecting);
    assert_eq!(harness.row(A).status, None);
}

#[test]
fn a_paused_account_stays_paused_across_a_peers_sign_in_and_removal() {
    let mut harness = Harness::build(&[A, B], &[("acct-a", A)], |answers| {
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(A.to_owned(), Ok(rows(&["acct-a"])));
        answers
            .connects
            .lock()
            .unwrap()
            .insert(B.to_owned(), Ok(identity("acct-b")));
    });
    harness.recovered();
    harness.state.dispatch(Action::SetAccountEnabled {
        account: "acct-a".to_owned(),
        enabled: false,
    });
    assert_eq!(
        harness
            .state
            .account("acct-a")
            .map(|account| account.enabled),
        Some(false)
    );

    // A peer signs in: its own publication must not re-apply this account's old state.
    harness.state.dispatch(Action::AddAccountForClient {
        client: B.to_owned(),
        instance: harness.instance(B),
    });
    harness.wait("the peer sign-in", |state| {
        state.accounts.iter().any(|account| account.id == "acct-b")
    });
    assert_eq!(
        harness
            .state
            .account("acct-a")
            .map(|account| account.enabled),
        Some(false),
        "a peer's sign-in keeps the live pause"
    );

    // A peer removes an account: that publication must not either.
    let instance = harness.instance(B);
    harness.state.dispatch(Action::RemoveClientAccount {
        client: B.to_owned(),
        instance,
        account: "acct-b".to_owned(),
    });
    harness.state.dispatch(Action::ConfirmRemoveAccount);
    harness.wait("the peer removal", |state| {
        !state.accounts.iter().any(|account| account.id == "acct-b")
    });
    assert_eq!(
        harness
            .state
            .account("acct-a")
            .map(|account| account.enabled),
        Some(false),
        "a peer's removal keeps the live pause"
    );
    assert_eq!(
        harness.state.account_client_id("acct-a"),
        Some(A),
        "the pause changes no ownership"
    );
}

#[test]
fn a_confirmed_removal_drops_exactly_that_account_once() {
    let mut harness = Harness::build(&[A, B], &[("acct-a", A), ("acct-b", B)], |answers| {
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(A.to_owned(), Ok(rows(&["acct-a"])));
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(B.to_owned(), Ok(rows(&["acct-b"])));
    });
    harness.recovered();
    let instance = harness.instance(A);
    harness.state.dispatch(Action::RemoveClientAccount {
        client: A.to_owned(),
        instance,
        account: "acct-a".to_owned(),
    });
    harness.state.dispatch(Action::ConfirmRemoveAccount);
    harness.wait("the confirmed removal", |state| {
        !state.accounts.iter().any(|account| account.id == "acct-a")
    });
    assert_eq!(harness.ids(), ["acct-b"], "the other client kept its row");
    assert_eq!(
        harness.state.account_client_id("acct-a"),
        None,
        "the binding left with the account"
    );
    assert_eq!(
        harness.removals(),
        [(A.to_owned(), "acct-a".to_owned())],
        "exactly one provider removal, never a second through a legacy effect"
    );
    assert_eq!(harness.row(B).status, None);
    assert_eq!(harness.row(A).status, None);
}

#[test]
fn a_second_removal_after_worker_loss_is_refused_once() {
    let mut harness = Harness::build(&[A], &[("acct-a", A)], |answers| {
        *answers.stop_on_remove.lock().unwrap() = true;
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(A.into(), Ok(rows(&["acct-a"])));
    });
    harness.recovered();
    let instance = harness.instance(A);
    for attempt in 0..2 {
        harness.state.dispatch(Action::RemoveClientAccount {
            client: A.into(),
            instance,
            account: "acct-a".into(),
        });
        harness.state.dispatch(Action::ConfirmRemoveAccount);
        harness.runtime.drain_commands(&mut harness.state);
        if attempt == 0 {
            let completion = harness
                .runtime
                .clients
                .get_mut(A)
                .unwrap()
                .accounts
                .settle()
                .unwrap();
            let now = harness.state.now.timestamp();
            harness
                .runtime
                .complete(&mut harness.state, A, completion, now);
        }
        assert_eq!(harness.row(A).status.as_deref(), Some(super::REMOVE_FAILED));
        harness.state.google_client_mut(A).unwrap().status = None;
        assert!(harness.state.edit.client_commands.is_empty());
        assert_eq!(harness.ids(), ["acct-a"]);
    }
}

#[test]
fn a_failed_removal_keeps_the_account_and_says_so() {
    let mut harness = Harness::build(&[A], &[("acct-a", A)], |answers| {
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(A.to_owned(), Ok(rows(&["acct-a"])));
        answers
            .remove_errors
            .lock()
            .unwrap()
            .insert(A.to_owned(), Error::Storage);
    });
    harness.recovered();
    let instance = harness.instance(A);
    harness.state.dispatch(Action::RemoveClientAccount {
        client: A.to_owned(),
        instance,
        account: "acct-a".to_owned(),
    });
    harness.state.dispatch(Action::ConfirmRemoveAccount);
    harness.wait("the refused removal", |state| {
        state
            .google_clients()
            .iter()
            .any(|row| row.id == A && row.status.is_some())
    });
    assert_eq!(harness.ids(), ["acct-a"], "a failed removal keeps the row");
    assert_eq!(
        harness.state.account_client_id("acct-a"),
        Some(A),
        "the binding survives a failed removal"
    );
    assert_eq!(harness.row(A).status.as_deref(), Some(super::REMOVE_FAILED));
    assert!(harness.removals().is_empty());
}

#[test]
fn a_client_that_never_recovers_is_retried_without_blocking_the_other() {
    let mut harness = Harness::build(&[A, B], &[("acct-a", A)], |answers| {
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(A.to_owned(), Ok(rows(&["acct-a"])));
        answers
            .inventories
            .lock()
            .unwrap()
            .insert(B.to_owned(), Err(Error::Network));
    });
    harness.wait("the failed read", |state| {
        state
            .google_clients()
            .iter()
            .any(|row| row.id == B && row.status.is_some())
    });
    let first = harness.recoveries(B);
    harness
        .answers
        .inventories
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(B.to_owned(), Ok(Vec::new()));
    harness.offset = super::RETRY_SECONDS + 1;
    harness.wait("the retry", |state| {
        state
            .google_clients()
            .iter()
            .any(|row| row.id == B && row.ready)
    });
    assert!(harness.recoveries(B) > first);
    assert_eq!(
        harness.row(B).status,
        None,
        "a successful read clears the line"
    );
    assert_eq!(
        harness.ids(),
        ["acct-a"],
        "the other client never lost its row"
    );
}

/// A store that keeps nothing: these tests never persist.
struct NullStore;

impl crate::production::Persistence for NullStore {
    fn load(&self, _state: &mut State) -> Result<(), String> {
        Ok(())
    }

    fn save(&self, _state: &State) -> Result<(), String> {
        Ok(())
    }
}

/// A session whose live clients are attached by factory name only.
fn session() -> crate::production::Session {
    use crate::native::notifications::Notifications;
    use crate::native::preview;
    let services = crate::production::Services::with_parts(
        Box::new(preview::Environment::new()),
        Box::new(preview::Runner::new()),
        Box::new(preview::LoginItem::default()),
        Notifications::with_poster(preview::Poster::default()),
        Box::new(NullStore),
    );
    let mut session = crate::production::Session::with_services(services);
    // Presence is the whole contract here: no client is ever built.
    session.clients.factory = Some(Box::new(|_, _, _| Err(Error::Configuration)));
    session
}

#[test]
fn a_legacy_account_effect_never_routes_through_a_live_client() {
    let mut session = session();
    let mut state = State::default();
    state.seed_google_clients_for_test(&[A], &[]);
    state.effects.push(Effect::RemoveAccount("acct-a".into()));
    state
        .effects
        .push(Effect::ReconnectAccount("acct-a".into()));
    state.effects.push(Effect::CancelConnect);
    assert!(!session.poll_accounts(&mut state));
    assert!(
        !state.effects.iter().any(|effect| matches!(
            effect,
            Effect::RemoveAccount(_) | Effect::ReconnectAccount(_) | Effect::CancelConnect
        )),
        "a request without a validated client target is dropped: {:?}",
        state.effects
    );
}

#[test]
fn a_legacy_reconnect_effect_is_dropped_quietly() {
    let mut session = session();
    let mut state = State::default();
    state.seed_google_clients_for_test(&[A], &[]);
    state.effects.push(Effect::Reconnect);
    assert!(!session.poll_accounts(&mut state));
    assert!(state.effects.is_empty());
    assert_eq!(
        state.warnings.status, None,
        "a background status is never invented for a click that went to its own client"
    );
}

#[test]
fn an_inert_runtime_ignores_every_request() {
    let mut runtime = Runtime::default();
    let mut state = State::default();
    state.seed_google_clients_for_test(&[A], &[]);
    let mut imports = BTreeMap::new();
    runtime.start(&mut state);
    assert!(!runtime.active());
    assert!(!runtime.poll(&mut state, &mut imports, false));
    assert!(!runtime.has_sync());
    assert_eq!(runtime.next_wake(), None);
    assert!(!runtime.outlook(&state).sync_available);
}
