//! Live Google clients: one account worker and one calendar runtime per saved desktop
//! client.
//!
//! Owner: production worker. `src/production.rs` declares `mod clients;`, holds one
//! [`Runtime`] per session and drives it from the poll. Nothing else may build a live
//! provider, and no client ever reaches another client's provider, accounts or calendar.
//!
//! # Contract for the production session
//!
//! The session starts recovery at launch and includes `next_wake()` in the host deadline.
//!
//! * A session without a factory is the legacy single-provider harness. Every method then
//!   does nothing, so existing wiring and its tests keep working unchanged.
//! * One client is one saved public client ID. Its rows are the ephemeral
//!   [`crate::state::GoogleClient`] rows the state layer keeps, keyed by the exact ID.
//! * A runtime is built from the saved ID and, when the person imported a file, from that
//!   client's private [`Config`]. The config lives only in this runtime; nothing here
//!   writes it to state, effects, logs or settings.
//! * Recovery validates a client before its calendar is attached to the merged
//!   coordinator. A client that has not recovered cannot start a sign-in.
//! * Every request names a client and the row instance it was rendered from. A stale,
//!   removed or replaced target is rejected without an effect, so a late click can never
//!   reach another client.
//! * A client's failure, cancellation or removal never blocks another client. Removal and
//!   replacement wait until the affected client has drained, so a durable write that is
//!   still in flight is never dropped.
//!
//! # Why the instance is checked everywhere
//!
//! A row's `instance` changes when the same public ID is reconfigured. Callbacks capture
//! it, so a click made against the old runtime cannot reach the new one, and an import
//! that was decoded before a removal cannot resurrect the removed client.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

mod secrets;

use shield_engine::sync::Account as Identity;

use super::{accounts, lifecycle, sync};
use crate::google::{ClientOwners, ClientSecrets, Config, Error};
use crate::state::{Account, Action, ClientCommand, GoogleClient, State};

/// Builds one client's account worker and calendar runtime.
///
/// Production installs [`lifecycle::client`]; a test injects its own. The three arguments
/// are the client's private configuration, whether this ID owns the original unscoped
/// credential namespace, and the shared ownership registry seeded before any worker starts.
pub(super) type Factory = Box<
    dyn Fn(Config, bool, ClientOwners) -> Result<(accounts::Runtime, sync::Runtime), Error> + Send,
>;

/// How long a client that could not read its inventory waits before the next attempt.
const RETRY_SECONDS: i64 = 30;

// Safe, client-local feedback. No account ID, client ID, address, path, secret or raw error
// ever reaches these lines.
const NOT_READY: &str = "Dieser Client ist noch nicht bereit. Warte einen Moment.";
const BUSY: &str = "Für diesen Client läuft bereits eine Anmeldung.";
const CANCELLED: &str = "Anmeldung abgebrochen.";
const DENIED: &str = "Google hat die Anmeldung nicht bestätigt.";
const MISMATCH: &str = "Wähle dasselbe Google-Konto zum erneuten Verbinden.";
const ACCOUNT_OWNED: &str = "Dieses Google-Konto gehört bereits zu einem anderen Client.";
const CONFLICT: &str =
    "Ein anderer Client nutzt diese Google-Anmeldung bereits. Es wurde nichts geändert.";
const ACCOUNT_UNBOUND: &str = "Dieses Konto gehört nicht zu diesem Client.";
const CONFIGURATION: &str = "Google lehnt die Zugangsdaten ab. Bitte JSON erneuern.";
const STORAGE: &str = "Der Anmeldespeicher ist nicht verfügbar. Prüfe den Schlüsselbund.";
const TIMEOUT: &str = "Die Anmeldung hat zu lange gedauert. Versuche es erneut.";
const OFFLINE: &str = "Google ist gerade nicht erreichbar. Versuche es später erneut.";
const RECONNECT: &str = "Verbinde das betroffene Google-Konto erneut.";
const GENERIC: &str = "Google konnte die Anfrage nicht abschließen. Versuche es erneut.";
const INVENTORY_FAILED: &str = "Die Konten dieses Clients konnten nicht gelesen werden.";
const REMOVE_FAILED: &str = "Das Konto konnte nicht entfernt werden.";
const IMPORT_APPLIED: &str = "Zugangsdaten gespeichert.";
const IMPORT_FAILED: &str = "Datei nicht übernommen. Es wurde nichts geändert.";

/// What one client runtime owns.
struct Client {
    /// The row instance this runtime was built for.
    instance: u64,
    /// The client's own provider worker.
    accounts: accounts::Runtime,
    /// The client's calendar runtime, held until recovery validates it.
    ///
    /// `None` means the runtime now belongs to the merged coordinator.
    calendar: Option<sync::Runtime>,
    /// The last inventory this client confirmed, in the client's own order.
    ///
    /// A failed read keeps it: rows must never disappear because a read failed.
    inventory: Vec<Account>,
    /// True once one recovery succeeded.
    recovered: bool,
    /// The next recovery attempt after a failed read, in Unix seconds.
    retry_at: Option<i64>,
}

impl Client {
    /// True once this client's calendar belongs to the merged coordinator.
    fn attached(&self) -> bool {
        self.calendar.is_none()
    }
}

/// What the merged runtimes say about protection.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Outlook {
    /// A fetch that landed could not cover a selected calendar.
    pub incomplete_coverage: bool,
    /// A calendar transport reported that an account must be signed in again.
    pub reconnect: bool,
    /// At least one client's calendar can fetch.
    pub sync_available: bool,
}

/// The multi-client runtime.
///
/// One per session. Empty and inert until a factory is installed, which only the
/// production launch and an injected test do.
pub(crate) struct Runtime {
    /// Builds one client's workers. `None` is the legacy single-provider harness.
    pub(super) factory: Option<Factory>,
    pub(super) secrets: Option<Arc<dyn ClientSecrets>>,
    keychain: secrets::Pending,
    /// The shared registry that gives one Google identity exactly one owner.
    owners: ClientOwners,
    /// Runtimes by exact public client ID, in saved order.
    clients: BTreeMap<String, Client>,
    /// Failed builds have no Client yet. A replacement row gets its own attempt.
    build_retries: BTreeMap<u64, i64>,
    /// The merged, single-writer refresh coordinator.
    sync: sync::Combined,
    /// The host wake, applied to every worker that joins later.
    wake: Option<sync::Wake>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            factory: None,
            secrets: None,
            keychain: secrets::Pending::default(),
            owners: ClientOwners::default(),
            clients: BTreeMap::new(),
            build_retries: BTreeMap::new(),
            sync: sync::Combined::new(),
            wake: None,
        }
    }
}

/// One step a drained command takes.
enum Step {
    /// The command ran and a view must repaint.
    Done,
    /// The target was changed or removed since it was rendered: no effect, no feedback.
    Stale,
    /// The command was refused; the row now carries the reason.
    Refused,
}

impl Runtime {
    /// True when this session routes live clients here.
    pub(super) fn active(&self) -> bool {
        self.factory.is_some()
    }

    /// True when at least one client's calendar is attached to the merged coordinator.
    pub(super) fn has_sync(&self) -> bool {
        !self.sync.is_empty()
    }

    /// Registers the host wake for every account and calendar worker.
    pub(super) fn set_wake(&mut self, wake: sync::Wake) {
        self.keychain.set_wake(wake.clone());
        self.wake = Some(wake.clone());
        self.sync.set_wake(wake.clone());
        for client in self.clients.values_mut() {
            client.accounts.set_wake(wake.clone());
        }
    }

    /// Restores the client list and starts one recovery per client.
    ///
    /// Called once from [`super::Session::initial`], after local settings and accounts are
    /// restored. The saved list builds the rows, every explicit binding is claimed before a
    /// worker starts, and nothing here invents a binding.
    pub(super) fn start(&mut self, state: &mut State) {
        if !self.active() {
            return;
        }
        let mut imports = BTreeMap::new();
        self.keychain.saved = state.settings.google_client_ids.iter().cloned().collect();
        if !state.warnings.persistence {
            self.settings_saved(state);
        }
        self.reconcile(state, &mut imports);
    }

    /// Asks every attached client for a refresh.
    pub(super) fn request_sync(&mut self, state: &State) {
        if self.sync.is_empty() {
            return;
        }
        self.sync.request(state);
    }

    /// When the merged coordinator, or a retrying client, wants the next turn.
    pub(super) fn next_wake(&self) -> Option<i64> {
        let retry = self
            .clients
            .values()
            .filter_map(|client| client.retry_at)
            .chain(self.build_retries.values().copied())
            .chain(self.keychain.removals.values().copied())
            .chain(self.keychain.retry_save)
            .min();
        match (self.sync.next_refresh_at(), retry) {
            (Some(fetch), Some(retry)) => Some(fetch.min(retry)),
            (fetch, retry) => fetch.or(retry),
        }
    }

    /// What the merged runtimes know about protection.
    pub(super) fn outlook(&self, state: &State) -> Outlook {
        if self.sync.is_empty() {
            return Outlook::default();
        }
        // A failed inventory never joins sync. Its selected calendars still count
        // toward protection, even when there are no cached events to warn about.
        let missing = state.accounts.iter().any(|account| {
            account.enabled
                && !state
                    .account_client_id(&account.id)
                    .and_then(|id| self.clients.get(id))
                    .is_some_and(Client::attached)
                && state
                    .calendars
                    .iter()
                    .any(|calendar| calendar.account_id == account.id && calendar.selected)
        });
        Outlook {
            incomplete_coverage: missing || self.sync.incomplete_coverage(state.now.timestamp()),
            reconnect: self.sync.needs_reconnect(),
            sync_available: true,
        }
    }

    /// One turn: drain commands, reconcile the saved list, apply completions, refresh.
    ///
    /// `imports` holds the desktop JSON files the picker decoded, keyed by the exact public
    /// client ID. An entry is removed once it is applied or refused, so it can never be
    /// applied twice.
    pub(super) fn poll(
        &mut self,
        state: &mut State,
        imports: &mut BTreeMap<String, Config>,
        writes_allowed: bool,
    ) -> bool {
        if !self.active() {
            return false;
        }
        let now = state.now.timestamp();
        let refused = self.secrets.is_some() && !writes_allowed && !imports.is_empty();
        if refused {
            imports.clear();
            state.warnings.oauth_import = Some(IMPORT_FAILED.into());
        }
        let mut repaint = self.reconcile(state, imports) || refused;
        repaint |= self.drain_commands(state);
        repaint |= self.settle(state, now);
        repaint |= self.retry(state, now);
        if !self.sync.is_empty() {
            // A closed write gate never blocks the fetch: only the cache write is gated.
            repaint |= self.sync.poll(state, writes_allowed);
        }
        self.publish_importing(state) || repaint
    }

    /// Tells each row whether its file is still being stored, so it offers no second import.
    fn publish_importing(&self, state: &mut State) -> bool {
        let mut changed = false;
        for row in &mut state.edit.google_clients {
            let importing = self.keychain.saving(&row.id);
            changed |= std::mem::replace(&mut row.importing, importing) != importing;
        }
        changed
    }

    // -----------------------------------------------------------------------------------------
    // Restoring and reconciling the saved list
    // -----------------------------------------------------------------------------------------

    /// Claims every explicit binding before a worker can start.
    fn seed(&self, state: &State) {
        for (account, client) in &state.settings.google_account_clients {
            self.owners.claim(account, client);
        }
    }

    /// Brings the runtimes in line with the saved list and the decoded imports.
    fn reconcile(&mut self, state: &mut State, imports: &mut BTreeMap<String, Config>) -> bool {
        state.sync_google_clients();
        // Every explicit binding is claimed before any worker starts, so a provider can
        // never observe an unowned identity that the person already bound.
        self.seed(state);
        // Check before consuming completions: a second file may have targeted the
        // old instance on the very turn the first write replaces it.
        let before = imports.len();
        imports.retain(|id, _| !self.keychain.saving(id));
        let overlap = imports.len() != before;
        let mut repaint = self.poll_secrets(state) || overlap;
        if overlap {
            state.warnings.oauth_import =
                Some("Ein Import läuft bereits. Wähle die zweite Datei danach erneut aus.".into());
        }

        // A client that left the saved list is retired, not rebuilt. Its pending import is
        // dropped with it, so a decoded file can never resurrect a removed client.
        let listed: BTreeSet<String> = state.settings.google_client_ids.iter().cloned().collect();
        for id in self.clients.keys().cloned().collect::<Vec<_>>() {
            if listed.contains(&id) {
                continue;
            }
            imports.remove(&id);
            repaint |= self.retire(&id, true);
        }

        // A decoded file is applied to exactly one client: the one its public ID names.
        let decoded = std::mem::take(imports);
        for (id, config) in decoded {
            repaint = true;
            if self.secret_pending(state, &id) {
                imports.insert(id, config);
                continue;
            }
            if let Err(config) = self.apply_import(state, &id, config) {
                imports.insert(id, config);
            }
        }

        // A listed client without a runtime, or with a row that was replaced under the same
        // public ID, is built from its saved configuration.
        self.build_retries.retain(|instance, _| {
            state
                .edit
                .google_clients
                .iter()
                .any(|row| row.instance == *instance)
        });
        for id in state.settings.google_client_ids.clone() {
            if self.secret_pending(state, &id) {
                continue;
            }
            let Some(instance) = state.google_client_mut(&id).map(|row| row.instance) else {
                continue;
            };
            if self
                .build_retries
                .get(&instance)
                .is_some_and(|at| *at > state.now.timestamp())
            {
                continue;
            }
            if self
                .clients
                .get(&id)
                .is_some_and(|client| client.instance == instance)
            {
                continue;
            }
            if self.retire(&id, false) {
                repaint = true;
            }
            if self.draining(&id) {
                continue;
            }
            self.build_retries.remove(&instance);
            if let Some(store) = self.secrets.clone() {
                self.load_secret(state, &id, instance, store);
            } else {
                self.restore(state, &id, instance, Ok(None));
            }
            repaint = true;
        }

        repaint
    }

    /// Builds one client's workers from its private configuration.
    fn build(
        &self,
        state: &State,
        config: Config,
    ) -> Result<(accounts::Runtime, sync::Runtime), Error> {
        let Some(factory) = &self.factory else {
            return Err(Error::Configuration);
        };
        let legacy = state.settings.legacy_google_client.as_deref() == Some(config.client_id());
        factory(config, legacy, self.owners.clone())
    }

    /// Installs freshly built workers as one client and starts its inventory read.
    fn adopt(
        &mut self,
        state: &mut State,
        id: &str,
        (mut accounts, calendar): (accounts::Runtime, sync::Runtime),
    ) {
        if let Some(wake) = &self.wake {
            accounts.set_wake(wake.clone());
        }
        let instance = state.google_client_mut(id).map_or(0, |row| row.instance);
        self.build_retries.remove(&instance);
        let started = accounts.recover();
        let retry_at = (!started).then(|| state.now.timestamp().saturating_add(RETRY_SECONDS));
        self.clients.insert(
            id.to_owned(),
            Client {
                instance,
                accounts,
                calendar: Some(calendar),
                inventory: Vec::new(),
                recovered: false,
                retry_at,
            },
        );
    }

    /// True while this client still has work that must settle before it can be dropped.
    ///
    /// Retiring a busy client would drop a completion that may describe a durable write.
    /// The merged coordinator is drained by [`sync::Combined::drained`], which cancels this
    /// client's generation and never another client's.
    fn draining(&mut self, id: &str) -> bool {
        let Self { clients, sync, .. } = self;
        let Some(client) = clients.get_mut(id) else {
            return false;
        };
        let busy = client.accounts.busy();
        match client.calendar {
            Some(_) => busy,
            None => !sync.drained(id) || busy,
        }
    }

    /// Drops one client's workers once they have drained.
    ///
    /// Returns true when the client is gone. A client that still has work keeps its runtime
    /// and is retried on the next turn; no other client waits on it.
    ///
    /// `purge` separates the two reasons a runtime leaves: a client that is gone from the saved
    /// list takes its cached meetings with it, while one that keeps its public ID (a same-id
    /// reconfiguration) leaves its data behind, so a later read failure still shows them.
    fn retire(&mut self, id: &str, purge: bool) -> bool {
        if !self.clients.contains_key(id) {
            return false;
        }
        if self.draining(id) {
            return false;
        }
        if self.clients.get(id).is_some_and(Client::attached) {
            if purge {
                self.sync.remove(id);
            } else {
                self.sync.detach(id);
            }
        }
        self.clients.remove(id);
        true
    }

    // -----------------------------------------------------------------------------------------
    // Imports
    // -----------------------------------------------------------------------------------------

    /// Applies one decoded desktop JSON file to the client its ID names.
    ///
    /// `Err(config)` means the target cannot change yet and the file is kept for the next
    /// turn. A refusal is reported and the file is dropped.
    fn apply_import(&mut self, state: &mut State, id: &str, config: Config) -> Result<(), Config> {
        if state.preview.is_alert() {
            return Err(config);
        }
        if config.client_id() != id || (self.secrets.is_some() && !config.has_secret()) {
            state.warnings.oauth_import = Some(IMPORT_FAILED.into());
            return Ok(());
        }

        if self.clients.contains_key(id) && self.draining(id) {
            return Err(config);
        }
        // Build before replacing anything: a refused file leaves the working client alone.
        let built = match self.build(state, config.clone()) {
            Ok(built) => built,
            Err(error) => {
                state.warnings.oauth_import = Some(message(error).to_owned());
                return Ok(());
            }
        };
        if let Some(store) = self.secrets.clone() {
            self.save_secret(state, id, config, built, store);
        } else {
            self.install_import(state, id, built);
        }
        Ok(())
    }

    fn install_import(
        &mut self,
        state: &mut State,
        id: &str,
        built: (accounts::Runtime, sync::Runtime),
    ) {
        if !state
            .settings
            .google_client_ids
            .iter()
            .any(|saved| saved == id)
        {
            state.dispatch(Action::AddGoogleClient(id.to_owned()));
            if state.google_client_mut(id).is_none() {
                state.warnings.oauth_import = Some(IMPORT_FAILED.into());
                return;
            }
        } else {
            state.replace_google_client(id);
        }
        self.activate_import(state, id, built);
    }

    fn activate_import(
        &mut self,
        state: &mut State,
        id: &str,
        built: (accounts::Runtime, sync::Runtime),
    ) {
        let attached = self
            .clients
            .remove(id)
            .is_some_and(|client| client.attached());
        if attached {
            // The client is not removed, only its session configuration is replaced: the
            // runtime leaves without purging the meetings it already saved, so a failed read
            // after the reimport still shows them.
            self.sync.detach(id);
        }
        self.adopt(state, id, built);
        state.warnings.oauth_import = Some(
            if self.secrets.is_some() {
                IMPORT_APPLIED
            } else {
                "Client übernommen."
            }
            .into(),
        );
    }

    // -----------------------------------------------------------------------------------------
    // Scoped commands
    // -----------------------------------------------------------------------------------------

    /// Applies the requests the reducer queued for one client each.
    ///
    /// The account worker queues requests while busy. A rejected send is terminal.
    fn drain_commands(&mut self, state: &mut State) -> bool {
        if state.edit.client_commands.is_empty() {
            return false;
        }
        let commands = std::mem::take(&mut state.edit.client_commands);
        let mut repaint = false;
        for command in commands {
            match self.command(state, command) {
                Step::Done | Step::Refused => repaint = true,
                Step::Stale => {}
            }
        }
        repaint
    }

    /// Runs one scoped command, or rejects a target that no longer matches.
    fn command(&mut self, state: &mut State, command: ClientCommand) -> Step {
        match command {
            ClientCommand::Connect {
                client,
                instance,
                attempt,
                account,
            } => self.connect(state, &client, instance, attempt, account),
            ClientCommand::Cancel {
                client,
                instance,
                attempt,
            } => self.cancel(state, &client, instance, attempt),
            ClientCommand::Remove {
                client,
                instance,
                account,
            } => self.remove(state, &client, instance, &account),
            // The picker owns this one; it ran before this turn.
            ClientCommand::Import { .. } => Step::Stale,
        }
    }

    /// True when a command's target is still the row it was rendered from.
    fn targets(state: &State, id: &str, instance: u64) -> bool {
        state
            .google_clients()
            .iter()
            .any(|row| row.id == id && row.instance == instance)
    }

    /// Refuses a request on its own row, so the controls stop claiming work that is not
    /// running.
    fn refuse(state: &mut State, id: &str, text: &'static str) {
        Self::row(state, id, |row| {
            row.connecting = false;
            row.attempt = None;
            row.status = Some(text.to_owned());
        });
    }

    fn connect(
        &mut self,
        state: &mut State,
        id: &str,
        instance: u64,
        attempt: u64,
        account: Option<String>,
    ) -> Step {
        if !Self::targets(state, id, instance) {
            return Step::Stale;
        }
        if let Some(account) = &account
            && state.account_client_id(account) != Some(id)
        {
            Self::refuse(state, id, ACCOUNT_UNBOUND);
            return Step::Refused;
        }
        let row = state
            .google_clients()
            .into_iter()
            .find(|row| row.id == id && row.instance == instance);
        let Some(row) = row else {
            return Step::Stale;
        };
        if !row.ready {
            Self::refuse(state, id, NOT_READY);
            return Step::Refused;
        }
        if row.connecting && row.attempt.is_some_and(|shown| shown != attempt) {
            // A different attempt is in flight; cancelling it is a separate request.
            Self::refuse(state, id, BUSY);
            return Step::Refused;
        }
        let Some(client) = self.clients.get_mut(id) else {
            Self::refuse(state, id, NOT_READY);
            return Step::Refused;
        };
        if !client.accounts.connect(account) {
            Self::refuse(state, id, BUSY);
            return Step::Refused;
        }
        Self::row(state, id, |row| {
            row.connecting = true;
            row.attempt = Some(attempt);
            row.status = None;
        });
        Step::Done
    }

    fn cancel(&mut self, state: &mut State, id: &str, instance: u64, attempt: u64) -> Step {
        if !Self::targets(state, id, instance) {
            return Step::Stale;
        }
        // The reducer spends the row's attempt key when it asks to cancel, so a spent key
        // ("connecting" with no attempt) is the normal case here. A row that shows a
        // *different* attempt belongs to a later sign-in and must not be cancelled.
        let row = state
            .google_clients()
            .into_iter()
            .find(|row| row.id == id && row.instance == instance);
        let Some(row) = row else {
            return Step::Stale;
        };
        if !row.connecting || row.attempt.is_some_and(|shown| shown != attempt) {
            return Step::Stale;
        }
        let Some(client) = self.clients.get_mut(id) else {
            return Step::Stale;
        };
        client.accounts.cancel();
        // An attempt the worker had not started yet, or one that already answered, ends
        // here: no completion will arrive to clear the row.
        let idle = !client.accounts.busy();
        if idle {
            Self::refuse(state, id, CANCELLED);
            state.connect_finished();
        }
        Step::Done
    }

    fn remove(&mut self, state: &mut State, id: &str, instance: u64, account: &str) -> Step {
        if !Self::targets(state, id, instance) {
            return Step::Stale;
        }
        // A removal is confirmed against this client and this account only.
        if state.account_client_id(account) != Some(id) || state.account(account).is_none() {
            return Step::Stale;
        }
        let Some(client) = self.clients.get_mut(id) else {
            return Step::Stale;
        };
        if !client.accounts.remove(account.to_owned()) {
            Self::status(state, id, REMOVE_FAILED);
            return Step::Refused;
        }
        Self::status(state, id, "");
        Step::Done
    }

    // -----------------------------------------------------------------------------------------
    // Worker completions
    // -----------------------------------------------------------------------------------------

    /// Applies every completion, one client at a time, in any order.
    fn settle(&mut self, state: &mut State, now: i64) -> bool {
        let ids: Vec<String> = self.clients.keys().cloned().collect();
        let mut repaint = false;
        let mut inventory = false;
        for id in ids {
            while let Some(completion) = self
                .clients
                .get_mut(&id)
                .and_then(|client| client.accounts.take())
            {
                repaint = true;
                inventory |= self.complete(state, &id, completion, now);
            }
        }
        if inventory {
            self.publish(state);
        }
        repaint
    }

    /// Applies one completion. Returns true when the confirmed inventory changed.
    fn complete(
        &mut self,
        state: &mut State,
        id: &str,
        completion: accounts::Completion,
        now: i64,
    ) -> bool {
        match completion {
            accounts::Completion::Recovered(result) => match result {
                Ok(identities) => self.recovered(state, id, identities),
                Err(error) => {
                    state
                        .diagnostics
                        .step(crate::diagnostics::Step::ClientRecovery, Some(error));
                    Self::status(state, id, message(error));
                    if let Some(client) = self.clients.get_mut(id) {
                        client.retry_at =
                            (!client.recovered).then(|| now.saturating_add(RETRY_SECONDS));
                    }
                    false
                }
            },
            accounts::Completion::Connected(expected, result) => {
                self.signed_in(state, id, expected, result)
            }
            accounts::Completion::PreviousCommit(expected, identity) => {
                self.signed_in(state, id, expected, Ok(identity))
            }
            accounts::Completion::Removed(account, result) => match result {
                Ok(()) => {
                    let Some(client) = self.clients.get_mut(id) else {
                        return false;
                    };
                    let before = client.inventory.len();
                    client.inventory.retain(|row| row.id != account);
                    self.owners.release(&account, id);
                    Self::status(state, id, "");
                    if before != client.inventory.len() {
                        // The durable copy loses this account too, and only this account: a
                        // restart cannot restore meetings whose access was removed.
                        self.sync.remove_account(&account);
                        return true;
                    }
                    false
                }
                Err(_) => {
                    Self::status(state, id, REMOVE_FAILED);
                    false
                }
            },
        }
    }

    /// Applies a validated inventory read: rows, ready state and calendar attachment.
    ///
    /// A read that names an identity another client owns is **rejected as a whole**: the
    /// report is ambiguous, so none of it is adopted. The client keeps the rows it already
    /// had, another client's rows are untouched, and no calendar joins the merged
    /// coordinator on evidence that contradicts the ownership registry.
    fn recovered(&mut self, state: &mut State, id: &str, identities: Vec<Identity>) -> bool {
        if identities.iter().any(|identity| {
            state
                .account_client_id(&identity.id)
                .is_some_and(|owner| owner != id)
        }) {
            state.diagnostics.step(
                crate::diagnostics::Step::ClientRecovery,
                Some(Error::Conflict),
            );
            Self::status(state, id, CONFLICT);
            if let Some(client) = self.clients.get_mut(id) {
                client.retry_at = (!client.recovered)
                    .then(|| state.now.timestamp().saturating_add(RETRY_SECONDS));
            }
            return false;
        }
        state
            .diagnostics
            .step(crate::diagnostics::Step::ClientRecovery, None);
        // An identity with no binding is not the same as a conflict: missing evidence is
        // never permission to assign, so it is left out and its row is preserved as it is.
        let rows: Vec<Account> = identities
            .into_iter()
            .filter(|identity| state.account_client_id(&identity.id) == Some(id))
            .filter_map(|identity| lifecycle::account(state, identity).ok())
            .collect();
        Self::status(state, id, "");
        let changed = self
            .clients
            .get(id)
            .is_none_or(|client| client.inventory != rows);
        if let Some(client) = self.clients.get_mut(id) {
            client.inventory = rows;
            client.recovered = true;
            client.retry_at = None;
        }
        Self::row(state, id, |row| row.ready = true);
        self.attach(id);
        changed
    }

    /// Applies a sign-in answer: the expected account only, and only for this client.
    fn signed_in(
        &mut self,
        state: &mut State,
        id: &str,
        expected: Option<String>,
        result: Result<Identity, Error>,
    ) -> bool {
        Self::row(state, id, |row| {
            row.connecting = false;
            row.attempt = None;
        });
        state.connect_finished();
        use crate::diagnostics::Step::Authentication;
        let identity = match result {
            Ok(identity) if expected.as_deref().is_none_or(|want| want == identity.id) => identity,
            Ok(_) => {
                state
                    .diagnostics
                    .step(Authentication, Some(Error::AccountMismatch));
                Self::status(state, id, MISMATCH);
                return false;
            }
            Err(error) => {
                state.diagnostics.step(Authentication, Some(error));
                Self::status(state, id, message(error));
                return false;
            }
        };
        let Ok(account) = lifecycle::account(state, identity) else {
            state
                .diagnostics
                .step(Authentication, Some(Error::InvalidResponse));
            Self::status(state, id, GENERIC);
            return false;
        };
        // An identity somebody already bound keeps that owner: a later sign-in never
        // transfers it and never copies its credentials.
        let owner = state.account_client_id(&account.id).map(str::to_owned);
        if owner.as_deref().is_some_and(|owner| owner != id) {
            state
                .diagnostics
                .step(Authentication, Some(Error::Conflict));
            Self::status(state, id, ACCOUNT_OWNED);
            return false;
        }
        let bound = owner.is_some();
        if !self.owners.claim(&account.id, id) {
            state
                .diagnostics
                .step(Authentication, Some(Error::Conflict));
            Self::status(state, id, ACCOUNT_OWNED);
            return false;
        }
        Self::status(state, id, "");
        let Some(client) = self.clients.get_mut(id) else {
            return false;
        };
        match client.inventory.iter_mut().find(|row| row.id == account.id) {
            Some(row) => *row = account.clone(),
            None => client.inventory.push(account.clone()),
        }
        if bound {
            state.diagnostics.step(Authentication, None);
            // The identity did not change, so the recorded fetch inputs did not either: only a
            // request that ignores the generation fetches its meetings again. Exactly this
            // client is asked; a peer keeps its own fetch.
            self.sync.request_client(id, state);
            return true;
        }
        // The first publish is what puts the confirmed account into the inventory; only then
        // can the state layer validate the binding it is asked to save.
        self.publish(state);
        if state.bind_account_client(&account.id, id) {
            state.diagnostics.step(Authentication, None);
            self.sync.request_client(id, state);
            return true;
        }
        if let Some(client) = self.clients.get_mut(id) {
            client.inventory.retain(|row| row.id != account.id);
        }
        self.publish(state);
        state
            .diagnostics
            .step(Authentication, Some(Error::Conflict));
        Self::status(state, id, ACCOUNT_OWNED);
        false
    }

    /// Moves a validated client's calendar into the merged coordinator.
    fn attach(&mut self, id: &str) {
        let Some(mut calendar) = self
            .clients
            .get_mut(id)
            .and_then(|client| client.calendar.take())
        else {
            return;
        };
        if let Some(wake) = &self.wake {
            calendar.set_completion_wake(wake.clone());
        }
        self.sync.insert(id.to_owned(), calendar);
        if let Some(wake) = &self.wake {
            self.sync.set_wake(wake.clone());
        }
    }

    // -----------------------------------------------------------------------------------------
    // Merged publication
    // -----------------------------------------------------------------------------------------

    /// Publishes every client's confirmed inventory as one account list.
    ///
    /// A client that has validated its inventory is authoritative for the accounts bound to
    /// it: an account it no longer confirms is gone, and its row leaves with its calendars
    /// and meetings. A client that never validated a read (or has no runtime at all) is not
    /// authoritative, so the rows the person already had stay exactly as they are. An
    /// unbound row is never touched.
    fn publish(&self, state: &mut State) {
        let mut merged: Vec<Account> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for existing in &state.accounts {
            if !seen.insert(existing.id.clone()) {
                continue;
            }
            let Some(client) = state
                .account_client_id(&existing.id)
                .and_then(|client| self.clients.get(client))
            else {
                // No runtime, or no evidence at all: keep the row the person has.
                merged.push(existing.clone());
                continue;
            };
            if !client.recovered {
                // An unvalidated read is not authority to delete anything.
                merged.push(existing.clone());
                continue;
            }
            // A validated inventory that no longer lists this account is a confirmed removal.
            if let Some(confirmed) = client.inventory.iter().find(|row| row.id == existing.id) {
                // Every confirmed row keeps the live choice the person made here: a paused
                // account stays paused when a peer publishes, and only a fresh inventory the
                // person acts on can change it.
                let mut row = confirmed.clone();
                row.enabled = existing.enabled;
                merged.push(row);
            }
        }
        for id in &state.settings.google_client_ids {
            let Some(client) = self.clients.get(id) else {
                continue;
            };
            for account in &client.inventory {
                if seen.insert(account.id.clone()) {
                    merged.push(account.clone());
                }
            }
        }
        state.publish_accounts(merged);
    }

    // -----------------------------------------------------------------------------------------
    // Retrying a failed inventory read
    // -----------------------------------------------------------------------------------------

    /// Starts the inventory read again for a client whose last attempt failed.
    ///
    /// Only that client is retried; a second client's healthy runtime is untouched.
    fn retry(&mut self, state: &mut State, now: i64) -> bool {
        let due: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, client)| !client.recovered && client.retry_at.is_some_and(|at| at <= now))
            .map(|(id, _)| id.clone())
            .collect();
        let mut repaint = false;
        for id in due {
            repaint = true;
            let started = self
                .clients
                .get_mut(&id)
                .is_some_and(|client| client.accounts.recover());
            if let Some(client) = self.clients.get_mut(&id) {
                client.retry_at = (!started).then(|| now.saturating_add(RETRY_SECONDS));
            }
            if !started {
                Self::status(state, &id, INVENTORY_FAILED);
            }
        }
        repaint
    }

    // -----------------------------------------------------------------------------------------
    // Small row helpers
    // -----------------------------------------------------------------------------------------

    /// Writes one row's safe status. An empty string is "no status".
    fn status(state: &mut State, id: &str, text: &'static str) {
        Self::row(state, id, |row| {
            row.status = (!text.is_empty()).then(|| text.to_owned());
        });
    }

    fn row(state: &mut State, id: &str, change: impl FnOnce(&mut GoogleClient)) {
        if let Some(row) = state.google_client_mut(id) {
            change(row);
        }
    }
}

/// One short, safe German line for a failed provider call.
fn message(error: Error) -> &'static str {
    match error {
        Error::Configuration => CONFIGURATION,
        Error::Cancelled => CANCELLED,
        Error::Timeout => TIMEOUT,
        Error::AccountMismatch => MISMATCH,
        Error::Storage => STORAGE,
        Error::Busy => BUSY,
        Error::Reconnect => RECONNECT,
        Error::Denied => DENIED,
        Error::Network => OFFLINE,
        Error::Conflict => CONFLICT,
        Error::Browser | Error::Callback | Error::InvalidResponse => GENERIC,
    }
}

#[cfg(test)]
mod tests;
