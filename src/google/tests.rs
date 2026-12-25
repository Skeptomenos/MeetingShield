use super::*;
use std::collections::VecDeque;

#[derive(Default)]
struct Fake {
    exchange_reply: Mutex<Option<Issued>>,
    records: Mutex<Inventory>,
    reads: Mutex<VecDeque<Result<String, ReadError>>>,
    refreshes: Mutex<VecDeque<Result<Issued, Error>>>,
    on_refresh: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    on_exchange: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    on_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    cancel_during_save: Mutex<Option<Cancel>>,
    fail_save: AtomicBool,
}
impl Store for Arc<Fake> {
    fn load(&self) -> Result<Inventory, Error> {
        Ok(self.records.lock().unwrap().clone())
    }
    fn save(&self, tokens: &Inventory) -> Result<(), Error> {
        if let Some(cancel) = self.cancel_during_save.lock().unwrap().take() {
            cancel.cancel();
        }
        if self.fail_save.load(Ordering::Relaxed) {
            return Err(Error::Storage);
        }
        *self.records.lock().unwrap() = tokens.clone();
        Ok(())
    }
}
fn issued() -> Issued {
    Issued {
        access: "synthetic".into(),
        refresh: Some("fixture".into()),
        expires_in: 3600,
        scope: None,
    }
}
impl Api for Arc<Fake> {
    fn exchange(&self, _: &Config, _: oauth::Grant) -> Result<Issued, Error> {
        let hook = self.on_exchange.lock().unwrap().take();
        if let Some(run) = hook {
            run();
        }
        Ok(self
            .exchange_reply
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(issued))
    }
    fn refresh(&self, _: &Config, _: &str) -> Result<Issued, Failure> {
        if let Some(run) = self.on_refresh.lock().unwrap().take() {
            run()
        }
        self.refreshes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap()
            .map_err(access_failure)
    }
    fn get(&self, _: &str, _: &Url) -> Result<String, ReadError> {
        let result = self.reads.lock().unwrap().pop_front().unwrap();
        let hook = self.on_read.lock().unwrap().take();
        if let Some(run) = hook {
            run();
        }
        result
    }
}
fn setup() -> (Google, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    let provider = Google::with(
        Config::new("fixture".into(), None),
        Box::new(fake.clone()),
        Box::new(fake.clone()),
    );
    (provider, fake)
}

pub(crate) fn expired_google(
    config: Config,
    legacy: bool,
    owners: ClientOwners,
    id: &str,
) -> Result<Google, Error> {
    let fake = Arc::new(Fake::default());
    fake.records.lock().unwrap().insert(
        id.into(),
        Token {
            account: Account {
                id: id.into(),
                display_name: "Synthetic".into(),
            },
            access: "synthetic-expired".into(),
            refresh: "synthetic-private".into(),
            expires_at: now() - 60,
            scope: oauth::SCOPES.join(" "),
        },
    );
    Google::assemble(
        config,
        legacy,
        owners,
        Box::new(http::tests::rejected_refresh()),
        move |_, _| Box::new(fake),
    )
}
fn grant() -> Result<oauth::Grant, Error> {
    Ok(oauth::Grant {
        code: String::new(),
        verifier: String::new(),
        redirect_uri: String::new(),
    })
}
fn login(g: &Google, f: &Fake, id: &str) -> Result<Account, Error> {
    f.reads.lock().unwrap().push_back(Ok(
        r#"{"items":[{"id":"shared","summary":"Shared"},{"id":"a","summary":"A","primary":true}]}"#
            .into(),
    ));
    g.sign_in(Some(id), &Cancel::default(), grant)
}
fn request() -> Request {
    Request {
        account: "a".into(),
        url: Url::parse("https://example.invalid").unwrap(),
    }
}

#[test]
fn cancellation_inside_save_preserves_the_storage_outcome() {
    for expected in [None, Some("a")] {
        for fail in [false, true] {
            let (g, f) = setup();
            if expected.is_some() {
                login(&g, &f, "a").unwrap();
                g.state().unwrap().reconnect.insert("a".into());
            }
            let cancel = Cancel::default();
            *f.cancel_during_save.lock().unwrap() = Some(cancel.clone());
            f.fail_save.store(fail, Ordering::Relaxed);
            f.reads.lock().unwrap().push_back(Ok(
                r#"{"items":[{"id":"a","summary":"Updated","primary":true}]}"#.into(),
            ));
            let before = g.accounts().unwrap();
            let result = g.sign_in(expected, &cancel, grant);
            assert!(cancel.is_cancelled());
            if fail {
                assert_eq!(result, Err(Error::Storage));
                assert_eq!(g.accounts().unwrap(), before);
                assert_eq!(
                    g.reconnect_required().len(),
                    usize::from(expected.is_some())
                );
            } else {
                let account = result.unwrap();
                assert_eq!(account.display_name, "Updated");
                assert_eq!(g.accounts().unwrap(), vec![account]);
                assert!(g.reconnect_required().is_empty());
            }
        }
    }
}

#[test]
fn retry_can_replace_cancelled_attempt_before_browser_returns() {
    let (g, f) = setup();
    let cancel = Cancel::default();
    let result = g.sign_in(None, &cancel, || {
        cancel.cancel();
        login(&g, &f, "a").unwrap();
        grant()
    });
    assert_eq!(result, Err(Error::Cancelled));
    assert_eq!(g.accounts().unwrap().len(), 1);
}

#[test]
fn cancel_releases_account_worker_before_exchange_returns() {
    retry_while_blocked(false);
}

#[test]
fn cancel_releases_account_worker_before_identity_returns() {
    retry_while_blocked(true);
}

fn retry_while_blocked(identity: bool) {
    use std::{sync::mpsc, time::Duration};
    let (g, f) = setup();
    let (entered, waiting) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let (done, result) = mpsc::channel();
    let hook = if identity {
        f.reads.lock().unwrap().push_back(Ok(
            r#"{"items":[{"id":"old","summary":"Old","primary":true}]}"#.into(),
        ));
        &f.on_read
    } else {
        &f.on_exchange
    };
    *hook.lock().unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        let _ = blocked.recv();
    }));
    let cancel = Cancel::default();
    let attempt = cancel.clone();
    let provider = g.clone();
    let worker = std::thread::spawn(move || {
        let _ = done.send(provider.sign_in(None, &attempt, grant));
    });
    let limit = Duration::from_secs(2);
    waiting.recv_timeout(limit).unwrap();
    assert_eq!(g.sign_in(None, &Cancel::default(), grant), Err(Error::Busy));
    cancel.cancel();
    assert_eq!(result.recv_timeout(limit).unwrap(), Err(Error::Cancelled));
    worker.join().unwrap();
    let account = login(&g, &f, "a").unwrap();
    release.send(()).unwrap();
    assert_eq!(g.accounts().unwrap(), vec![account]);
}
#[test]
fn identity_is_primary_and_mismatch_or_failed_save_preserves_inventory() {
    let (g, f) = setup();
    assert_eq!(login(&g, &f, "shared"), Err(Error::AccountMismatch));
    assert!(g.accounts().unwrap().is_empty());
    let account = login(&g, &f, "a").unwrap();
    assert_eq!(account.display_name, "A");
    f.fail_save.store(true, Ordering::Relaxed);
    assert_eq!(g.remove("a"), Err(Error::Storage));
    assert_eq!(g.accounts().unwrap(), vec![account]);
}
#[test]
fn missing_primary_never_binds_a_shared_calendar() {
    let (g, f) = setup();
    f.reads.lock().unwrap().push_back(Ok(
        r#"{"items":[{"id":"shared","summary":"Shared"}]}"#.into()
    ));
    assert_eq!(
        g.sign_in(None, &Cancel::default(), grant),
        Err(Error::InvalidResponse)
    );
    assert!(g.accounts().unwrap().is_empty());
}
#[test]
fn removal_during_sign_in_or_refresh_cannot_resurrect_a_record() {
    let (g, f) = setup();
    login(&g, &f, "a").unwrap();
    f.reads.lock().unwrap().push_back(Ok(
        r#"{"items":[{"id":"a","summary":"A","primary":true}]}"#.into()
    ));
    assert_eq!(
        g.sign_in(None, &Cancel::default(), || {
            g.remove("a")?;
            grant()
        }),
        Err(Error::Cancelled)
    );
    assert!(g.accounts().unwrap().is_empty());
    login(&g, &f, "a").unwrap();
    f.records.lock().unwrap().get_mut("a").unwrap().expires_at = 0;
    let other = g.clone();
    *f.on_refresh.lock().unwrap() = Some(Box::new(move || other.remove("a").unwrap()));
    f.refreshes.lock().unwrap().push_back(Ok(issued()));
    assert!(g.transport().get(&request()).is_err());
    assert!(g.accounts().unwrap().is_empty());
}
#[test]
fn unauthorized_retries_once_preserves_refresh_and_flags_only_affected_account() {
    let (g, f) = setup();
    login(&g, &f, "a").unwrap();
    f.reads
        .lock()
        .unwrap()
        .extend([Err(ReadError::Unauthorized), Err(ReadError::Unauthorized)]);
    f.refreshes.lock().unwrap().push_back(Ok(Issued {
        refresh: None,
        ..issued()
    }));
    assert_eq!(g.transport().get(&request()), Err(Failure::Reconnect));
    assert_eq!(g.reconnect_required(), ["a"]);
    assert!(!f.records.lock().unwrap()["a"].refresh.is_empty());
    login(&g, &f, "a").unwrap();
    assert!(g.reconnect_required().is_empty());
}
#[test]
fn provider_failures_reach_the_display_without_raw_data() {
    for (failure, label) in [
        (Failure::Configuration, "Zugangsdaten"),
        (
            Failure::Http {
                status: 403,
                rate_limited: false,
            },
            "Kalenderrechte",
        ),
    ] {
        let (g, f) = setup();
        login(&g, &f, "a").unwrap();
        if failure == Failure::Configuration {
            assert!(!g.0.config.has_secret());
            f.records.lock().unwrap().get_mut("a").unwrap().expires_at = 0;
            f.refreshes
                .lock()
                .unwrap()
                .push_back(Err(Error::Configuration));
        } else {
            f.reads
                .lock()
                .unwrap()
                .push_back(Err(ReadError::Failed(failure)));
        }
        let mut state = crate::demo::state();
        state.accounts.truncate(1);
        state.accounts[0].id = "a".into();
        state.accounts[0].enabled = true;
        state.calendars.clear();
        let mut runtime = crate::production::sync::Runtime::new(
            g.transport(),
            Default::default(),
            Default::default(),
        );
        runtime.set_writes_allowed(false);
        let (tx, rx) = mpsc::channel();
        runtime.set_completion_wake(Arc::new(move || {
            let _ = tx.send(());
        }));
        runtime.request(&state);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        runtime.poll(&mut state);
        assert_eq!(state.diagnostics.failure("a"), Some(failure));
        let text = crate::diagnostics::account_lines(&state, "a").join(" ");
        assert!(text.contains(label), "{text}");
        assert!(!crate::diagnostics::report(&state).contains("synthetic"));
    }
}

#[test]
fn fresh_consent_repairs_an_invalid_prior_scope_when_google_omits_scope() {
    let (g, f) = setup();
    login(&g, &f, "a").unwrap();
    f.records.lock().unwrap().get_mut("a").unwrap().scope = "unverified".into();
    g.accounts().unwrap();
    assert_eq!(g.reconnect_required(), ["a"]);
    *f.exchange_reply.lock().unwrap() = Some(Issued {
        refresh: Some("fresh-synthetic".into()),
        ..issued()
    });
    login(&g, &f, "a").unwrap();
    assert!(g.reconnect_required().is_empty());
    let inventory = f.load().unwrap();
    assert_eq!(inventory["a"].scope, oauth::SCOPES.join(" "));
    assert!(inventory["a"].refresh == "fresh-synthetic");
}

#[test]
fn fresh_consent_never_relabels_an_unverified_refresh_token() {
    for scope in [None, Some(oauth::SCOPES.join(" "))] {
        let (g, f) = setup();
        login(&g, &f, "a").unwrap();
        f.records.lock().unwrap().get_mut("a").unwrap().scope = "unverified".into();
        g.accounts().unwrap();
        *f.exchange_reply.lock().unwrap() = Some(Issued {
            scope,
            refresh: None,
            ..issued()
        });
        assert_eq!(login(&g, &f, "a").err(), Some(Error::Reconnect));
        assert_eq!(f.load().unwrap()["a"].scope, "unverified");
        assert_eq!(g.reconnect_required(), ["a"]);
    }
}

#[test]
fn omitted_exchange_refresh_token_requires_a_still_verified_grant() {
    for rejected in [false, true] {
        let (g, f) = setup();
        login(&g, &f, "a").unwrap();
        if rejected {
            g.state().unwrap().reconnect.insert("a".into());
        }
        *f.exchange_reply.lock().unwrap() = Some(Issued {
            refresh: None,
            ..issued()
        });
        assert_eq!(
            login(&g, &f, "a").err(),
            rejected.then_some(Error::Reconnect)
        );
        assert!(f.load().unwrap()["a"].refresh == "fixture");
    }
}

#[test]
fn explicit_invalid_grants_cannot_replace_verified_credentials() {
    for refresh in [false, true] {
        let (g, f) = setup();
        login(&g, &f, "a").unwrap();
        let invalid = Issued {
            scope: Some(format!("{} extra", oauth::SCOPES.join(" "))),
            refresh: Some("unexpected".into()),
            ..issued()
        };
        if refresh {
            f.records.lock().unwrap().get_mut("a").unwrap().expires_at = 0;
            f.refreshes.lock().unwrap().push_back(Ok(invalid));
            assert_eq!(g.transport().get(&request()), Err(Failure::Reconnect));
        } else {
            *f.exchange_reply.lock().unwrap() = Some(invalid);
            assert_eq!(login(&g, &f, "a").err(), Some(Error::Reconnect));
        }
        let inventory = f.load().unwrap();
        assert_eq!(inventory["a"].scope, oauth::SCOPES.join(" "));
        assert!(inventory["a"].refresh == "fixture");
    }
}

#[test]
fn omitted_refresh_scope_preserves_the_verified_grant() {
    let (g, f) = setup();
    login(&g, &f, "a").unwrap();
    let scope = oauth::SCOPES
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" ");
    {
        let mut records = f.records.lock().unwrap();
        let token = records.get_mut("a").unwrap();
        token.scope = scope.clone();
        token.expires_at = 0;
    }
    f.refreshes.lock().unwrap().push_back(Ok(issued()));
    f.reads.lock().unwrap().push_back(Ok("ok".into()));
    assert!(g.transport().get(&request()).is_ok());
    assert_eq!(f.records.lock().unwrap()["a"].scope, scope);
}

#[test]
fn transient_refresh_failure_recovers_and_revocation_is_scoped() {
    let (g, f) = setup();
    login(&g, &f, "a").unwrap();
    let mut second = f.load().unwrap()["a"].clone();
    second.account.id = "b".into();
    f.records.lock().unwrap().insert("b".into(), second);
    f.records.lock().unwrap().get_mut("a").unwrap().expires_at = 0;
    f.refreshes
        .lock()
        .unwrap()
        .extend([Err(Error::Network), Err(Error::Reconnect)]);
    let mut transport = g.transport();
    assert_eq!(transport.get(&request()), Err(Failure::Network));
    assert!(g.reconnect_required().is_empty());
    assert_eq!(transport.get(&request()), Err(Failure::Reconnect));
    assert_eq!(g.reconnect_required(), ["a"]);
    g.remove("a").unwrap();
    assert!(g.reconnect_required().is_empty());
    f.reads.lock().unwrap().push_back(Ok("ok".into()));
    assert_eq!(
        transport
            .get(&Request {
                account: "b".into(),
                ..request()
            })
            .unwrap(),
        "ok"
    );
}
#[test]
fn incomplete_or_expanded_consent_is_rejected() {
    for scope in [
        "",
        oauth::SCOPES[0],
        oauth::SCOPES[1],
        &format!("{} extra", oauth::SCOPES.join(" ")),
    ] {
        assert_eq!(check_scope(scope), Err(Error::Reconnect));
    }
    assert_eq!(check_scope(&oauth::SCOPES.join(" ")), Ok(()));
}

// Several desktop clients, one process: one Google identity has one owner.

use std::sync::mpsc;

/// A credential as this provider stores it, valid and unexpired.
fn token(account: &str) -> Token {
    Token {
        account: self_account(account),
        access: format!("access-{account}"),
        refresh: format!("refresh-{account}"),
        expires_at: 4_000_000_000,
        scope: oauth::SCOPES.join(" "),
    }
}

/// An identity as a sign-in publishes it from the primary calendar.
fn self_account(account: &str) -> Account {
    Account {
        id: account.into(),
        display_name: "Account".into(),
    }
}

fn inventory_of(tokens: &[Token]) -> Inventory {
    tokens
        .iter()
        .map(|token| (token.account.id.clone(), token.clone()))
        .collect()
}

/// One identity read: a shared calendar and the primary calendar of `account`.
fn identity_payload(account: &str) -> String {
    format!(
        r#"{{"items":[{{"id":"shared","summary":"Shared"}},{{"id":"{account}","summary":"Account","primary":true}}]}}"#
    )
}

fn request_of(account: &str) -> Request {
    Request {
        account: account.into(),
        ..request()
    }
}

/// A provider for one named client, with injected transport and storage.
///
/// The scoped constructor: a registry the runtime seeds, so every identity must have an
/// explicit owner before this client serves it.
fn built(
    client: &str,
    legacy: bool,
    owners: &ClientOwners,
    api: &Arc<Fake>,
    store: impl FnOnce(bool, &str) -> Box<dyn Store>,
) -> Result<Google, Error> {
    Google::assemble(
        Config::new(client.into(), None),
        legacy,
        owners.clone(),
        Box::new(api.clone()),
        store,
    )
}

fn assemble(
    client: &str,
    legacy: bool,
    owners: &ClientOwners,
    api: &Arc<Fake>,
    store: &Arc<Fake>,
) -> Result<Google, Error> {
    let store = store.clone();
    built(client, legacy, owners, api, move |_, _| {
        Box::new(store.clone())
    })
}

fn provider(
    client: &str,
    legacy: bool,
    owners: &ClientOwners,
    api: &Arc<Fake>,
    store: &Arc<Fake>,
) -> Google {
    assemble(client, legacy, owners, api, store).expect("a provider")
}

/// Sign in until the identity named by `account` is committed.
fn sign_in_account(g: &Google, api: &Fake, account: &str) -> Result<Account, Error> {
    api.reads
        .lock()
        .unwrap()
        .push_back(Ok(identity_payload(account)));
    g.sign_in(None, &Cancel::default(), grant)
}

#[test]
fn one_identity_has_one_owner() {
    let owners = ClientOwners::default();
    assert!(owners.claim("alice", "client-a"));
    assert!(
        owners.claim("alice", "client-a"),
        "a repeated claim keeps the owner"
    );
    assert!(
        !owners.claim("alice", "client-b"),
        "a second client cannot take the identity"
    );
    assert_eq!(owners.owner("alice").as_deref(), Some("client-a"));
    owners.release("alice", "client-b");
    assert_eq!(
        owners.owner("alice").as_deref(),
        Some("client-a"),
        "a release by another client preserves the owner"
    );
    owners.release("alice", "client-a");
    assert_eq!(owners.owner("alice"), None, "the owner's release frees it");
    assert!(owners.claim("alice", "client-b"));
}

#[test]
fn an_unusable_identity_is_never_claimed() {
    let owners = ClientOwners::default();
    assert!(!owners.claim("", "client-a"));
    assert!(!owners.claim("alice", ""));
    assert_eq!(owners.owner("alice"), None);
    owners.release("", "client-a");
}

#[test]
fn a_commit_through_a_second_client_is_rejected_before_it_writes() {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    let (first, second) = (Arc::new(Fake::default()), Arc::new(Fake::default()));
    let a = provider("client-a", false, &owners, &api, &first);
    let b = provider("client-b", false, &owners, &api, &second);

    let signed_in = sign_in_account(&a, &api, "alice").expect("the first sign-in");
    assert_eq!(sign_in_account(&b, &api, "alice"), Err(Error::Conflict));

    assert!(
        second.load().expect("load").is_empty(),
        "the rejected client wrote no credential"
    );
    assert_eq!(owners.owner("alice").as_deref(), Some("client-a"));
    assert_eq!(a.accounts().expect("accounts"), vec![signed_in]);
    assert!(b.accounts().expect("accounts").is_empty());
}

#[test]
fn a_held_commit_loses_to_the_client_that_committed_first() {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    let (first, second) = (Arc::new(Fake::default()), Arc::new(Fake::default()));
    let a = provider("client-a", false, &owners, &api, &first);
    let b = provider("client-b", false, &owners, &api, &second);
    let (entered, waiting) = mpsc::channel();
    let (release, blocked) = mpsc::channel::<()>();
    *api.on_exchange.lock().unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        let _ = blocked.recv();
    }));
    // Both attempts identify the same account, so the read order does not matter.
    api.reads
        .lock()
        .unwrap()
        .push_back(Ok(identity_payload("alice")));
    let held = {
        let (b, api) = (b.clone(), api.clone());
        std::thread::spawn(move || sign_in_account(&b, &api, "alice"))
    };
    waiting
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("the held attempt reached the exchange");

    let committed = sign_in_account(&a, &api, "alice").expect("the first commit");
    release.send(()).expect("release the held exchange");

    assert_eq!(held.join().unwrap(), Err(Error::Conflict));
    assert!(
        second.load().expect("load").is_empty(),
        "the late attempt wrote no credential"
    );
    assert_eq!(first.load().expect("load").len(), 1);
    assert_eq!(a.accounts().expect("accounts"), vec![committed]);
    assert_eq!(owners.owner("alice").as_deref(), Some("client-a"));
}

#[test]
fn a_conflict_preserves_the_unaffected_rows_of_both_clients() {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    let (first, second) = (Arc::new(Fake::default()), Arc::new(Fake::default()));
    let a = provider("client-a", false, &owners, &api, &first);
    let b = provider("client-b", false, &owners, &api, &second);
    sign_in_account(&a, &api, "alice").expect("the first client");
    sign_in_account(&b, &api, "bob").expect("an identity of the second client");

    assert_eq!(sign_in_account(&b, &api, "alice"), Err(Error::Conflict));

    assert_eq!(a.accounts().expect("accounts"), vec![self_account("alice")]);
    assert_eq!(b.accounts().expect("accounts"), vec![self_account("bob")]);
    assert_eq!(
        second.load().expect("load").keys().collect::<Vec<_>>(),
        vec!["bob"],
        "only the affected row is refused"
    );
}

#[test]
fn recovery_publishes_only_the_accounts_this_client_owns() {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    assert!(
        owners.claim("alice", "client-a"),
        "the runtime seeded the binding before the workers started"
    );
    let store = Arc::new(Fake::default());
    store
        .save(&inventory_of(&[token("alice"), token("bob")]))
        .expect("a stored inventory");
    let b = provider("client-b", false, &owners, &api, &store);

    assert_eq!(b.accounts().expect("accounts"), vec![self_account("bob")]);
    assert_eq!(
        store.load().expect("load").len(),
        2,
        "a credential this client does not own is preserved, never deleted"
    );
    assert!(
        b.reconnect_required().is_empty(),
        "no status for an account this client must not serve"
    );
}

#[test]
fn removal_releases_ownership_only_after_the_delete_commits() {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    let store = Arc::new(Fake::default());
    let a = provider("client-a", false, &owners, &api, &store);
    sign_in_account(&a, &api, "alice").expect("sign-in");

    store.fail_save.store(true, Ordering::Relaxed);
    assert_eq!(a.remove("alice"), Err(Error::Storage));
    assert_eq!(
        owners.owner("alice").as_deref(),
        Some("client-a"),
        "a failed removal keeps the owner"
    );

    store.fail_save.store(false, Ordering::Relaxed);
    assert_eq!(a.remove("alice"), Ok(()));
    assert_eq!(owners.owner("alice"), None);
    assert!(
        owners.claim("alice", "client-b"),
        "the credential is gone, so another client may sign it in"
    );
}

#[test]
fn removal_through_a_client_that_does_not_own_the_account_is_refused() {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    let (first, second) = (Arc::new(Fake::default()), Arc::new(Fake::default()));
    let a = provider("client-a", false, &owners, &api, &first);
    sign_in_account(&a, &api, "alice").expect("sign-in");
    second
        .save(&inventory_of(&[token("alice")]))
        .expect("a copied inventory");

    assert_eq!(
        provider("client-b", false, &owners, &api, &second).remove("alice"),
        Err(Error::Conflict)
    );
    assert_eq!(
        second.load().expect("load").len(),
        1,
        "the foreign credential survives"
    );
    assert_eq!(owners.owner("alice").as_deref(), Some("client-a"));
}

#[test]
fn transport_never_serves_an_account_that_another_client_owns() {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    let (first, second) = (Arc::new(Fake::default()), Arc::new(Fake::default()));
    let a = provider("client-a", false, &owners, &api, &first);
    sign_in_account(&a, &api, "alice").expect("sign-in");
    second
        .save(&inventory_of(&[token("alice")]))
        .expect("a copied inventory");
    let b = provider("client-b", false, &owners, &api, &second);

    api.reads.lock().unwrap().push_back(Ok("leaked".into()));
    assert!(b.transport().get(&request_of("alice")).is_err());
    assert_eq!(
        api.reads.lock().unwrap().pop_front(),
        Some(Ok("leaked".into())),
        "the request never left the process"
    );

    api.reads.lock().unwrap().push_back(Ok("body".into()));
    assert_eq!(
        a.transport().get(&request_of("alice")).expect("the owner"),
        "body"
    );
}

#[test]
fn the_legacy_owner_serves_the_credentials_of_the_original_store() {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    let original = Arc::new(Fake::default());
    original
        .save(&inventory_of(&[token("alice")]))
        .expect("a credential of the single-client build");

    let legacy = provider("original-client", true, &owners, &api, &original);
    assert_eq!(
        legacy.accounts().expect("accounts"),
        vec![self_account("alice")]
    );

    let later = Arc::new(Fake::default());
    let fresh = provider("added-client", false, &owners, &api, &later);
    assert!(
        fresh.accounts().expect("accounts").is_empty(),
        "a later client never falls back to the original store"
    );
}

#[test]
fn the_original_store_has_exactly_one_owner() {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    let store = Arc::new(Fake::default());

    assert!(assemble("original-client", true, &owners, &api, &store).is_ok());
    assert!(
        assemble("original-client", true, &owners, &api, &store).is_ok(),
        "the same client may rebuild its provider"
    );
    assert_eq!(
        assemble("added-client", true, &owners, &api, &store).err(),
        Some(Error::Conflict),
        "another client may not take the original store"
    );
    assert!(
        assemble("original-client", true, &owners, &api, &store).is_ok(),
        "the refused provider left the owner alone"
    );
}

#[test]
fn a_client_builds_only_the_store_its_namespace_names() {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    let seen = Arc::new(Mutex::new(Vec::new()));
    for (legacy, client) in [(true, "original-client"), (false, "added-client")] {
        let record = seen.clone();
        built(client, legacy, &owners, &api, move |legacy, client| {
            record.lock().unwrap().push((legacy, client.to_string()));
            Box::new(Arc::new(Fake::default()))
        })
        .expect("a provider");
    }
    assert_eq!(
        *seen.lock().unwrap(),
        [
            (true, "original-client".to_string()),
            (false, "added-client".to_string())
        ],
        "the original store is built for the legacy owner only; every other client builds its own"
    );
}

// A scoped client serves nothing it does not own, not even a credential already stored.

/// A provider with one stored credential and no seeded ownership at all.
fn unclaimed(client: &str, legacy: bool) -> (Google, Arc<Fake>, Arc<Fake>, ClientOwners) {
    let api = Arc::new(Fake::default());
    let owners = ClientOwners::default();
    let store = Arc::new(Fake::default());
    store
        .save(&inventory_of(&[token("alice")]))
        .expect("a credential a previous run left behind");
    let provider = provider(client, legacy, &owners, &api, &store);
    (provider, api, store, owners)
}

#[test]
fn an_unclaimed_credential_serves_no_read() {
    let (client, api, _store, owners) = unclaimed("client-a", false);
    api.reads.lock().unwrap().push_back(Ok("leaked".into()));

    assert!(
        client.transport().get(&request_of("alice")).is_err(),
        "an identity without an owner is not served before recovery"
    );
    assert_eq!(
        api.reads.lock().unwrap().pop_front(),
        Some(Ok("leaked".into())),
        "the request never left the process"
    );
    assert_eq!(owners.owner("alice"), None);
}

#[test]
fn an_unclaimed_credential_cannot_be_removed() {
    let (client, _api, store, owners) = unclaimed("client-a", false);
    let before = store.load().expect("load");

    assert_eq!(client.remove("alice"), Err(Error::Conflict));
    assert_eq!(
        owners.owner("alice"),
        None,
        "a refused removal invents no owner"
    );
    assert_eq!(
        store.load().expect("load").keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>(),
        "the credential survives"
    );
}

#[test]
fn the_legacy_client_of_a_multiclient_session_also_needs_an_owner() {
    let (client, api, _store, _owners) = unclaimed("original-client", true);
    api.reads.lock().unwrap().push_back(Ok("leaked".into()));

    assert!(
        client.transport().get(&request_of("alice")).is_err(),
        "the original store is no exception: its credentials need an owner too"
    );
    assert_eq!(
        api.reads.lock().unwrap().pop_front(),
        Some(Ok("leaked".into())),
        "the request never left the process"
    );
    assert_eq!(client.remove("alice"), Err(Error::Conflict));
    assert_eq!(client.accounts().expect("accounts").len(), 1);
}

#[test]
fn recovery_claims_the_stored_credential_before_it_serves_it() {
    let (client, api, store, owners) = unclaimed("client-a", false);

    assert_eq!(
        client.accounts().expect("accounts"),
        vec![self_account("alice")],
        "recovery claims what this client stores"
    );
    assert_eq!(owners.owner("alice").as_deref(), Some("client-a"));

    api.reads.lock().unwrap().push_back(Ok("body".into()));
    assert_eq!(
        client.transport().get(&request_of("alice")).expect("owned"),
        "body"
    );
    assert_eq!(client.remove("alice"), Ok(()));
    assert!(store.load().expect("load").is_empty());
}

#[test]
fn the_standalone_provider_still_serves_a_credential_no_registry_claims() {
    let (client, fake) = setup();
    *fake.records.lock().unwrap() = inventory_of(&[token("alice")]);

    fake.reads.lock().unwrap().push_back(Ok("body".into()));
    assert_eq!(
        client
            .transport()
            .get(&request_of("alice"))
            .expect("standalone"),
        "body"
    );
    assert_eq!(client.remove("alice"), Ok(()));
}
