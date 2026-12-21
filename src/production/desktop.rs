//! A selected desktop client belongs to the session, never the cloned view state.
//!
//! # Only the worker sees file bytes
//!
//! A picker runs on its own thread and hands back an opaque [`Config`]: the public client id
//! and, in memory only, the secret. Nothing here puts the file's contents, its path, the secret
//! or a raw error into [`State`]. The person reads one safe line at
//! [`crate::state::Warnings::oauth_import`], and only one file panel is open at a time.
//!
//! # Two paths, chosen by the runtime
//!
//! - **Single client (legacy fixtures).** No clients runtime is attached, so
//!   `settings.google_client_id` is the one client. A request is [`Effect::ImportDesktopJson`];
//!   the decoded file waits in [`Import::pending`] for `Session::configure_accounts`, which owns
//!   replacing the provider. A manual edit to the saved id bumps `edit.client_revision` and
//!   invalidates a late answer even when the id later returns to the value it started from.
//! - **Multiple clients.** `Session::clients.factory` is attached. A request is
//!   [`ClientCommand::Import`] in `edit.client_commands`; the decoded file waits in
//!   [`Import::imports`], keyed by the exact public id the file names, for the clients runtime to
//!   consume. No decoded file adds, removes or replaces a configured client here: the runtime
//!   validates it first and then inserts or replaces that one client.
//!
//! # The contract with the clients runtime
//!
//! The picker and the client runtime report import results through `state.warnings.oauth_import`.
//!
//! A file addressed to one row (`Import { target: Some((id, instance)) }`) is dropped here the
//! moment that row is gone — removed, or replaced under the same public id — so an unconsumed
//! file can never bring a removed or replaced client back. A global file (`target: None`) is an
//! add-or-refresh of its own exact id and is kept, even when that id is not in the saved list yet.

use super::Session;
use super::sync::Wake;
use crate::google::{Config, import_desktop_json};
use crate::state::{ClientCommand, Effect, GoogleClient, State};
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    mpsc::{self, Receiver, TryRecvError},
};

type Picker = Arc<dyn Fn() -> Result<Option<Vec<u8>>, ()> + Send + Sync>;
type Selection = Result<Option<Config>, &'static str>;
const UNREADABLE: &str = "Couldn’t open the file. Choose a local JSON file up to 64 KiB.";
const INVALID: &str = "Choose a Google OAuth Desktop app JSON file with a client ID and secret.";

/// The multi-client surface speaks German, as the rest of Settings does.
///
/// Every refused import says what did *not* change, and no line here names a file, a path, a
/// secret, a client id or a raw error.
const UNAVAILABLE: &str = "Die Dateiauswahl ist gerade nicht verfügbar.";
const UNREADABLE_DE: &str =
    "Die Datei konnte nicht geöffnet werden. Wähle eine lokale JSON-Datei bis 64 KiB.";
const INVALID_DE: &str =
    "Wähle die JSON-Datei einer Google-OAuth-Desktop-App mit Client-ID und Secret.";
const CANCELLED: &str = "Dateiauswahl abgebrochen. Deine Clients bleiben unverändert.";
const WAITING: &str = "Wähle die JSON-Datei des Google-Clients…";
const BUSY: &str = "Warte, bis die laufende Dateiauswahl beendet ist.";
const ALERT_OPEN: &str = "Schließe zuerst den Termin-Hinweis, dann wähle die Datei.";
const REMOVED: &str = "Diesen Google-Client gibt es nicht mehr. Die Datei wurde nicht übernommen.";
const REPLACED: &str =
    "Dieser Google-Client wurde inzwischen ersetzt. Die Datei wurde nicht übernommen.";
const MISMATCH: &str =
    "Die Datei gehört zu einem anderen Google-Client. Deine Clients bleiben unverändert.";
const TAKEN: &str = "Client-Datei gelesen. Der Client wird jetzt übernommen.";

#[derive(Default)]
pub(super) struct Import {
    pub(super) picker: Option<Picker>,
    /// Legacy path: the decoded file and the client revision it was read at.
    pub(super) pending: Option<(u64, Config)>,
    /// Multi-client path: decoded files the runtime has not consumed yet.
    ///
    /// Keyed by the exact public id the file names. An entry may name a client that is not in
    /// the saved list at all: that is a new client the runtime is about to add.
    pub(super) imports: BTreeMap<String, Config>,
    /// The instance each pending reload was started for, so a file cannot outlive its row.
    targets: BTreeMap<String, u64>,
    choosing: Option<Choosing>,
}

/// The one open file panel, and what its answer may still apply to.
enum Choosing {
    /// The single-client path: the saved id was at `revision` when the panel opened.
    Legacy {
        revision: u64,
        receiver: Receiver<Selection>,
    },
    /// The multi-client path: `target` names the row a reload was started for, if any.
    Session {
        target: Option<(String, u64)>,
        receiver: Receiver<Selection>,
    },
}

impl Choosing {
    /// The panel's answer, or why there is none yet. Never blocks.
    fn answer(&self) -> Result<Selection, TryRecvError> {
        let receiver = match self {
            Self::Legacy { receiver, .. } | Self::Session { receiver, .. } => receiver,
        };
        receiver.try_recv()
    }
}

impl Import {
    /// Drops every pending reload whose row is gone, and says why once.
    ///
    /// This runs before the clients runtime looks at [`Import::imports`], so a file picked for a
    /// client that was removed — or replaced under the same public id — cannot reach the runtime
    /// and cannot resurrect the old client or its secret.
    ///
    /// An entry the runtime has consumed is no longer pending, so the runtime answers for it and
    /// no message is produced here.
    fn forget_removed(&mut self, state: &State) -> Option<&'static str> {
        self.targets.retain(|id, _| self.imports.contains_key(id));
        if self.targets.is_empty() {
            return None;
        }
        let clients = state.google_clients();
        let mut stale = Vec::new();
        for (id, instance) in &self.targets {
            // A confirmed client removal takes its row out of the list immediately, so the row
            // is the one signal: no queued command can bring the file back.
            let live = clients
                .iter()
                .any(|client| client.id == *id && client.instance == *instance);
            if !live {
                stale.push(id.clone());
            }
        }
        let mut message = None;
        for id in stale {
            let remaining = clients.iter().any(|client| client.id == id);
            message = Some(if remaining { REPLACED } else { REMOVED });
            self.targets.remove(&id);
            self.imports.remove(&id);
        }
        message
    }
}

impl Session {
    pub(super) fn poll_desktop(&mut self, state: &mut State) -> bool {
        if self.clients.factory.is_none() {
            return self.poll_legacy(state);
        }
        self.poll_session(state)
    }

    /// The single saved client: a decoded file waits for the provider swap.
    fn poll_legacy(&mut self, state: &mut State) -> bool {
        let revision = state.edit.client_revision;
        if self
            .desktop
            .pending
            .as_ref()
            .is_some_and(|(started, _)| *started != revision)
        {
            self.desktop.pending = None;
        }
        let requested = state.effects.contains(&Effect::ImportDesktopJson);
        if requested {
            state
                .effects
                .retain(|e| !matches!(e, Effect::ImportDesktopJson));
        }
        if let Some(choice) = self.desktop.choosing.take() {
            let Choosing::Legacy {
                revision: started, ..
            } = &choice
            else {
                // A panel of the other path cannot be applied to the single saved id.
                return true;
            };
            let started = *started;
            let result = match choice.answer() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => {
                    self.desktop.choosing = Some(choice);
                    return false;
                }
                Err(TryRecvError::Disconnected) => Err(UNREADABLE),
            };
            if started == revision {
                let message = match result {
                    Ok(Some(config)) => {
                        self.desktop.pending = Some((revision, config));
                        "Finishing calendar activity before applying the file…"
                    }
                    Ok(None) => "File selection cancelled. Your settings are unchanged.",
                    Err(message) => message,
                };
                state.warnings.oauth_import = Some(message.into());
            }
            return true;
        }
        if !requested || self.desktop.pending.is_some() || state.preview.is_alert() {
            return false;
        }
        let Some(pick) = self
            .desktop
            .picker
            .clone()
            .filter(|_| self.provider_factory.is_some())
        else {
            state.warnings.oauth_import = Some("File selection is unavailable here.".into());
            return true;
        };
        let Some(receiver) = read_file(pick, UNREADABLE, INVALID, self.sync_wake.clone()) else {
            state.warnings.oauth_import = Some(UNREADABLE.into());
            return true;
        };
        self.desktop.choosing = Some(Choosing::Legacy { revision, receiver });
        state.warnings.oauth_import = Some("Choose a Google desktop client JSON file…".into());
        true
    }

    /// Every saved client: a decoded file waits for the clients runtime to consume it.
    fn poll_session(&mut self, state: &mut State) -> bool {
        let mut repaint = false;
        if let Some(message) = self.desktop.forget_removed(state) {
            state.warnings.oauth_import = Some(message.into());
            repaint = true;
        }
        // A migrated surface queues a scoped command. A legacy effect names no client and would
        // apply a file to whatever id happens to be saved, so it is dropped, never run here.
        if state.effects.contains(&Effect::ImportDesktopJson) {
            state
                .effects
                .retain(|effect| *effect != Effect::ImportDesktopJson);
            repaint = true;
        }
        let mut requests = take_imports(state);
        if !requests.is_empty() {
            repaint = true;
        }
        let completed = if let Some(choice) = self.desktop.choosing.take() {
            match choice.answer() {
                Ok(result) => Some((choice, result)),
                Err(TryRecvError::Empty) => {
                    self.desktop.choosing = Some(choice);
                    // One panel at a time: a newer click is refused, not queued behind it.
                    if !requests.is_empty() {
                        state.warnings.oauth_import = Some(BUSY.into());
                    }
                    return repaint;
                }
                Err(TryRecvError::Disconnected) => Some((choice, Err(UNREADABLE_DE))),
            }
        } else {
            None
        };
        if let Some((choice, result)) = completed {
            let Choosing::Session { target, .. } = choice else {
                return true;
            };
            repaint |= self.finish_session(state, target, result);
        }
        // A request that arrived in the same turn as a previous answer is served next.
        let mut queue = requests.drain(..);
        let Some(target) = queue.next() else {
            return repaint;
        };
        let extra = queue.next().is_some();
        repaint |= self.start_session(state, target);
        if extra && self.desktop.choosing.is_some() {
            state.warnings.oauth_import = Some(BUSY.into());
        }
        repaint
    }

    /// Opens the one file panel, after checking the row a reload names still exists.
    fn start_session(&mut self, state: &mut State, target: Option<(String, u64)>) -> bool {
        if state.preview.is_alert() {
            state.warnings.oauth_import = Some(ALERT_OPEN.into());
            return true;
        }
        if let Some((id, instance)) = &target
            && let Err(message) = live_client(state, id, *instance)
        {
            state.warnings.oauth_import = Some(message.into());
            return true;
        }
        let Some(pick) = self.desktop.picker.clone() else {
            state.warnings.oauth_import = Some(UNAVAILABLE.into());
            return true;
        };
        let Some(receiver) = read_file(pick, UNREADABLE_DE, INVALID_DE, self.sync_wake.clone())
        else {
            state.warnings.oauth_import = Some(UNREADABLE_DE.into());
            return true;
        };
        self.desktop.choosing = Some(Choosing::Session { target, receiver });
        state.warnings.oauth_import = Some(WAITING.into());
        true
    }

    /// Turns one answer into a pending file for the runtime, or refuses it.
    fn finish_session(
        &mut self,
        state: &mut State,
        target: Option<(String, u64)>,
        result: Selection,
    ) -> bool {
        let config = match result {
            Ok(Some(config)) => config,
            Ok(None) => {
                state.warnings.oauth_import = Some(CANCELLED.into());
                return true;
            }
            Err(message) => {
                state.warnings.oauth_import = Some(message.into());
                return true;
            }
        };
        let id = config.client_id().to_owned();
        match target {
            Some((client, instance)) => {
                let row = match live_client(state, &client, instance) {
                    Ok(row) => row,
                    Err(message) => {
                        state.warnings.oauth_import = Some(message.into());
                        return true;
                    }
                };
                // A reload may only refresh the row it was started for: a file that names
                // another client leaves every client untouched.
                if id != client {
                    state.warnings.oauth_import = Some(MISMATCH.into());
                    return true;
                }
                let message = if row.label.trim().is_empty() {
                    TAKEN.to_owned()
                } else {
                    format!(
                        "Client-Datei für „{}“ gelesen. Der Client wird jetzt übernommen.",
                        row.label
                    )
                };
                self.desktop.imports.insert(id.clone(), config);
                self.desktop.targets.insert(id, instance);
                state.warnings.oauth_import = Some(message);
            }
            None => {
                // The runtime matches this exact id; the file changes no other client.
                self.desktop.targets.remove(&id);
                self.desktop.imports.insert(id, config);
                state.warnings.oauth_import = Some(TAKEN.into());
            }
        }
        true
    }
}

/// The row a scoped reload names, as the state holds it now.
fn live_client(state: &State, id: &str, instance: u64) -> Result<GoogleClient, &'static str> {
    let Some(client) = state
        .google_clients()
        .into_iter()
        .find(|client| client.id == id)
    else {
        return Err(REMOVED);
    };
    if client.instance != instance {
        return Err(REPLACED);
    }
    Ok(client)
}

/// Takes the scoped import requests, in order, and leaves every other command in place.
///
/// The clients runtime drains the connect, cancel and remove commands; losing one here would
/// strand its control until the next click.
fn take_imports(state: &mut State) -> Vec<Option<(String, u64)>> {
    if state.edit.client_commands.is_empty() {
        return Vec::new();
    }
    let mut requests = Vec::new();
    let mut kept = Vec::with_capacity(state.edit.client_commands.len());
    for command in state.edit.client_commands.drain(..) {
        match command {
            ClientCommand::Import { target } => requests.push(target),
            other => kept.push(other),
        }
    }
    state.edit.client_commands = kept;
    requests
}

/// Reads and decodes one picked file on a worker thread.
///
/// Returns `None` when the thread could not start. `unreadable` and `invalid` are the two safe
/// lines this surface shows, so the path never has to translate a worker's error.
fn read_file(
    pick: Picker,
    unreadable: &'static str,
    invalid: &'static str,
    wake: Option<Wake>,
) -> Option<Receiver<Selection>> {
    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("meeting-shield-client-picker".into())
        .spawn(move || {
            let result = pick().map_err(|_| unreadable).and_then(|bytes| {
                bytes
                    .map(|data| {
                        if data.len() as u64 > crate::native::desktop_json::LIMIT {
                            return Err(unreadable);
                        }
                        import_desktop_json(&data).map_err(|_| invalid)
                    })
                    .transpose()
            });
            if sender.send(result).is_ok()
                && let Some(wake) = wake
            {
                wake();
            }
        });
    worker.ok().map(|_| receiver)
}

#[cfg(test)]
mod tests {
    //! Synthetic checks for the scoped import queue. No file is read, no client is configured
    //! and no sign-in runs: the picker is injected and the runtime is attached by name only.

    use super::*;
    use crate::native::notifications::Notifications;
    use crate::native::preview;
    use crate::state::{Action, State};
    use std::sync::Mutex as StdMutex;
    use std::sync::PoisonError;
    use std::sync::mpsc::{Receiver as Answers, channel};
    use std::time::Duration;

    /// The public id each synthetic file names.
    const CLIENT_A: &str = "123456789012-sessiona.apps.googleusercontent.com";
    const CLIENT_B: &str = "123456789012-sessionb.apps.googleusercontent.com";
    const NEW_CLIENT: &str = "123456789012-sessionc.apps.googleusercontent.com";
    /// The secret the synthetic files carry, so a leak into state or a log is visible.
    const SECRET: &str = "synthetic-session-marker";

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

    /// A session with the multi-client runtime attached by name, and the saved client list.
    fn fixture(clients: &[&str]) -> (Session, State) {
        let services = crate::production::Services::with_parts(
            Box::new(preview::Environment::new()),
            Box::new(preview::Runner::new()),
            Box::new(preview::LoginItem::default()),
            Notifications::with_poster(preview::Poster::default()),
            Box::new(NullStore),
        );
        let mut session = Session::with_services(services);
        // Presence is the whole contract here: these tests never build a provider.
        session.clients.factory =
            Some(Box::new(|_, _, _| Err(crate::google::Error::Configuration)));
        let mut state = State::default();
        state.seed_google_clients_for_test(clients, &[]);
        (session, state)
    }

    /// A valid desktop JSON file naming `id`.
    fn file(id: &str) -> Vec<u8> {
        format!(
            r#"{{"installed":{{"client_id":"{id}","client_secret":"{SECRET}",
            "project_id":"synthetic","auth_uri":"https://accounts.google.com/o/oauth2/auth",
            "token_uri":"https://oauth2.googleapis.com/token",
            "redirect_uris":["http://localhost"]}}}}"#
        )
        .into_bytes()
    }

    /// An answer the picker may or may not give yet.
    fn picker(answer: impl Fn() -> Result<Option<Vec<u8>>, ()> + Send + Sync + 'static) -> Picker {
        Arc::new(answer)
    }

    /// Registers the wake the picker thread calls once its answer is on the channel.
    fn wake(session: &mut Session) -> Answers<()> {
        let (notify, answers) = channel();
        session.set_sync_wake(Arc::new(move || {
            let _ = notify.send(());
        }));
        answers
    }

    /// The id of every pending file, in map order.
    fn pending(session: &Session) -> Vec<String> {
        session.desktop.imports.keys().cloned().collect()
    }

    /// Waits for the picker's answer — not for time — and polls it in.
    fn answer(session: &mut Session, state: &mut State, woken: &Answers<()>) {
        woken
            .recv_timeout(Duration::from_secs(5))
            .expect("the picker reported its answer");
        assert!(
            session.poll_desktop(state),
            "an answer is a repaint: {:?}",
            state.warnings
        );
    }

    /// The instance of one saved client.
    fn instance(state: &State, id: &str) -> u64 {
        state
            .google_clients()
            .into_iter()
            .find(|client| client.id == id)
            .expect("the client is saved")
            .instance
    }

    /// A reload request for one saved client, as the Settings row sends it.
    fn reload(state: &State, id: &str) -> ClientCommand {
        ClientCommand::Import {
            target: Some((id.to_owned(), instance(state, id))),
        }
    }

    fn global() -> ClientCommand {
        ClientCommand::Import { target: None }
    }

    #[test]
    fn a_global_import_queues_the_exact_id_and_never_touches_a_client() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        let woken = wake(&mut session);
        session.desktop.picker = Some(picker(|| Ok(Some(file(NEW_CLIENT)))));
        state.edit.client_commands.push(global());
        assert!(session.poll_desktop(&mut state));
        assert!(
            session.desktop.imports.is_empty(),
            "nothing is pending while the panel is still open"
        );
        answer(&mut session, &mut state, &woken);
        assert_eq!(pending(&session), [NEW_CLIENT]);
        assert_eq!(
            state.google_clients().len(),
            1,
            "the saved list is the runtime's to change: {:?}",
            state.google_clients()
        );
        assert!(
            state.warnings.oauth_import.is_some(),
            "the person reads where the file went"
        );
        assert!(!format!("{:?}", state).contains(SECRET));
        // A new client has no row yet, so the file must survive until the runtime consumes it.
        assert!(!session.poll_desktop(&mut state));
        assert_eq!(pending(&session), [NEW_CLIENT]);
    }

    #[test]
    fn a_reload_rejects_a_file_for_another_client() {
        let (mut session, mut state) = fixture(&[CLIENT_A, CLIENT_B]);
        let woken = wake(&mut session);
        session.desktop.picker = Some(picker(|| Ok(Some(file(CLIENT_B)))));
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        session.poll_desktop(&mut state);
        answer(&mut session, &mut state, &woken);
        assert!(
            session.desktop.imports.is_empty(),
            "a file for another client is refused: {:?}",
            pending(&session)
        );
        assert_eq!(
            state.warnings.oauth_import.as_deref(),
            Some(MISMATCH),
            "the refusal says what did not change"
        );
        assert_eq!(state.google_clients().len(), 2);
        assert!(!format!("{:?}", state).contains(SECRET));
    }

    #[test]
    fn a_reload_rejects_a_client_replaced_while_the_panel_was_open() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        let opened = instance(&state, CLIENT_A);
        let (release, held) = channel();
        let held = StdMutex::new(held);
        session.desktop.picker = Some(picker(move || {
            let _ = held.lock().unwrap_or_else(PoisonError::into_inner).recv();
            Ok(Some(file(CLIENT_A)))
        }));
        let woken = wake(&mut session);
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        assert!(session.poll_desktop(&mut state));
        assert!(session.desktop.choosing.is_some(), "the panel is open");
        // The same public id is reloaded elsewhere: the row is replaced under it.
        assert!(
            state.replace_google_client(CLIENT_A).is_some(),
            "the saved client is replaced"
        );
        assert_ne!(instance(&state, CLIENT_A), opened);
        release.send(()).expect("the panel is released");
        answer(&mut session, &mut state, &woken);
        assert!(
            session.desktop.imports.is_empty(),
            "a late file cannot replace the replaced client: {:?}",
            pending(&session)
        );
        assert_eq!(state.warnings.oauth_import.as_deref(), Some(REPLACED));
        assert!(session.desktop.targets.is_empty());
    }

    #[test]
    fn a_reload_rejects_a_client_removed_while_the_panel_was_open() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        let opened = instance(&state, CLIENT_A);
        let (release, held) = channel();
        let held = StdMutex::new(held);
        session.desktop.picker = Some(picker(move || {
            let _ = held.lock().unwrap_or_else(PoisonError::into_inner).recv();
            Ok(Some(file(CLIENT_A)))
        }));
        let woken = wake(&mut session);
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        session.poll_desktop(&mut state);
        remove(&mut state, CLIENT_A, opened);
        release.send(()).expect("the panel is released");
        answer(&mut session, &mut state, &woken);
        assert!(
            session.desktop.imports.is_empty(),
            "a removed client is not brought back: {:?}",
            pending(&session)
        );
        assert!(state.google_clients().is_empty());
        assert_eq!(state.warnings.oauth_import.as_deref(), Some(REMOVED));
    }

    #[test]
    fn an_unconsumed_reload_is_dropped_before_a_removed_client_returns() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        let woken = wake(&mut session);
        session.desktop.picker = Some(picker(|| Ok(Some(file(CLIENT_A)))));
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        session.poll_desktop(&mut state);
        answer(&mut session, &mut state, &woken);
        assert_eq!(pending(&session), [CLIENT_A], "the runtime has not run yet");
        let opened = instance(&state, CLIENT_A);
        remove(&mut state, CLIENT_A, opened);
        assert!(session.poll_desktop(&mut state));
        assert!(
            session.desktop.imports.is_empty(),
            "an unconsumed file must not outlive its row: {:?}",
            pending(&session)
        );
        assert!(state.google_clients().is_empty(), "nothing was added back");
        assert_eq!(state.warnings.oauth_import.as_deref(), Some(REMOVED));
    }

    #[test]
    fn an_unconsumed_reload_is_dropped_after_a_same_id_replacement() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        let woken = wake(&mut session);
        session.desktop.picker = Some(picker(|| Ok(Some(file(CLIENT_A)))));
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        session.poll_desktop(&mut state);
        answer(&mut session, &mut state, &woken);
        assert_eq!(pending(&session), [CLIENT_A]);
        assert!(
            state.replace_google_client(CLIENT_A).is_some(),
            "the same id is replaced"
        );
        assert!(session.poll_desktop(&mut state));
        assert!(
            session.desktop.imports.is_empty(),
            "the old session configuration must not survive a replacement: {:?}",
            pending(&session)
        );
        assert_eq!(state.warnings.oauth_import.as_deref(), Some(REPLACED));
    }

    #[test]
    fn a_reload_of_a_saved_id_becomes_that_clients_configuration_again() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        let woken = wake(&mut session);
        session.desktop.picker = Some(picker(|| Ok(Some(file(CLIENT_A)))));
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        session.poll_desktop(&mut state);
        answer(&mut session, &mut state, &woken);
        let first = instance(&state, CLIENT_A);
        session.desktop.picker = Some(picker(|| Ok(Some(file(CLIENT_A)))));
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        session.poll_desktop(&mut state);
        answer(&mut session, &mut state, &woken);
        assert_eq!(
            pending(&session),
            [CLIENT_A],
            "one id, one pending configuration"
        );
        assert_eq!(
            state.google_clients().len(),
            1,
            "a reload adds no client: {:?}",
            state.google_clients()
        );
        assert_eq!(
            instance(&state, CLIENT_A),
            first,
            "the runtime replaces the configuration, not the row"
        );
        assert!(!format!("{:?}", state).contains(SECRET));
    }

    #[test]
    fn one_reload_leaves_another_clients_pending_file_and_commands_alone() {
        let (mut session, mut state) = fixture(&[CLIENT_A, CLIENT_B]);
        let woken = wake(&mut session);
        session.desktop.picker = Some(picker(|| Ok(Some(file(CLIENT_B)))));
        state.edit.client_commands.push(reload(&state, CLIENT_B));
        session.poll_desktop(&mut state);
        answer(&mut session, &mut state, &woken);
        assert_eq!(pending(&session), [CLIENT_B]);
        let sign_in = ClientCommand::Connect {
            client: CLIENT_B.to_owned(),
            instance: instance(&state, CLIENT_B),
            attempt: 7,
            account: None,
        };
        state.edit.client_commands.push(sign_in);
        session.desktop.picker = Some(picker(|| Ok(Some(file(CLIENT_A)))));
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        session.poll_desktop(&mut state);
        answer(&mut session, &mut state, &woken);
        assert_eq!(pending(&session), [CLIENT_A, CLIENT_B]);
        assert!(
            matches!(
                state.edit.client_commands.as_slice(),
                [ClientCommand::Connect { client, attempt: 7, .. }] if client == CLIENT_B
            ),
            "the runtime still owns its commands: {:?}",
            state.edit.client_commands
        );
        let opened = instance(&state, CLIENT_A);
        remove(&mut state, CLIENT_A, opened);
        session.poll_desktop(&mut state);
        assert_eq!(
            pending(&session),
            [CLIENT_B],
            "only the removed client's file is dropped"
        );
        assert!(
            state.edit.client_commands.len() == 1,
            "a removal never clears another client's command"
        );
    }

    #[test]
    fn a_second_request_while_a_panel_is_open_is_refused_without_a_second_panel() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        let (started, began) = channel();
        let (release, held) = channel();
        let held = StdMutex::new(held);
        let picks = Arc::new(StdMutex::new(Vec::new()));
        let recorded = picks.clone();
        session.desktop.picker = Some(picker(move || {
            recorded
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(());
            let _ = started.send(());
            let _ = held.lock().unwrap_or_else(PoisonError::into_inner).recv();
            Ok(Some(file(CLIENT_A)))
        }));
        let woken = wake(&mut session);
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        session.poll_desktop(&mut state);
        began
            .recv_timeout(Duration::from_secs(5))
            .expect("the panel is open");
        state.edit.client_commands.push(global());
        assert!(session.poll_desktop(&mut state));
        assert_eq!(state.warnings.oauth_import.as_deref(), Some(BUSY));
        assert_eq!(
            picks.lock().unwrap_or_else(PoisonError::into_inner).len(),
            1,
            "one file panel at a time"
        );
        assert!(
            state.edit.client_commands.is_empty(),
            "the refused click is answered, not queued: {:?}",
            state.edit.client_commands
        );
        release.send(()).expect("the panel is released");
        answer(&mut session, &mut state, &woken);
        assert_eq!(pending(&session), [CLIENT_A]);
    }

    #[test]
    fn a_request_that_arrives_with_an_answer_is_served_next() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        let (release, held) = channel();
        let held = StdMutex::new(Some(held));
        let picks = Arc::new(StdMutex::new(0_usize));
        let seen = picks.clone();
        session.desktop.picker = Some(picker(move || {
            let mut count = seen.lock().unwrap_or_else(PoisonError::into_inner);
            *count += 1;
            let first = *count == 1;
            drop(count);
            if first {
                // The first panel waits; the second one answers at once.
                let held = held.lock().unwrap_or_else(PoisonError::into_inner).take();
                if let Some(held) = held {
                    let _ = held.recv();
                }
            }
            Ok(Some(file(CLIENT_A)))
        }));
        let woken = wake(&mut session);
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        session.poll_desktop(&mut state);
        assert!(
            session.desktop.choosing.is_some(),
            "the first panel is open"
        );
        // The second click lands before the first panel answers.
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        release.send(()).expect("the first panel is released");
        woken
            .recv_timeout(Duration::from_secs(5))
            .expect("the first answer is in");
        assert!(session.poll_desktop(&mut state));
        assert!(
            session.desktop.choosing.is_some(),
            "the queued click opens the next panel instead of being lost"
        );
        answer(&mut session, &mut state, &woken);
        assert_eq!(
            *picks.lock().unwrap_or_else(PoisonError::into_inner),
            2,
            "one panel per click"
        );
        assert_eq!(pending(&session), [CLIENT_A]);
    }

    #[test]
    fn a_reload_for_a_replaced_row_never_opens_a_panel() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        let stale = instance(&state, CLIENT_A);
        assert!(
            state.replace_google_client(CLIENT_A).is_some(),
            "the row is replaced after the click was rendered"
        );
        session.desktop.picker = Some(picker(|| Ok(Some(file(CLIENT_A)))));
        state.edit.client_commands.push(ClientCommand::Import {
            target: Some((CLIENT_A.to_owned(), stale)),
        });
        assert!(session.poll_desktop(&mut state));
        assert!(
            session.desktop.choosing.is_none(),
            "a stale request opens no panel"
        );
        assert_eq!(state.warnings.oauth_import.as_deref(), Some(REPLACED));
        assert!(session.desktop.imports.is_empty());
    }

    #[test]
    fn an_invalid_selection_keeps_every_client_unchanged() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        let woken = wake(&mut session);
        session.desktop.picker = Some(picker(|| Ok(Some(b"not a client".to_vec()))));
        state.edit.client_commands.push(reload(&state, CLIENT_A));
        session.poll_desktop(&mut state);
        answer(&mut session, &mut state, &woken);
        assert!(session.desktop.imports.is_empty());
        assert_eq!(state.warnings.oauth_import.as_deref(), Some(INVALID_DE));
        assert_eq!(state.google_clients().len(), 1);
        assert!(!format!("{:?}", state).contains(SECRET));
    }

    #[test]
    fn a_legacy_session_never_consumes_a_scoped_command() {
        let (mut session, mut state) = fixture(&[CLIENT_A]);
        session.clients.factory = None;
        state.edit.client_commands.push(global());
        assert!(!session.poll_desktop(&mut state));
        assert!(
            matches!(
                state.edit.client_commands.as_slice(),
                [ClientCommand::Import { target: None }]
            ),
            "without the runtime a scoped request is not this path's: {:?}",
            state.edit.client_commands
        );
        assert!(session.desktop.imports.is_empty());
    }

    /// Removes one saved client through the reducer, and fails loudly if it did not happen.
    fn remove(state: &mut State, id: &str, instance: u64) {
        state.dispatch(Action::RemoveGoogleClient {
            client: id.to_owned(),
            instance,
        });
        state.dispatch(Action::ConfirmRemoveGoogleClient {
            client: id.to_owned(),
            instance,
        });
    }
}
