//! Blocking Google provider. One instance per desktop client, in one production session.
//!
//! # Several clients
//!
//! A production session can run several desktop clients at once, each with its own
//! sign-in, transport, cancellation and stored credentials. Two rules keep them apart:
//!
//! - **Credential namespaces.** `Google::for_client` selects the store a client reads and
//!   writes. The client that owns the original store keeps `store::SERVICE`; every other
//!   client gets its own service, derived from its public client id. A later client
//!   therefore never reads, overwrites or deletes the credentials of the build that had one
//!   client.
//! - **Identity ownership.** One Google identity has one owner, process-wide, recorded in
//!   `ClientOwners`. Sign-in claims an identity before it commits a credential, recovery
//!   publishes only the identities this client owns, and removal releases only what it
//!   deleted. A conflicting sign-in is refused before it writes, so it can neither replace
//!   the first binding nor copy its credentials.
//!
//! A client of such a session serves only the identities it owns. A credential nobody has
//! claimed yet is not served and cannot be removed: it waits for recovery, which claims it.
//! The standalone provider, `Google::new`, has no seeded registry and keeps serving what it
//! stores.
//!
//! The original store has exactly one owner too: a second client that asks for it is
//! [`Error::Conflict`], and the first owner keeps it.
mod http;
mod import;
pub use import::import_desktop_json;
#[cfg(test)]
mod import_tests;
mod oauth;
mod store;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::expired_google;

use shield_engine::sync::{Account, Failure, Request, Transport, google};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use url::Url;

pub trait Provider: Send + Sync {
    fn accounts(&self) -> Result<Vec<Account>, Error>;
    fn connect(
        &self,
        expected: Option<&str>,
        cancel: &Cancel,
        open: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Account, Error>;
    fn remove(&self, account: &str) -> Result<(), Error>;
    fn transport(&self) -> Box<dyn Transport + Send>;
    fn reconnect_required(&self) -> Vec<String>;
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Configuration,
    Cancelled,
    Timeout,
    Browser,
    Callback,
    Denied,
    Network,
    InvalidResponse,
    AccountMismatch,
    Storage,
    Reconnect,
    Busy,
    /// Another client owns this identity, or this client does not own the original store.
    /// Nothing was written or deleted.
    Conflict,
}

#[derive(Default, Clone)]
pub struct Cancel(Arc<AtomicBool>);
impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release)
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    fn check(&self) -> Result<(), Error> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
}
#[derive(Clone)]
pub struct Config {
    client_id: String,
    client_secret: Option<String>,
}
impl Config {
    /// Public identifier for the selected desktop client. The secret stays private.
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Whether this configuration carries a desktop client secret.
    ///
    /// A question, not a getter: the secret itself is read only by the transport that sends
    /// it and by [`ClientSecrets`], which stores it. No caller can copy it out.
    pub(crate) fn has_secret(&self) -> bool {
        self.client_secret
            .as_deref()
            .is_some_and(|secret| !secret.trim().is_empty())
    }

    pub fn new(client_id: String, client_secret: Option<String>) -> Self {
        Self {
            client_id: client_id.trim().into(),
            client_secret: client_secret.filter(|s| !s.trim().is_empty()),
        }
    }
}

/// The stored desktop client secrets of this build, one per public client id.
///
/// A secret is addressed by its client id alone: it is read, replaced and removed in that
/// client's own namespace, and nothing here can enumerate another client's secret. The
/// trait deliberately has no getter for the secret: [`Config::has_secret`] is the whole
/// public surface, and only the transport reads the value it sends.
///
/// Every method fails closed. A read that cannot be completed, a payload that cannot be
/// decoded, and a payload filed under another client id are [`Error::Storage`]; a value the
/// import path would refuse is [`Error::Configuration`] and is never written. Only a
/// canonical client id addresses an item, so an id the import path would refuse reads nothing
/// and removes nothing. No error carries a secret, and nothing here logs.
pub(crate) trait ClientSecrets: Send + Sync {
    /// The secret of one client, or `None` when that client has none stored.
    fn load(&self, id: &str) -> Result<Option<Config>, Error>;
    /// Store or rotate the secret of the client named by `config`.
    fn save(&self, config: &Config) -> Result<(), Error>;
    /// Remove the secret of one client. Removing an absent secret is not an error.
    fn remove(&self, id: &str) -> Result<(), Error>;
}

/// The system Keychain as this build's desktop client secret store.
///
/// Only shipped builds reach a Keychain; every test injects its own bytes, so no test reads,
/// writes or deletes a real item.
#[cfg(not(test))]
pub(crate) fn system_client_secrets() -> Arc<dyn ClientSecrets> {
    Arc::new(store::Secrets::system())
}

/// Which client owns which Google identity, for the whole process.
///
/// One identity has one owner: two clients must never hold the same Google account, and
/// one client's credentials must never be copied, replaced or served for another's. A
/// provider claims an identity before it commits a credential, so a racing attempt is
/// refused before it writes, and recovery publishes only what its client owns.
///
/// A clone shares the same registry. The runtime seeds it from the persisted bindings
/// before it starts any worker, so recovery cannot decide an owner by racing: recovery
/// claims the identities this client already stores, and a second client that finds the
/// same credential learns that it is not its own. Every method is safe to call from any
/// thread and performs no I/O.
#[derive(Clone, Default)]
pub(crate) struct ClientOwners(Arc<Registry>);

/// The registry behind [`ClientOwners`].
#[derive(Default)]
struct Registry {
    /// Account id to the client id that owns it.
    accounts: Mutex<BTreeMap<String, String>>,
    /// The client id that owns the original store. At most one, for the whole process.
    legacy: Mutex<Option<String>>,
    /// Whose identities a provider bound to this registry may serve.
    serving: Serving,
}

/// The outcome of one ownership decision.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Acquired {
    /// This client took an identity nobody owned.
    Fresh,
    /// This client already owned the identity.
    Held,
    /// Another client owns the identity, or the request is unusable.
    Taken,
}

/// Whose identities a provider bound to one registry may serve.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Serving {
    /// Only the identities this client owns. A session with several clients: the runtime
    /// seeds the registry, so an unclaimed credential belongs to nobody yet.
    #[default]
    Owned,
    /// Every identity this client stores, claimed or not. The standalone single-client
    /// build, which has no registry to seed and no second client to conflict with.
    Stored,
}

impl ClientOwners {
    /// The registry of the standalone single-client build.
    ///
    /// Nothing seeds it and no second client shares it, so a provider bound to it serves
    /// every identity it stores. A session with several clients uses the default registry,
    /// whose providers serve only owned identities.
    fn standalone() -> Self {
        Self(Arc::new(Registry {
            serving: Serving::Stored,
            ..Registry::default()
        }))
    }

    fn serving(&self) -> Serving {
        self.0.serving
    }

    /// Claim one identity for one client, keeping an owner that already exists.
    ///
    /// Returns whether this client owns the identity afterwards. A claim by another client
    /// returns `false` and changes nothing.
    pub(crate) fn claim(&self, account: &str, client: &str) -> bool {
        matches!(
            self.acquire(account, client),
            Acquired::Fresh | Acquired::Held
        )
    }

    /// Release one identity, only when this client is its owner.
    ///
    /// A release by another client preserves the owner, so a stale or wrong target can
    /// never free an identity that a different client holds.
    pub(crate) fn release(&self, account: &str, client: &str) {
        if account.is_empty() || client.is_empty() {
            return;
        }
        let mut accounts = self.accounts();
        if accounts.get(account).is_some_and(|owner| owner == client) {
            accounts.remove(account);
        }
    }

    /// The client that owns one identity, when one does.
    pub(crate) fn owner(&self, account: &str) -> Option<String> {
        self.accounts().get(account).cloned()
    }

    /// Take the original store for one client, or confirm it already holds it.
    ///
    /// `false` means another client owns it: the caller must not build the original store.
    fn claim_legacy(&self, client: &str) -> bool {
        if client.is_empty() {
            return false;
        }
        let mut legacy = self.0.legacy.lock().unwrap_or_else(|e| e.into_inner());
        match legacy.as_deref() {
            None => {
                *legacy = Some(client.into());
                true
            }
            Some(owner) => owner == client,
        }
    }

    fn acquire(&self, account: &str, client: &str) -> Acquired {
        if account.is_empty() || client.is_empty() {
            return Acquired::Taken;
        }
        let mut accounts = self.accounts();
        match accounts.get(account) {
            None => {
                accounts.insert(account.into(), client.into());
                Acquired::Fresh
            }
            Some(owner) if owner == client => Acquired::Held,
            Some(_) => Acquired::Taken,
        }
    }

    fn accounts(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, String>> {
        self.0.accounts.lock().unwrap_or_else(|e| e.into_inner())
    }
}
#[derive(Clone)]
struct Token {
    account: Account,
    access: String,
    refresh: String,
    expires_at: i64,
    scope: String,
}
struct Issued {
    access: String,
    refresh: Option<String>,
    expires_in: i64,
    scope: Option<String>,
}
#[derive(Debug, PartialEq, Eq)]
enum ReadError {
    Unauthorized,
    Failed(Failure),
}
type Inventory = BTreeMap<String, Token>;
trait Store: Send + Sync {
    fn load(&self) -> Result<Inventory, Error>;
    fn save(&self, tokens: &Inventory) -> Result<(), Error>;
}
trait Api: Send + Sync {
    fn exchange(&self, config: &Config, grant: oauth::Grant) -> Result<Issued, Error>;
    fn refresh(&self, config: &Config, refresh: &str) -> Result<Issued, Failure>;
    fn get(&self, access: &str, url: &Url) -> Result<String, ReadError>;
}

/// The store of one client: the original namespace for its single owner, its own otherwise.
fn keychain(legacy: bool, client: &str) -> Box<dyn Store> {
    if legacy {
        Box::new(store::Keychain::new())
    } else {
        Box::new(store::Keychain::for_client(client))
    }
}

fn check_scope(scope: &str) -> Result<(), Error> {
    if scope.split_ascii_whitespace().collect::<BTreeSet<_>>() == BTreeSet::from(oauth::SCOPES) {
        Ok(())
    } else {
        Err(Error::Reconnect)
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Issued {
    /// The authorization request sends exactly `oauth::SCOPES`. An omitted
    /// exchange scope confirms that request, independent of any previous grant.
    fn exchanged(
        self,
        account: Account,
        previous: Option<&Token>,
        received: i64,
    ) -> Result<Token, Error> {
        let fallback = previous.filter(|token| check_scope(&token.scope).is_ok());
        self.token(account, fallback, received, || oauth::SCOPES.join(" "))
    }

    /// Refresh sends no scope. Only the verified grant can supply an omission.
    fn refreshed(self, previous: &Token, received: i64) -> Result<Token, Error> {
        check_scope(&previous.scope)?;
        self.token(previous.account.clone(), Some(previous), received, || {
            previous.scope.clone()
        })
    }

    fn token(
        self,
        account: Account,
        previous: Option<&Token>,
        received: i64,
        omitted_scope: impl FnOnce() -> String,
    ) -> Result<Token, Error> {
        let scope = self.scope.unwrap_or_else(omitted_scope);
        check_scope(&scope)?;
        let refresh = self
            .refresh
            .or_else(|| previous.map(|t| t.refresh.clone()))
            .filter(|s| !s.is_empty())
            .ok_or(Error::Reconnect)?;
        let expires_at = received
            .checked_add(self.expires_in)
            .ok_or(Error::InvalidResponse)?;
        Ok(Token {
            account,
            access: self.access,
            refresh,
            expires_at,
            scope,
        })
    }
}

#[derive(Default)]
struct State {
    revisions: BTreeMap<String, u64>,
    reconnect: BTreeSet<String>,
}
impl State {
    fn revision(&self, id: &str) -> u64 {
        self.revisions.get(id).copied().unwrap_or_default()
    }
    fn changed(&mut self, id: &str) {
        *self.revisions.entry(id.into()).or_default() += 1;
        self.reconnect.remove(id);
    }
    fn verify(&self, id: &str, revision: u64) -> Result<(), Error> {
        if self.revision(id) == revision {
            Ok(())
        } else {
            Err(Error::Cancelled)
        }
    }
}

struct Session {
    /// The public client id of this provider, the key of its namespace and its bindings.
    client: String,
    /// Whose identities this provider may serve.
    serving: Serving,
    config: Arc<Config>,
    api: Arc<dyn Api>,
    store: Box<dyn Store>,
    /// Process-wide identity ownership, shared with every other client.
    owners: ClientOwners,
    // Serialize inventory transactions, never hold this guard across HTTP or browser work.
    state: Mutex<State>,
    refresh: Mutex<()>,
    login: Mutex<Weak<Cancel>>,
}
#[derive(Clone)]
pub struct Google(Arc<Session>);
impl Google {
    /// The standalone single-client provider: it owns the original credential store.
    ///
    /// Its registry belongs to this provider alone, so an identity it stores is served
    /// without waiting for a recovery that would claim it.
    pub fn new(config: Config) -> Result<Self, Error> {
        Self::for_client(config, true, ClientOwners::standalone())
    }

    /// The provider of one desktop client in a session with several.
    ///
    /// `legacy` selects the original credential store, which only its single owner may
    /// use; every other client reads and writes its own namespace, derived from
    /// `config.client_id()`. `owners` is the process-wide registry the runtime seeded
    /// from the persisted bindings before it started any worker. Only an identity this
    /// client owns is served: an unclaimed credential waits for recovery.
    pub(crate) fn for_client(
        config: Config,
        legacy: bool,
        owners: ClientOwners,
    ) -> Result<Self, Error> {
        Self::assemble(
            config,
            legacy,
            owners,
            Box::new(http::Http::new()?),
            keychain,
        )
    }

    /// Bind one client to its transport, store, namespace and ownership registry.
    ///
    /// The legacy slot is claimed only after the transport exists, so a failed
    /// construction never takes the original store from another client.
    fn assemble(
        config: Config,
        legacy: bool,
        owners: ClientOwners,
        api: Box<dyn Api>,
        store: impl FnOnce(bool, &str) -> Box<dyn Store>,
    ) -> Result<Self, Error> {
        if config.client_id.is_empty() {
            return Err(Error::Configuration);
        }
        if legacy && !owners.claim_legacy(&config.client_id) {
            return Err(Error::Conflict);
        }
        let client = config.client_id.clone();
        let store = store(legacy, &client);
        Ok(Self(Arc::new(Session {
            client,
            serving: owners.serving(),
            config: Arc::new(config),
            api: api.into(),
            store,
            owners,
            state: Mutex::default(),
            refresh: Mutex::default(),
            login: Mutex::default(),
        })))
    }
    /// A provider over an injected transport and store, for the synthetic tests only.
    #[cfg(test)]
    fn with(config: Config, api: Box<dyn Api>, store: Box<dyn Store>) -> Self {
        Self::assemble(
            config,
            false,
            ClientOwners::standalone(),
            api,
            move |_, _| store,
        )
        .expect("the fixture configuration")
    }
    /// Whether this client may serve the identity.
    ///
    /// A scoped client serves only what it owns: an unclaimed credential belongs to nobody
    /// until recovery claims it, and another client's credential is never this one's. The
    /// standalone provider has no registry to seed, so it serves what it stores.
    ///
    /// A read never claims an identity; recovery and sign-in do, before they publish or
    /// commit anything.
    fn serves(&self, account: &str) -> bool {
        match self.0.owners.owner(account) {
            Some(owner) => owner == self.0.client,
            None => matches!(self.0.serving, Serving::Stored),
        }
    }
    fn state(&self) -> Result<std::sync::MutexGuard<'_, State>, Error> {
        self.0.state.lock().map_err(|_| Error::Storage)
    }
    fn sign_in(
        &self,
        expected: Option<&str>,
        cancel: &Cancel,
        authorize: impl FnOnce() -> Result<oauth::Grant, Error>,
    ) -> Result<Account, Error> {
        cancel.check()?;
        // Only the caller holds the lease. A cancelled attempt can be replaced
        // immediately, even while its last HTTP request is winding down.
        let lease = Arc::new(cancel.clone());
        {
            let mut active = self.0.login.lock().map_err(|_| Error::Busy)?;
            if active.upgrade().is_some_and(|c| !c.is_cancelled()) {
                return Err(Error::Busy);
            }
            *active = Arc::downgrade(&lease);
        }
        let revisions = self.state()?.revisions.clone();
        let grant = authorize()?;
        cancel.check()?;
        // The account worker is serial. Give the blocking operation only HTTP
        // capability: a late response cannot access storage or hold the lease.
        let (send, receive) = mpsc::channel();
        let api = self.0.api.clone();
        let config = self.0.config.clone();
        let attempt = cancel.clone();
        std::thread::Builder::new()
            .name("google-sign-in".into())
            .spawn(move || {
                let _ = send.send(Self::identify(&*api, &config, grant, &attempt));
            })
            .map_err(|_| Error::Busy)?;
        let (account, issued, received) = loop {
            cancel.check()?;
            match receive.recv_timeout(std::time::Duration::from_millis(20)) {
                Ok(result) => {
                    cancel.check()?;
                    break result?;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Network),
            }
        };
        if expected.is_some_and(|id| id != account.id) {
            return Err(Error::AccountMismatch);
        }
        let id = account.id.clone();
        let mut state = self.state()?;
        state.verify(&id, revisions.get(&id).copied().unwrap_or_default())?;
        let mut inventory = self.0.store.load()?;
        let previous = inventory
            .get(&id)
            .filter(|_| !state.reconnect.contains(&id));
        let token = issued.exchanged(account.clone(), previous, received)?;
        // One identity has one owner, decided before the durable commit: a concurrent
        // sign-in through another client is refused here and writes nothing, so it cannot
        // replace this binding or copy its credentials.
        let acquired = self.0.owners.acquire(&id, &self.0.client);
        if matches!(acquired, Acquired::Taken) {
            return Err(Error::Conflict);
        }
        inventory.insert(id.clone(), token);
        // Last cancellation point. Once save starts, report its outcome so the
        // runtime can publish every committed account, even after a late cancel.
        let committed = cancel.check().and_then(|()| self.0.store.save(&inventory));
        if committed.is_err() && matches!(acquired, Acquired::Fresh) {
            // A credential that was never written owns no identity.
            self.0.owners.release(&id, &self.0.client);
        }
        committed?;
        state.changed(&id);
        Ok(account)
    }

    fn identify(
        api: &dyn Api,
        config: &Config,
        grant: oauth::Grant,
        cancel: &Cancel,
    ) -> Result<(Account, Issued, i64), Error> {
        cancel.check()?;
        let issued = api.exchange(config, grant)?;
        let received = now();
        cancel.check()?;
        if let Some(scope) = &issued.scope {
            check_scope(scope)?
        }
        let mut identity = Identity {
            api,
            access: &issued.access,
            cancel,
        };
        let result = google::calendars(
            &mut identity,
            &Account {
                id: "pending".into(),
                display_name: String::new(),
            },
        );
        cancel.check()?;
        let calendars = result.map_err(|e| match e {
            Failure::Offline | Failure::Unavailable | Failure::RateLimited => Error::Network,
            _ => Error::InvalidResponse,
        })?;
        let mut primary = calendars.into_iter().filter(|c| c.is_primary);
        let calendar = primary.next().ok_or(Error::InvalidResponse)?;
        if primary.next().is_some() {
            return Err(Error::InvalidResponse);
        }
        let account = Account {
            id: calendar.source_calendar_id,
            display_name: calendar.display_name,
        };
        Ok((account, issued, received))
    }

    fn access(&self, id: &str, rejected: Option<(&str, u64)>) -> Result<(String, u64), Failure> {
        // A second caller rechecks the persisted token after the first refresh.
        let _refresh = self.0.refresh.lock().map_err(|_| Failure::Unavailable)?;
        let (old, revision) = {
            let mut state = self.state().map_err(access_failure)?;
            if let Some((_, revision)) = rejected {
                state.verify(id, revision).map_err(access_failure)?
            }
            let token = self
                .0
                .store
                .load()
                .map_err(access_failure)?
                .remove(id)
                .ok_or(Failure::Reconnect)?;
            if state.reconnect.contains(id) || check_scope(&token.scope).is_err() {
                state.reconnect.insert(id.into());
                return Err(Failure::Reconnect);
            }
            (token, state.revision(id))
        };
        if old.expires_at > now() + 60 && rejected.is_none_or(|(access, _)| access != old.access) {
            return Ok((old.access, revision));
        }
        let result = self
            .0
            .api
            .refresh(&self.0.config, &old.refresh)
            .and_then(|issued| issued.refreshed(&old, now()).map_err(access_failure));
        let mut state = self.state().map_err(access_failure)?;
        state.verify(id, revision).map_err(access_failure)?;
        if matches!(result, Err(Failure::Reconnect)) {
            state.reconnect.insert(id.into());
        }
        let token = result?;
        let access = token.access.clone();
        let mut inventory = self.0.store.load().map_err(access_failure)?;
        if !inventory.contains_key(id) {
            return Err(Failure::Unavailable);
        }
        inventory.insert(id.into(), token);
        self.0.store.save(&inventory).map_err(access_failure)?;
        Ok((access, revision))
    }
}

struct Identity<'a> {
    api: &'a dyn Api,
    access: &'a str,
    cancel: &'a Cancel,
}
impl Transport for Identity<'_> {
    fn get(&mut self, req: &Request) -> Result<String, Failure> {
        if self.cancel.is_cancelled() {
            return Err(Failure::Unavailable);
        }
        self.api.get(self.access, &req.url).map_err(|e| match e {
            ReadError::Unauthorized => Failure::InvalidResponse,
            ReadError::Failed(f) => f,
        })
    }
}

impl Provider for Google {
    fn accounts(&self) -> Result<Vec<Account>, Error> {
        let mut state = self.state()?;
        let inventory = self.0.store.load()?;
        let mut published = Vec::with_capacity(inventory.len());
        for token in inventory.into_values() {
            // Recovery publishes only what this client owns. A credential another client
            // owns is left in place: it is not this client's to delete or status.
            if !self.0.owners.claim(&token.account.id, &self.0.client) {
                continue;
            }
            if check_scope(&token.scope).is_err() {
                state.reconnect.insert(token.account.id.clone());
            }
            published.push(token.account);
        }
        Ok(published)
    }
    fn connect(
        &self,
        expected: Option<&str>,
        cancel: &Cancel,
        open: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Account, Error> {
        self.sign_in(expected, cancel, || {
            oauth::authorize(&self.0.config, cancel, open)
        })
    }
    fn remove(&self, id: &str) -> Result<(), Error> {
        if !self.serves(id) {
            return Err(Error::Conflict);
        }
        let mut state = self.state()?;
        let mut inventory = self.0.store.load()?;
        if inventory.remove(id).is_some() {
            self.0.store.save(&inventory)?
        }
        // Release only a removal that committed. A failed save keeps the owner, so the
        // identity cannot be reassigned while its credential is still stored.
        self.0.owners.release(id, &self.0.client);
        state.changed(id);
        Ok(())
    }
    fn transport(&self) -> Box<dyn Transport + Send> {
        Box::new(self.clone())
    }
    fn reconnect_required(&self) -> Vec<String> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reconnect
            .iter()
            .cloned()
            .collect()
    }
}
fn access_failure(error: Error) -> Failure {
    match error {
        Error::Configuration => Failure::Configuration,
        Error::Reconnect | Error::Denied => Failure::Reconnect,
        Error::Storage => Failure::Storage,
        Error::Timeout => Failure::Timeout,
        Error::Network => Failure::Network,
        Error::InvalidResponse => Failure::InvalidResponse,
        Error::Conflict | Error::AccountMismatch => Failure::Conflict,
        Error::Busy | Error::Cancelled | Error::Browser | Error::Callback => Failure::Unavailable,
    }
}

impl Transport for Google {
    fn get(&mut self, req: &Request) -> Result<String, Failure> {
        let id = &req.account;
        // Only the owner routes an account. A request for another client's identity is
        // refused before it reads a token or leaves the process.
        if !self.serves(id) {
            return Err(Failure::Unavailable);
        }
        let (mut access, revision) = self.access(id, None)?;
        for attempt in 0..2 {
            let result = self.0.api.get(&access, &req.url);
            {
                let mut state = self.state().map_err(access_failure)?;
                state.verify(id, revision).map_err(access_failure)?;
                match result {
                    Ok(body) => return Ok(body),
                    Err(ReadError::Failed(f)) => return Err(f),
                    Err(ReadError::Unauthorized) if attempt == 1 => {
                        state.reconnect.insert(id.clone());
                        return Err(Failure::Reconnect);
                    }
                    Err(ReadError::Unauthorized) => {}
                }
            }
            access = self.access(id, Some((&access, revision)))?.0;
        }
        Err(Failure::Unavailable)
    }
}
