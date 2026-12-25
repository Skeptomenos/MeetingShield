//! One outstanding Keychain operation per public client ID. The host only polls
//! completions; a locked item cannot stall another client's calendar or reminders.
use super::*;
use crate::state::Effect;
use std::sync::{Mutex, mpsc};

const SAVE_FAILED: &str =
    "Der Schlüsselbund konnte die Zugangsdaten nicht speichern. Importiere die Datei erneut.";
const DELETE_FAILED: &str = "Die Zugangsdaten sind noch im Schlüsselbund. Prüfe den Zugriff. Meeting Shield versucht es erneut.";

type Workers = (accounts::Runtime, sync::Runtime);
type Reply = Result<Option<Config>, Error>;

enum Operation {
    CheckNew(Config, Box<Workers>),
    Load(u64),
    Save(Option<u64>, Box<Workers>),
    Delete,
}

#[derive(Default)]
pub(super) struct Pending {
    jobs: BTreeMap<String, (Operation, mpsc::Receiver<Reply>)>,
    // A provider can still be finishing an account operation when a rotation lands.
    ready: BTreeMap<String, (Option<u64>, Box<Workers>)>,
    registering: BTreeMap<String, (u64, Box<Workers>)>,
    staging: BTreeMap<String, (Config, Box<Workers>)>,
    // A successful deletion must be acknowledged on disk before a new write is safe.
    clearing: BTreeSet<String>,
    pub(super) retry_save: Option<i64>,
    deferred_save: bool,
    pub(super) saved: BTreeSet<String>,
    pub(super) removals: BTreeMap<String, i64>,
    wake: Arc<Mutex<Option<sync::Wake>>>,
}

impl Pending {
    pub(super) fn set_wake(&self, wake: sync::Wake) {
        *self.wake.lock().unwrap_or_else(|e| e.into_inner()) = Some(wake.clone());
        // Host registration follows Session::initial. A fast read may have sent
        // its only completion before there was a callback to notify.
        if !self.jobs.is_empty() {
            wake();
        }
    }

    pub(super) fn saving(&self, id: &str) -> bool {
        self.staging.contains_key(id)
            || self.registering.contains_key(id)
            || self.ready.contains_key(id)
            || matches!(
                self.jobs.get(id),
                Some((Operation::Save(..) | Operation::CheckNew(..), _))
            )
    }

    pub(super) fn busy(&self, id: &str) -> bool {
        self.jobs.contains_key(id)
            || self.saving(id)
            || self.removals.contains_key(id)
            || self.clearing.contains(id)
    }

    fn submit(
        &mut self,
        id: &str,
        operation: Operation,
        run: impl FnOnce() -> Reply + Send + 'static,
    ) {
        let (send, receive) = mpsc::channel();
        let wake = self.wake.clone();
        self.jobs.insert(id.to_owned(), (operation, receive));
        // A failed spawn drops the sender; the same disconnected result handles worker loss.
        let result = std::thread::Builder::new()
            .name("meeting-shield-client-store".into())
            .spawn(move || {
                let _ = send.send(run());
                let notify = wake.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(notify) = notify {
                    notify();
                }
            });
        if result.is_err() {
            let notify = self.wake.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(notify) = notify {
                notify();
            }
        }
    }
}

impl Runtime {
    pub(super) fn secret_pending(&self, state: &State, id: &str) -> bool {
        self.keychain.busy(id)
            || (self.secrets.is_some()
                && state
                    .settings
                    .pending_secret_deletions
                    .iter()
                    .any(|key| key == id))
    }

    pub(super) fn load_secret(
        &mut self,
        state: &mut State,
        id: &str,
        instance: u64,
        store: Arc<dyn ClientSecrets>,
    ) {
        Self::row(state, id, |row| row.ready = false);
        let key = id.to_owned();
        self.keychain
            .submit(id, Operation::Load(instance), move || store.load(&key));
    }

    pub(super) fn restore(&mut self, state: &mut State, id: &str, instance: u64, result: Reply) {
        let built = result.and_then(|stored| {
            let config = match stored {
                Some(config) if config.client_id() == id && config.has_secret() => config,
                Some(_) => return Err(Error::Storage),
                None => lifecycle::persisted(id),
            };
            self.build(state, config)
        });
        match built {
            Ok(workers) => self.adopt(state, id, workers),
            Err(error) => {
                state
                    .diagnostics
                    .step(crate::diagnostics::Step::ClientRecovery, Some(error));
                self.build_retries.insert(
                    instance,
                    state.now.timestamp().saturating_add(RETRY_SECONDS),
                );
                Self::row(state, id, |row| {
                    row.ready = false;
                    row.status = Some(message(error).to_owned());
                });
            }
        }
    }

    pub(super) fn save_secret(
        &mut self,
        state: &mut State,
        id: &str,
        config: Config,
        built: Workers,
        store: Arc<dyn ClientSecrets>,
    ) {
        let target = state.google_client_mut(id).map(|row| row.instance);
        if target.is_none() {
            // Never put a previously stored credential under a rollback marker.
            let key = id.to_owned();
            self.keychain.submit(
                id,
                Operation::CheckNew(config, Box::new(built)),
                move || store.load(&key),
            );
            return;
        }
        self.keychain
            .submit(id, Operation::Save(target, Box::new(built)), move || {
                store.save(&config).map(|()| None)
            });
    }

    pub(in crate::production) fn settings_result(&mut self, state: &mut State, saved: bool) {
        if saved {
            self.keychain.retry_save = None;
            let cleared = !self.keychain.clearing.is_empty();
            self.keychain.clearing.clear();
            self.settings_saved(state);
            if let Some(store) = &self.secrets {
                for (id, (config, built)) in std::mem::take(&mut self.keychain.staging) {
                    if state.settings.pending_secret_deletions.contains(&id) {
                        state
                            .settings
                            .staged_secret_imports
                            .retain(|key| key != &id);
                        continue;
                    }
                    let store = store.clone();
                    self.keychain
                        .submit(&id, Operation::Save(None, built), move || {
                            store.save(&config).map(|()| None)
                        });
                }
            }
            if cleared && let Some(wake) = &self.wake {
                wake();
            }
            if !state.preview.is_alert() {
                for (id, (instance, built)) in std::mem::take(&mut self.keychain.registering) {
                    if Self::targets(state, &id, instance)
                        && !state.settings.pending_secret_deletions.contains(&id)
                    {
                        self.activate_import(state, &id, *built);
                    }
                }
            }
        } else if !self.keychain.staging.is_empty()
            || !self.keychain.registering.is_empty()
            || !self.keychain.clearing.is_empty()
            || !state.settings.pending_secret_deletions.is_empty()
        {
            self.keychain.retry_save = Some(state.now.timestamp().saturating_add(RETRY_SECONDS));
            state.warnings.oauth_import = Some("Einstellungen konnten nicht gespeichert werden. Meeting Shield versucht es erneut.".into());
        } else if self.secrets.is_some()
            && state.warnings.oauth_import.as_deref() == Some(IMPORT_APPLIED)
            && state
                .settings
                .google_client_ids
                .iter()
                .any(|id| !self.keychain.saved.contains(id))
        {
            state.warnings.oauth_import = Some("Zugangsdaten im Schlüsselbund gespeichert. Die Einstellungen konnten nicht gespeichert werden. Prüfe den Client nach dem Neustart.".into());
        }
        self.publish_importing(state);
    }

    /// Only a committed settings change may schedule deletion. Removing an account
    /// or replacing a row under the same ID leaves this set unchanged.
    pub(in crate::production) fn settings_saved(&mut self, state: &State) {
        if self.secrets.is_none() {
            return;
        }
        let listed = state.settings.google_client_ids.iter().cloned().collect();
        for id in &state.settings.pending_secret_deletions {
            if !matches!(self.keychain.jobs.get(id), Some((Operation::Delete, _))) {
                self.keychain
                    .removals
                    .entry(id.clone())
                    .or_insert(state.now.timestamp());
            }
        }
        self.keychain.saved = listed;
        self.start_removals(state.now.timestamp());
    }

    fn start_removals(&mut self, now: i64) {
        let Some(store) = &self.secrets else { return };
        for (id, deadline) in self.keychain.removals.clone() {
            if deadline > now || self.keychain.jobs.contains_key(&id) {
                continue;
            }
            self.keychain.removals.remove(&id);
            self.keychain.ready.remove(&id);
            let store = store.clone();
            let key = id.clone();
            self.keychain.submit(&id, Operation::Delete, move || {
                store.remove(&key).map(|()| None)
            });
        }
    }

    pub(super) fn poll_secrets(&mut self, state: &mut State) -> bool {
        let mut changed = false;
        if self
            .keychain
            .retry_save
            .is_some_and(|at| at <= state.now.timestamp())
        {
            self.keychain.retry_save = None;
            self.keychain.deferred_save = true;
        }
        if state.preview.is_alert()
            && !state.settings.pending_secret_deletions.is_empty()
            && state.effects.contains(&Effect::SaveSettings)
        {
            self.keychain.deferred_save = true;
        }
        if !state.preview.is_alert() && std::mem::take(&mut self.keychain.deferred_save) {
            queue_save(state);
            changed = true;
        }
        for (id, (op, receiver)) in std::mem::take(&mut self.keychain.jobs) {
            // The shell discards persistence effects during preview. Leave results in
            // their channels until the first turn that can commit them.
            if state.preview.is_alert() && !matches!(op, Operation::Load(_)) {
                self.keychain.jobs.insert(id, (op, receiver));
                continue;
            }
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Disconnected) => Err(Error::Storage),
                Err(mpsc::TryRecvError::Empty) => {
                    self.keychain.jobs.insert(id, (op, receiver));
                    continue;
                }
            };
            changed = true;
            match op {
                Operation::CheckNew(config, built) => {
                    if matches!(result, Ok(None))
                        && !state.settings.pending_secret_deletions.contains(&id)
                    {
                        state.settings.staged_secret_imports.push(id.clone());
                        self.keychain.staging.insert(id, (config, built));
                        queue_save(state);
                    } else {
                        state.warnings.oauth_import = Some("Prüfe den Schlüsselbund. Füge bei vorhandenen Zugangsdaten zuerst die Client-ID hinzu und importiere die Datei erneut.".into());
                    }
                }
                Operation::Load(instance) => {
                    if Self::targets(state, &id, instance) {
                        self.restore(state, &id, instance, result);
                    }
                }
                Operation::Save(target, built) => {
                    if result.is_ok() {
                        self.keychain.ready.insert(id, (target, built));
                    } else {
                        if target.is_none() {
                            state
                                .settings
                                .staged_secret_imports
                                .retain(|key| key != &id);
                            if !state.settings.pending_secret_deletions.contains(&id) {
                                state.settings.pending_secret_deletions.push(id.clone());
                            }
                            queue_save(state);
                        }
                        state.warnings.oauth_import = Some(SAVE_FAILED.into());
                        if target.is_some_and(|instance| Self::targets(state, &id, instance)) {
                            Self::status(state, &id, SAVE_FAILED);
                        }
                    }
                }
                Operation::Delete => {
                    if result.is_err() {
                        self.keychain
                            .removals
                            .insert(id, state.now.timestamp().saturating_add(RETRY_SECONDS));
                        state.warnings.oauth_import = Some(DELETE_FAILED.into());
                    } else {
                        state
                            .settings
                            .pending_secret_deletions
                            .retain(|pending| pending != &id);
                        state
                            .settings
                            .staged_secret_imports
                            .retain(|pending| pending != &id);
                        self.keychain.clearing.insert(id);
                        queue_save(state);
                        if state.settings.pending_secret_deletions.is_empty()
                            && state.warnings.oauth_import.as_deref() == Some(DELETE_FAILED)
                        {
                            state.warnings.oauth_import = None;
                        }
                    }
                }
            }
        }
        self.start_removals(state.now.timestamp());
        if state.preview.is_alert() {
            return changed;
        }
        if !self.keychain.registering.is_empty() && self.keychain.retry_save.is_none() {
            queue_save(state);
        }
        for (id, (target, built)) in std::mem::take(&mut self.keychain.ready) {
            let current = state.google_client_mut(&id).map(|row| row.instance);
            state
                .settings
                .staged_secret_imports
                .retain(|key| key != &id);
            if state.settings.pending_secret_deletions.contains(&id)
                || self.keychain.clearing.contains(&id)
            {
                continue;
            }
            if target.is_none() {
                if current.is_none() {
                    state.dispatch(Action::AddGoogleClient(id.clone()));
                }
                if let Some(row) = state.google_client_mut(&id) {
                    self.keychain.registering.insert(id, (row.instance, built));
                } else {
                    state.settings.pending_secret_deletions.push(id);
                    state.warnings.oauth_import = Some(IMPORT_FAILED.into());
                }
                queue_save(state);
                changed = true;
                continue;
            }
            if current != target {
                continue;
            }
            if self.draining(&id) {
                self.keychain.ready.insert(id, (target, built));
                continue;
            }
            self.install_import(state, &id, *built);
            changed = true;
        }
        changed
    }
}

fn queue_save(state: &mut State) {
    if !state.effects.contains(&Effect::SaveSettings) {
        state.effects.push(Effect::SaveSettings);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Denied {
        deletes: AtomicUsize,
        writes: AtomicUsize,
    }

    impl ClientSecrets for Denied {
        fn load(&self, _: &str) -> Reply {
            Err(Error::Storage)
        }

        fn save(&self, _: &Config) -> Result<(), Error> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Err(Error::Storage)
        }

        fn remove(&self, id: &str) -> Result<(), Error> {
            assert_eq!(id, "synthetic");
            if self.deletes.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(Error::Storage)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn a_startup_read_that_finished_before_host_registration_still_wakes_the_host() {
        let mut runtime = Runtime::default();
        let (send, receive) = mpsc::channel();
        send.send(Err(Error::Storage)).unwrap();
        runtime
            .keychain
            .jobs
            .insert("synthetic".into(), (Operation::Load(1), receive));
        let (wake, ready) = mpsc::channel();
        runtime.set_wake(Arc::new(move || {
            let _ = wake.send(());
        }));
        assert!(ready.try_recv().is_ok());
    }

    #[test]
    fn a_failed_settings_write_cannot_confirm_a_client_change() {
        let store = Arc::new(Denied::default());
        let mut runtime = Runtime {
            secrets: Some(store.clone()),
            ..Runtime::default()
        };
        let mut state = State::default();
        runtime.keychain.saved.insert("previous".into());
        state.dispatch(Action::AddGoogleClient("synthetic".into()));
        state.warnings.oauth_import = Some(IMPORT_APPLIED.into());
        runtime.settings_result(&mut state, false);
        assert_ne!(state.warnings.oauth_import.as_deref(), Some(IMPORT_APPLIED));
        assert!(
            state
                .warnings
                .oauth_import
                .as_deref()
                .unwrap()
                .contains("Einstellungen")
        );
        assert!(runtime.keychain.saved.contains("previous"));
        assert!(runtime.keychain.jobs.is_empty());
        assert_eq!(store.deletes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn preview_cannot_consume_the_only_retry_for_a_failed_acknowledgement() {
        let mut runtime = Runtime::default();
        let mut state = State::default();
        runtime.keychain.clearing.insert("synthetic".into());
        runtime.settings_result(&mut state, false);
        state.now += chrono::Duration::seconds(RETRY_SECONDS);
        state.preview = crate::state::Preview::Alert;
        runtime.poll_secrets(&mut state);
        state.take_effects();
        state.preview = crate::state::Preview::Off;
        runtime.poll_secrets(&mut state);
        assert!(state.effects.contains(&crate::state::Effect::SaveSettings));
        assert!(runtime.keychain.busy("synthetic"));
        runtime.settings_result(&mut state, true);
        assert!(!runtime.keychain.busy("synthetic"));
    }

    #[test]
    fn denied_deletion_is_visible_and_serialized_before_reuse() {
        let store = Arc::new(Denied::default());
        let mut runtime = Runtime {
            secrets: Some(store.clone()),
            ..Runtime::default()
        };
        let mut state = State::default();
        let (send, ready) = mpsc::channel();
        runtime.set_wake(Arc::new(move || {
            let _ = send.send(());
        }));
        runtime.keychain.saved.insert("synthetic".into());
        state
            .settings
            .pending_secret_deletions
            .push("synthetic".into());
        runtime.settings_saved(&state);
        ready
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        runtime.poll_secrets(&mut state);
        assert_eq!(state.warnings.oauth_import.as_deref(), Some(DELETE_FAILED));
        let retry = state.now.timestamp() + RETRY_SECONDS;
        assert_eq!(runtime.next_wake(), Some(retry));
        state.dispatch(Action::AddGoogleClient("synthetic".into()));
        runtime.settings_saved(&state);
        assert!(runtime.keychain.busy("synthetic"));
        assert_eq!(store.deletes.load(Ordering::SeqCst), 1);
        state.now += chrono::Duration::seconds(RETRY_SECONDS);
        runtime.poll_secrets(&mut state);
        ready
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        runtime.poll_secrets(&mut state);
        assert_eq!(store.deletes.load(Ordering::SeqCst), 2);
        assert!(runtime.keychain.busy("synthetic"));
        runtime.settings_result(&mut state, true);
        assert!(!runtime.keychain.busy("synthetic"));
        assert!(state.warnings.oauth_import.is_none());
    }

    #[test]
    fn closed_settings_gate_refuses_import_before_building_or_writing() {
        let store = Arc::new(Denied::default());
        let mut runtime = Runtime {
            secrets: Some(store.clone()),
            factory: Some(Box::new(|_, _, _| {
                panic!("the gate must precede the factory")
            })),
            ..Runtime::default()
        };
        let mut state = State::default();
        let mut imports = BTreeMap::from([(
            "synthetic".into(),
            Config::new("synthetic".into(), Some("marker".into())),
        )]);
        assert!(runtime.poll(&mut state, &mut imports, false));
        assert!(imports.is_empty());
        assert_eq!(state.warnings.oauth_import.as_deref(), Some(IMPORT_FAILED));
        assert!(state.google_clients().is_empty());
        assert_eq!(store.writes.load(Ordering::SeqCst), 0);
    }
}
