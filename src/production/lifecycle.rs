//! Account operations finish on the host turn, before the coordinator commits a fetch.
use super::{AUTH_UNAVAILABLE, Session, accounts, sync};
use crate::google::{Config, Error};
use crate::state::{Account, Action, ClientCommand, Effect, State};
use shield_engine::sync::Account as Identity;

pub(super) type Factory =
    Box<dyn Fn(Config) -> Result<(accounts::Runtime, sync::Runtime), Error> + Send>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Inventory {
    Reading,
    Ready,
    Unavailable(i64),
}

impl Inventory {
    pub(super) fn retry(state: &State) -> Self {
        Self::Unavailable(state.now.timestamp().saturating_add(30))
    }
}

fn desktop_secret(read: impl FnOnce(&str) -> Option<String>) -> Option<String> {
    let value = read("MEETING_SHIELD_GOOGLE_CLIENT_SECRET")?;
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
#[test]
fn an_external_secret_is_never_reused_for_another_client() {
    let read = |key: &str| match key {
        "MEETING_SHIELD_GOOGLE_CLIENT_ID" => Some("first".into()),
        "MEETING_SHIELD_GOOGLE_CLIENT_SECRET" => Some("synthetic-marker".into()),
        _ => None,
    };
    assert!(desktop_secret_for("second", read).is_none());
    assert!(desktop_secret_for("first", read).is_some());
    for paired in [None, Some("another")] {
        assert!(
            desktop_secret_for("first", |key| {
                assert_eq!(
                    key, "MEETING_SHIELD_GOOGLE_CLIENT_ID",
                    "must not read an unpaired secret"
                );
                paired.map(str::to_owned)
            })
            .is_none()
        );
    }
}

fn desktop_secret_for(client: &str, read: impl Fn(&str) -> Option<String>) -> Option<String> {
    if read("MEETING_SHIELD_GOOGLE_CLIENT_ID")?.trim() != client {
        return None;
    }
    desktop_secret(read)
}

fn manual_config(client: &str) -> Config {
    #[cfg(not(test))]
    let secret = desktop_secret_for(client, |key| std::env::var(key).ok());
    #[cfg(test)]
    let secret = None;
    Config::new(client.to_owned(), secret)
}

/// The session configuration for one saved client ID.
///
/// The public ID is the whole configuration. A secret is added only when the environment
/// names this **exact** client: the environment value is compared byte for byte, so one
/// client can never pick up another client's secret through a trimmed or loosely matched
/// value. A missing or unpaired secret is not an error; the import path supplies the secret
/// when the person chose a file.
pub(super) fn persisted(client: &str) -> Config {
    Config::new(client.to_owned(), environment_secret(client))
}

#[cfg(not(test))]
fn environment_secret(client: &str) -> Option<String> {
    if std::env::var("MEETING_SHIELD_GOOGLE_CLIENT_ID")
        .ok()
        .as_deref()
        != Some(client)
    {
        return None;
    }
    let secret = std::env::var("MEETING_SHIELD_GOOGLE_CLIENT_SECRET").ok()?;
    (!secret.trim().is_empty()).then(|| secret.trim().to_owned())
}

#[cfg(test)]
fn environment_secret(_client: &str) -> Option<String> {
    None
}

#[cfg(test)]
#[test]
fn external_desktop_secret_is_optional_and_trimmed() {
    assert!(desktop_secret(|_| None).is_none());
    assert!(desktop_secret(|_| Some("  ".into())).is_none());
    assert_eq!(
        desktop_secret(|key| {
            assert_eq!(key, "MEETING_SHIELD_GOOGLE_CLIENT_SECRET");
            Some("  synthetic-marker\n".into())
        })
        .as_deref(),
        Some("synthetic-marker")
    );
}

/// Builds one live client's workers, in that client's own credential namespace.
///
/// This constructor is reachable only from the production session. Every live client gets
/// its provider here: there is no unscoped production path, and the shared ownership
/// registry is handed to the provider so a conflicting identity can never take another
/// client's credentials.
#[cfg(not(test))]
pub(super) fn client(
    config: Config,
    legacy: bool,
    owners: crate::google::ClientOwners,
) -> Result<(accounts::Runtime, sync::Runtime), Error> {
    use crate::google::{Google, Provider};
    use crate::native::{
        browser::{Environment, Mac},
        exec::SystemRunner,
    };
    use std::sync::Arc;
    let path = crate::storage::store()
        .map_err(|_| Error::Storage)?
        .cache_path();
    let provider: Arc<dyn Provider> = Arc::new(Google::for_client(config, legacy, owners)?);
    let cache = shield_engine::sync::SyncCache::load(&path).unwrap_or_default();
    let calendar = sync::Runtime::from_provider(provider.clone(), cache, path);
    let browser = Mac::live(SystemRunner::live());
    let accounts =
        accounts::Runtime::new(provider, Arc::new(move |url| browser.open_url(url).is_ok()));
    Ok((accounts, calendar))
}

impl Session {
    pub(super) fn attach_accounts(&mut self, mut runtime: accounts::Runtime) {
        if let Some(wake) = &self.sync_wake {
            runtime.set_wake(wake.clone());
        }
        self.accounts = Some(runtime);
    }

    pub(super) fn client_change_pending(&self, state: &State) -> bool {
        self.provider_factory.is_some()
            && (self.desktop.pending.is_some()
                || self.configured_client.as_deref()
                    != Some(state.settings.google_client_id.trim()))
    }

    pub(super) fn configure_accounts(&mut self, state: &mut State) -> bool {
        let Some(factory) = &self.provider_factory else {
            return false;
        };
        if !self.client_change_pending(state) {
            state.settings.has_client_configuration = self.accounts.is_some();
            return false;
        }
        // Settings holds the latest requested ID. Both workers may write to
        // the shared store even during reads. Drain them before clear or swap.
        if state.preview.is_alert()
            || self
                .sync
                .as_mut()
                .is_some_and(|calendar| !calendar.drained())
            || self.accounts.as_ref().is_some_and(accounts::Runtime::busy)
            || state
                .effects
                .iter()
                .any(|e| matches!(e, Effect::RemoveAccount(_)))
        {
            return false;
        }
        if let Some(calendar) = self.sync.as_mut() {
            calendar.set_writes_allowed(self.services.writes_allowed());
            calendar.retire(state);
        }
        // Build from the opaque config before replacing anything. A failed
        // import must leave both the old provider and its saved ID usable.
        let imported = if let Some((_, config)) = self.desktop.pending.take() {
            let id = config.client_id().to_owned();
            let Ok(runtimes) = factory(config) else {
                state.warnings.oauth_import = Some(
                    "Couldn’t apply this file. Your previous client is still selected.".into(),
                );
                return false;
            };
            state.dispatch(Action::SetGoogleClientId(id));
            state.warnings.oauth_import = Some(
                "Client imported. Choose the file again after restart to use its secret.".into(),
            );
            Some(runtimes)
        } else {
            None
        };
        let client = state.settings.google_client_id.trim().to_owned();
        self.configured_client = Some(client.clone());
        self.accounts = None;
        self.sync = None;
        state.warnings.agenda_coverage = crate::state::AgendaCoverage::Unknown;
        for event in &mut state.events {
            event.from_cache = true;
        }
        state.refresh();
        self.services.attach_sync(false);
        self.inventory = Inventory::Ready;
        state.settings.has_client_configuration = false;
        if client.is_empty() {
            if !state.accounts.is_empty() {
                state.warnings.status = Some(AUTH_UNAVAILABLE.into());
            }
            return true;
        }
        match imported.map_or_else(|| factory(manual_config(&client)), Ok) {
            Ok((accounts, calendar)) => {
                self.attach_accounts(accounts);
                self.attach_sync(calendar);
                state.settings.has_client_configuration = true;
                state.warnings.status = None;
            }
            Err(error) => state.warnings.status = Some(message(error).into()),
        }
        true
    }

    pub(super) fn recover_accounts(&mut self, state: &mut State) {
        if let Some(runtime) = &mut self.accounts {
            if runtime.recover() {
                self.inventory = Inventory::Reading;
            } else {
                self.inventory = Inventory::retry(state);
                state.warnings.status = Some(message(Error::Storage).into());
            }
        }
    }

    pub(super) fn poll_accounts(&mut self, state: &mut State) -> bool {
        if self.clients.active() {
            // A live session addresses exactly one client per request, and only the scoped
            // commands carry that target. A legacy effect has no validated client, so it is
            // dropped here: it must never reach a provider, and the action that queued it
            // already sent its scoped request.
            state.effects.retain(|effect| {
                !matches!(
                    effect,
                    Effect::Reconnect
                        | Effect::ReconnectAccount(_)
                        | Effect::CancelConnect
                        | Effect::RemoveAccount(_)
                )
            });
            return false;
        }
        let mut changed = self.reconcile_client_commands(state);
        let mut other = Vec::new();
        for effect in state.take_effects() {
            if !matches!(
                effect,
                Effect::Reconnect
                    | Effect::ReconnectAccount(_)
                    | Effect::CancelConnect
                    | Effect::RemoveAccount(_)
            ) {
                other.push(effect);
                continue;
            }
            changed = true;
            if state.preview.is_alert() {
                continue;
            }
            let sign_in = !matches!(effect, Effect::RemoveAccount(_));
            if let Err(error) = self.account_action(state, effect) {
                if sign_in {
                    state.connect_finished();
                }
                state.warnings.status = Some(message(error).into());
            }
        }
        state.effects = other;
        while let Some(done) = self.accounts.as_mut().and_then(accounts::Runtime::take) {
            changed = true;
            let recovery = matches!(done, accounts::Completion::Recovered(_));
            if matches!(done, accounts::Completion::Connected(..)) {
                state.connect_finished();
            }
            let result = publish(state, done);
            if recovery {
                self.inventory = if result.is_ok() {
                    Inventory::Ready
                } else {
                    Inventory::retry(state)
                };
            }
            match result {
                Ok(()) => state.warnings.status = None,
                Err(error) => {
                    state.warnings.status = Some(message(error).into());
                }
            }
        }
        changed
    }

    /// Routes a scoped request through the one provider this session actually owns.
    ///
    /// The reducer records the person's intent, not this session's capability: an action can
    /// leave a scoped [`ClientCommand`] and its legacy [`Effect`] side by side. A session with
    /// the live clients runtime serves the command and drops the effect; this one owns a single
    /// provider, so it serves the legacy effect and retires the duplicate command here. Nothing
    /// runs twice, and a request this session cannot serve fails closed with the same line the
    /// legacy path already uses.
    ///
    /// The persisted migration marker plays no part in this decision: capability does.
    fn reconcile_client_commands(&mut self, state: &mut State) -> bool {
        if state.edit.client_commands.is_empty() {
            return false;
        }
        let commands = state.take_client_commands();
        for command in commands {
            match command {
                ClientCommand::Import { .. } => {
                    // The single saved client's picker is asked for with its own effect.
                    state.effects.push(Effect::ImportDesktopJson);
                }
                ClientCommand::Connect {
                    client, account, ..
                } => {
                    let legacy = state.effects.iter().any(|effect| {
                        matches!(effect, Effect::Reconnect | Effect::ReconnectAccount(_))
                    });
                    if legacy {
                        // The effect beside this command is this session's route.
                        continue;
                    }
                    if self.legacy_connect(state, account) {
                        continue;
                    }
                    Self::end_row(state, &client, AUTH_UNAVAILABLE);
                }
                ClientCommand::Cancel { client, .. } => {
                    let legacy = state
                        .effects
                        .iter()
                        .any(|effect| matches!(effect, Effect::CancelConnect));
                    if legacy {
                        continue;
                    }
                    match self.accounts.as_mut() {
                        Some(runtime) => runtime.cancel(),
                        None => Self::end_row(state, &client, AUTH_UNAVAILABLE),
                    }
                }
                ClientCommand::Remove {
                    client, account, ..
                } => {
                    // One removal only: the confirmation queued this request beside the
                    // legacy effect, and exactly one route may run.
                    state.effects.retain(
                        |effect| !matches!(effect, Effect::RemoveAccount(id) if *id == account),
                    );
                    self.legacy_remove(state, &client, &account);
                }
            }
        }
        true
    }

    /// Starts one sign-in on the single provider, when this session has one.
    ///
    /// A closed write gate refuses it, exactly as [`Session::account_action`] does: a sign-in
    /// writes a credential, and writing one after a failed read would replace what the app
    /// could not read.
    fn legacy_connect(&mut self, state: &mut State, account: Option<String>) -> bool {
        if !self.services.writes_allowed() || state.preview.is_alert() {
            return false;
        }
        let Some(runtime) = self.accounts.as_mut() else {
            return false;
        };
        if !runtime.connect(account) {
            return false;
        }
        state.warnings.connecting = true;
        true
    }

    /// Removes one account through the single provider, when this session has one.
    fn legacy_remove(&mut self, state: &mut State, client: &str, account: &str) {
        if !self.services.writes_allowed() {
            Self::end_row(state, client, message(Error::Storage));
            return;
        }
        let Some(runtime) = self.accounts.as_mut() else {
            Self::end_row(state, client, AUTH_UNAVAILABLE);
            return;
        };
        if !runtime.remove(account.to_owned()) {
            Self::end_row(state, client, message(Error::Busy));
        }
    }

    /// Ends a scoped control this session cannot serve, without claiming progress.
    fn end_row(state: &mut State, client: &str, message: &'static str) {
        if let Some(row) = state.google_client_mut(client) {
            row.connecting = false;
            row.attempt = None;
            row.status = Some(message.to_owned());
        }
        state.connect_finished();
        state.warnings.status = Some(message.to_owned());
    }

    fn account_action(&mut self, state: &mut State, effect: Effect) -> Result<(), Error> {
        if self.client_change_pending(state)
            && matches!(effect, Effect::Reconnect | Effect::ReconnectAccount(_))
        {
            return Err(Error::Busy);
        }
        let runtime = self.accounts.as_mut().ok_or(Error::Configuration)?;
        if matches!(effect, Effect::CancelConnect) {
            runtime.cancel();
            state.connect_finished();
            state.warnings.status = Some(message(Error::Cancelled).into());
            return Ok(());
        }
        if !self.services.writes_allowed() {
            return Err(Error::Storage);
        }
        let started = match effect {
            Effect::Reconnect => runtime.connect(None),
            Effect::ReconnectAccount(id) if state.account(&id).is_some() => {
                runtime.connect(Some(id))
            }
            Effect::RemoveAccount(id) if state.account(&id).is_some() => runtime.remove(id),
            _ => return Err(Error::AccountMismatch),
        };
        if !started {
            return Err(Error::Busy);
        }
        state.warnings.status = None;
        Ok(())
    }
}

/// One provider identity as a row, keeping the local enabled choice and any known address.
pub(super) fn account(state: &State, identity: Identity) -> Result<Account, Error> {
    if identity.id.trim().is_empty() {
        return Err(Error::InvalidResponse);
    }
    let old = state.account(&identity.id);
    let email = Account::address(&identity.id)
        .or_else(|| old.and_then(|a| Account::address(&a.email)))
        .unwrap_or_default()
        .to_owned();
    let name = identity.display_name.trim();
    let display_name = if name.is_empty()
        || name.chars().any(char::is_control)
        || (name == identity.id && email.is_empty())
    {
        "Google-Konto".to_owned()
    } else {
        name.to_owned()
    };
    Ok(Account {
        id: identity.id,
        display_name,
        email,
        enabled: old.is_none_or(|a| a.enabled),
    })
}

fn publish(state: &mut State, done: accounts::Completion) -> Result<(), Error> {
    use accounts::Completion;
    let mut inventory = state.accounts.clone();
    match done {
        Completion::Recovered(result) => {
            inventory.clear();
            for identity in result? {
                if inventory.iter().any(|a| a.id == identity.id) {
                    return Err(Error::InvalidResponse);
                }
                inventory.push(account(state, identity)?);
            }
        }
        Completion::Connected(_, Err(error)) => return Err(error),
        Completion::Connected(expected, Ok(identity))
        | Completion::PreviousCommit(expected, identity) => {
            if expected.is_some_and(|id| id != identity.id || state.account(&id).is_none()) {
                return Err(Error::AccountMismatch);
            }
            let next = account(state, identity)?;
            if let Some(existing) = inventory.iter_mut().find(|a| a.id == next.id) {
                *existing = next;
                if state.accounts == inventory {
                    state.effects.push(Effect::Refresh);
                }
            } else {
                inventory.push(next);
            }
        }
        Completion::Removed(id, result) => {
            result?;
            inventory.retain(|a| a.id != id);
        }
    }
    state.publish_accounts(inventory);
    Ok(())
}

fn message(error: Error) -> &'static str {
    match error {
        Error::Configuration => AUTH_UNAVAILABLE,
        Error::Cancelled => "Google sign-in cancelled.",
        Error::Timeout => "Google sign-in timed out. Try again.",
        Error::AccountMismatch => "Choose the same Google account to reconnect.",
        Error::Storage => "Account storage is unavailable. Check Keychain access and try again.",
        Error::Busy => "An account operation is already in progress.",
        Error::Reconnect => "Reconnect the affected Google account in Settings.",
        _ => "Google could not complete the request. Try again.",
    }
}
