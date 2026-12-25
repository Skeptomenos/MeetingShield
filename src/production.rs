//! Production wiring: the real engine and the real macOS services, with no synthetic data.
//!
//! Owner: production worker. The executable's entrypoint (`src/main.rs`, host worker) calls
//! [`initial`] once and [`poll`] on every frame; everything else here is the testable core.
//!
//! # Contracts for the host
//!
//! ```ignore
//! // Once, before the Rune app starts.
//! let mut state: meeting_shield::state::State = meeting_shield::production::initial();
//! // From `AppSpec::poll`, on the Rune thread, with the wall clock.
//! let repaint = meeting_shield::production::poll(&mut state, chrono::Local::now(), false);
//! ```
//!
//! - Both functions exist only outside a test build (`cfg(not(test))`), so no test can reach
//!   the host through them by accident. Tests drive [`Session::with_services`] with the
//!   recording fakes instead; that is the synthetic end-to-end path.
//! - [`poll`] returns `true` when a view must repaint. It is the only place the runtime carries
//!   out effects, presents alerts, writes local state and keeps notifications in step.
//! - The host owns windows, the tray, wake and network hooks and the accessory activation
//!   policy. This module owns what a poll does, not what a window is.
//!
//! # What a poll does, in order
//!
//! 1. Advances the clock (`State::advance`), which re-derives the engine's agenda, due list and
//!    next wake, and expires join-fallback strips on their own ten-second clock.
//! 2. Presents the alert surface when a reminder is due and nothing is on screen for it. The
//!    reducer derives the due list but never opens the alert; presenting is the runtime's job,
//!    and it happens once per meeting because the surface then stays on `Alert`. A due real
//!    reminder outranks the synthetic alert preview: the runtime leaves the preview, drops the
//!    preview's own effect and presents the meeting.
//! 3. Carries the queued effects through [`crate::shell`], which is the only boundary that can
//!    reach macOS. Two policies narrow what the reducer queued:
//!    - the alert sound is carried only when the person switched sound on;
//!    - a local write is carried only after a successful read (see below).
//! 4. Keeps the system's notifications in step with the engine's due list
//!    ([`crate::shell::sync_notifications`]), failing closed on a permission that does not
//!    allow a banner.
//! 5. Drives the calendar refresh runtime when the host attached one: a refresh request, a
//!    reconnect or a change to the fetch inputs asks for a fetch, every turn publishes what the
//!    runtime has, and its refresh deadline is merged into `derived.next_action_at` so the host
//!    arms one timer. With no runtime the app stays disconnected and a refresh fails closed.
//! 6. Recomputes the protection block from what is true now. A paused account, cached-only
//!    meetings, a denied notification permission, an unwired fetch or a failed write is never
//!    shown as "healthy"; it reads "partly protected" with the reason.
//!
//! # Start state
//!
//! [`Session::initial`] starts from `State::default()`: no accounts, no calendars, no
//! meetings. It then restores local settings, the catalogue, cached meetings and reminder
//! state through [`crate::storage`]. There is no demo data on this path; only `--demo` and the
//! headless tooling use [`crate::demo`].
//!
//! A read that fails marks [`crate::state::Warnings::persistence`] and blocks writes for the
//! rest of the session: writing defaults over state that could not be read would destroy it.
//! Relaunching retries the read. The person can still use every surface; nothing is invented
//! to fill the gap.
//!
//! # What is wired, and what is not
//!
//! | Capability | State |
//! | --- | --- |
//! | Engine agenda, filtering, scheduling, snooze, dismissal | wired: [`crate::engine_adapter`] over `shield_engine` |
//! | Persistence | wired: [`crate::storage`] under `com.skeptomenos.meetingshield.rune` |
//! | Browser launch, profiles | wired: [`crate::native::browser`] |
//! | Launch at login | wired: [`crate::native::login`], refused when the copy cannot register |
//! | Alert sound | wired: [`crate::native::sound`], gated by the sound setting |
//! | Notifications | [`crate::native::notifications::Notifications::system`] with a private reminder when delivery is unavailable |
//! | Google Calendar | The configured client creates one provider shared by the account worker and [`sync::Runtime`]. Without configuration, the session stays disconnected. |
//! | Tray, windows, wake grace, network status, appearance | host worker's; this module has no opinion |
//!
//! # Isolation
//!
//! [`Services::system`] and the provider factory are only installed by the production launch
//! and it is compiled out of a test build. Nothing in this module reads a user file outside
//! [`crate::storage`]'s own root, starts a process, opens a browser, plays a sound or posts a
//! notification except through the injected capability.

use std::collections::BTreeSet;
pub mod accounts;
pub mod authorization;
mod clients;
mod desktop;
mod lifecycle;
pub mod sync;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Datelike, Local, NaiveDate};

use crate::native::browser::{self, JoinPresentation};
use crate::native::exec;
use crate::native::login;
use crate::native::notifications::{Notifications, Permission};
use crate::native::sound;
use crate::shell::{self, Capabilities, Notify, Outcome, Persisted};
use crate::state::{
    CalendarAccess, Effect, Health, HealthAction, HealthLevel, MonthView, Preview, State, Surface,
};
use crate::storage;

/// Shown when a refresh or reconnect cannot fetch because the calendar transport is not wired.
pub const AUTH_UNAVAILABLE: &str =
    "Google Calendar is unavailable. Check the client ID in Settings.";

// ---------------------------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------------------------

/// Where local state is read and written.
///
/// The signatures are [`crate::storage::load`] and [`crate::storage::save`] exactly, so the
/// live implementation is a forward and a test binds a throwaway root.
pub trait Persistence: Send + Sync {
    /// Restores local settings, the catalogue, cached meetings and reminder state.
    fn load(&self, state: &mut State) -> Result<(), String>;
    /// Writes local settings, reminder state and the cache.
    fn save(&self, state: &State) -> Result<(), String>;
}

/// The system store: the two functions the production brief names.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemStorage;

impl Persistence for SystemStorage {
    fn load(&self, state: &mut State) -> Result<(), String> {
        storage::load(state)
    }

    fn save(&self, state: &State) -> Result<(), String> {
        storage::save(state)
    }
}

/// A store bound to an explicit root: the same code path, a throwaway directory.
///
/// This is how a test exercises the real atomic writes and the real decoders without touching
/// the person's Application Support directory.
impl Persistence for storage::Store {
    fn load(&self, state: &mut State) -> Result<(), String> {
        storage::Store::load(self, state)
    }

    fn save(&self, state: &State) -> Result<(), String> {
        storage::Store::save(self, state)
    }
}

// ---------------------------------------------------------------------------------------------
// The capability set
// ---------------------------------------------------------------------------------------------

/// Every outside effect the production runtime may perform, behind one type.
///
/// The parts are injected so a test can replace each of them; [`Services::system`] is the only
/// construction that names the live adapters, and it does not exist in a test build.
pub struct Services {
    browser: Box<dyn browser::Environment + Send + Sync>,
    runner: Box<dyn exec::Runner>,
    login: Box<dyn login::Service + Send + Sync>,
    notifications: Notifications,
    store: Box<dyn Persistence>,
    /// The cached notification authorization, refreshed by the launch prompt.
    authorization: Arc<authorization::Authorization>,
    snapshot: Mutex<Option<State>>,
    /// False after a failed read: no write may replace state that could not be read.
    ///
    /// This is the single gate for every write, whatever queued it — a settings change, a
    /// dismissal, a launch acknowledgement or a follow-up pass in the same poll.
    writes_allowed: AtomicBool,
    /// True while a sync runtime is attached: a refresh request can reach the calendar.
    ///
    /// The runtime owns the status line for a refresh, so the boundary reports the carried
    /// effect as `Done` and never writes that field itself.
    network: AtomicBool,
}

impl Services {
    /// The live host. Only the executable reaches this, and only outside a test build.
    #[cfg(not(test))]
    pub fn system() -> Self {
        Self::with_parts(
            Box::new(browser::Mac::live(exec::SystemRunner::live())),
            Box::new(exec::SystemRunner::live()),
            Box::new(login::Mac),
            Notifications::system(),
            Box::new(SystemStorage),
        )
    }
    /// Services assembled from injected parts.
    pub fn with_parts(
        browser: Box<dyn browser::Environment + Send + Sync>,
        runner: Box<dyn exec::Runner>,
        login: Box<dyn login::Service + Send + Sync>,
        notifications: Notifications,
        store: Box<dyn Persistence>,
    ) -> Self {
        Self {
            browser,
            runner,
            login,
            notifications,
            store,
            authorization: Arc::new(authorization::Authorization::new()),
            snapshot: Mutex::new(None),
            writes_allowed: AtomicBool::new(true),
            network: AtomicBool::new(false),
        }
    }

    /// Records that a sync runtime is attached (or was detached).
    fn attach_sync(&self, attached: bool) {
        self.network.store(attached, Ordering::Relaxed);
    }

    /// The store this runtime reads and writes.
    pub fn store(&self) -> &dyn Persistence {
        self.store.as_ref()
    }

    /// Opens or closes the one write gate.
    ///
    /// A failed read closes it for the rest of the session: writing defaults over state that
    /// could not be read would destroy it. Every write goes through
    /// [`Capabilities::persist`], so closing the gate cannot be bypassed by a later pass.
    ///
    /// The sync runtime's own cache write is gated separately on [`Services::writes_allowed`]:
    /// a cache written after a failed read would replace a file the app could not decode. The
    /// session therefore attaches no sync runtime while the gate is closed.
    fn allow_writes(&self, allowed: bool) {
        self.writes_allowed.store(allowed, Ordering::Relaxed);
    }

    /// Whether local state may be written.
    pub fn writes_allowed(&self) -> bool {
        self.writes_allowed.load(Ordering::Relaxed)
    }

    /// Records the state a persistence effect must write.
    fn snapshot(&self, state: &State) {
        *lock(&self.snapshot) = Some(state.clone());
    }

    /// Drops the snapshot so a stale copy is never written later.
    fn drop_snapshot(&self) {
        *lock(&self.snapshot) = None;
    }

    fn read_permission(&self, refresh: bool) -> Permission {
        self.authorization
            .read(refresh, |callback| self.notifications.permission(callback))
    }

    /// Re-reads the notification permission. Call on wake, unlock, network return, app
    /// activation and a settings change; the Session owns those hooks.
    ///
    /// A timed-out read keeps the settled answer. A successful read replaces it, so a person who
    /// enables notifications in System Settings is seen without relaunching.
    pub fn refresh_permission(&self) -> Permission {
        self.read_permission(true)
    }

    /// Registers the app-loop wake used when a prompt answer arrives off-thread.
    pub fn set_permission_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.authorization.set_wake_hook(wake);
    }

    /// Asks macOS for notification authorization at launch, as the Swift oracle does.
    ///
    /// Only `NotDetermined` prompts, at most once per process, always with sound. The answer
    /// lands in the cache, so a later poll reads what the person chose instead of asking again.
    pub fn begin_authorization(&self) -> bool {
        let permission = self.notification_permission();
        let notifications = &self.notifications;
        self.authorization.begin(permission, |callback| {
            notifications.request_permission(true, callback);
        })
    }
}

impl Capabilities for Services {
    fn open_meeting(
        &self,
        url: &str,
        selection: &browser::Selection,
        _urgent: bool,
    ) -> JoinPresentation {
        // Urgency must never authorize a different browser or profile.
        browser::present(self.browser.as_ref(), url, selection, false)
    }

    fn open_url(&self, url: &str) -> Outcome {
        // Only a web link may leave the app, and only through the browser capability.
        if !browser::is_openable_url(url) {
            return Outcome::Refused("not a web link");
        }
        match self.browser.open_url(url) {
            Ok(()) => Outcome::Done,
            Err(_) => Outcome::Refused("the browser did not open the link"),
        }
    }

    fn set_login_item(&self, enabled: bool) -> Outcome {
        // An unbundled copy cannot register; do not ask the system to try.
        if !self.login.state().is_supported() {
            return Outcome::Refused("launch at login is unsupported for this copy of the app");
        }
        match self.login.set_enabled(enabled) {
            Ok(_) => Outcome::Done,
            Err(_) => Outcome::Refused("launch at login could not be changed"),
        }
    }

    fn play_alert(&self) -> Outcome {
        let pulse = lock(&self.snapshot)
            .as_ref()
            .is_some_and(|s| s.settings.sound_pulse);
        let played = if pulse {
            self.runner.spawn_detached(
                "/usr/bin/afplay",
                &["/System/Library/Sounds/Pop.aiff".into()],
            )
        } else {
            sound::play_alert(self.runner.as_ref())
        };
        match played {
            Ok(()) => Outcome::Done,
            Err(_) => Outcome::Refused("the alert sound did not play"),
        }
    }

    fn persist(&self, _what: Persisted) -> Outcome {
        // One gate for every write, whatever queued it.
        if !self.writes_allowed() {
            return Outcome::Refused("local state could not be read, so it is not overwritten");
        }
        // The session sets the snapshot before running effects, so the write always has the
        // state the effect was queued from.
        let guard = lock(&self.snapshot);
        let Some(state) = guard.as_ref() else {
            return Outcome::Refused("no state to write");
        };
        match self.store.save(state) {
            Ok(()) => Outcome::Done,
            Err(_) => Outcome::Refused("local state could not be written"),
        }
    }

    fn notify(&self, request: Notify) -> Outcome {
        match request {
            Notify::Post(notification) => {
                // Fail closed on a permission that does not allow a banner: ask nothing.
                if !self.notification_permission().is_allowed() {
                    return Outcome::Refused("notifications are not allowed");
                }
                match self.notifications.deliver(&notification) {
                    Ok(()) => Outcome::Done,
                    Err(_) => Outcome::Refused("macOS refused the reminder notification"),
                }
            }
            Notify::Remove(ids) => {
                self.notifications.remove(&ids);
                Outcome::Done
            }
        }
    }

    fn network_available(&self) -> bool {
        // Attached sync runtime: a refresh request can reach the calendar and the runtime owns
        // the status line. Without one, a refresh fails closed with a visible status instead
        // of reporting a fetch that did not happen.
        self.network.load(Ordering::Relaxed)
    }

    fn notification_permission(&self) -> Permission {
        self.read_permission(false)
    }
}

// ---------------------------------------------------------------------------------------------
// The session
// ---------------------------------------------------------------------------------------------

/// What the runtime keeps between polls.
///
/// `State` is cloned for views, so the two things that must outlive one poll live here: the
/// services and the set of reminders already posted as notifications.
pub struct Session {
    log_diagnostics: bool,
    /// Reminders already presented by the overlay, independent of the window beneath it.
    presented_reminders: Vec<(String, i64)>,
    sound_repeat: Option<SoundRepeat>,
    services: Services,
    notified: BTreeSet<String>,
    quiet_due: Vec<String>,
    settings_visible: bool,
    accounts: Option<accounts::Runtime>,
    inventory: lifecycle::Inventory,
    provider_factory: Option<lifecycle::Factory>,
    configured_client: Option<String>,
    desktop: desktop::Import,
    /// The calendar refresh runtime, attached after sign-in. `None` is the disconnected app.
    sync: Option<sync::Runtime>,
    sync_wake: Option<sync::Wake>,
    /// The live multi-client runtime: one provider, account worker and calendar per client.
    ///
    /// Inert without a factory, which keeps the legacy single-provider harness and its
    /// tests unchanged. The production launch installs the factory, so every live client
    /// has its own credential namespace.
    pub(super) clients: clients::Runtime,
}

struct SoundRepeat {
    id: String,
    start: i64,
    interval: Option<u32>,
    at: i64,
}

impl Session {
    /// The live session. Only the executable reaches this, and only outside a test build.
    #[cfg(not(test))]
    pub fn system() -> Self {
        let mut session = Self::with_services(Services::system());
        session.log_diagnostics = true;
        session.clients.factory = Some(Box::new(lifecycle::client));
        session.clients.secrets = Some(crate::google::system_client_secrets());
        session.desktop.picker = Some(Arc::new(crate::native::desktop_json::pick));
        session
    }

    /// A session over injected services: the executable's wiring with the host replaced.
    pub fn with_services(services: Services) -> Self {
        Self {
            log_diagnostics: false,
            presented_reminders: Vec::new(),
            sound_repeat: None,
            services,
            notified: BTreeSet::new(),
            quiet_due: Vec::new(),
            settings_visible: false,
            accounts: None,
            inventory: lifecycle::Inventory::Ready,
            provider_factory: None,
            configured_client: None,
            desktop: desktop::Import::default(),
            sync: None,
            sync_wake: None,
            clients: clients::Runtime::default(),
        }
    }

    /// Attaches the calendar refresh runtime.
    ///
    /// `None` is the default: a disconnected app with no credentials and no fetch. The host
    /// attaches a runtime only after a successful sign-in, so nothing here invents a session
    /// or a credential.
    pub fn with_sync(mut self, runtime: sync::Runtime) -> Self {
        self.attach_sync(runtime);
        self
    }

    fn attach_sync(&mut self, mut runtime: sync::Runtime) {
        if let Some(wake) = &self.sync_wake {
            runtime.set_completion_wake(wake.clone());
        }
        self.sync = Some(runtime);
        self.services.attach_sync(true);
    }

    /// The attached refresh runtime, for the host's first-connection bootstrap and for tests.
    pub fn sync_mut(&mut self) -> Option<&mut sync::Runtime> {
        self.sync.as_mut()
    }

    /// Registers the wake the sync worker calls when a fetch result lands.
    ///
    /// The hook runs on the worker thread, so it must be cheap and must not touch [`State`].
    pub fn set_sync_wake(&mut self, wake: sync::Wake) {
        self.services.notifications.set_wake(wake.clone());
        self.services.set_permission_wake(wake.clone());
        self.sync_wake = Some(wake.clone());
        self.clients.set_wake(wake.clone());
        if let Some(accounts) = &mut self.accounts {
            accounts.set_wake(wake.clone());
        }
        if let Some(runtime) = &mut self.sync {
            runtime.set_completion_wake(wake);
        }
    }

    /// Asks the calendar runtime for a refresh, when one is attached.
    ///
    /// Call on launch, on wake, on a refresh request and after any change to the fetch inputs.
    /// A fetch is read-only, so a closed write gate never blocks it: after a failed read the
    /// app still shows live meetings, and only the writes are refused.
    pub fn request_sync(&mut self, state: &State) {
        if self.clients.active() {
            // Every attached client is asked; a client that is not ready contributes nothing
            // and never delays another client's fetch.
            self.clients.request_sync(state);
            return;
        }
        if self.client_change_pending(state) {
            return;
        }
        match self.inventory {
            lifecycle::Inventory::Reading => return,
            lifecycle::Inventory::Unavailable(_) => {
                if self
                    .accounts
                    .as_mut()
                    .is_some_and(accounts::Runtime::recover)
                {
                    self.inventory = lifecycle::Inventory::Reading;
                } else {
                    self.inventory = lifecycle::Inventory::retry(state);
                }
                return;
            }
            lifecycle::Inventory::Ready => {}
        }
        if let Some(runtime) = &mut self.sync {
            runtime.request(state);
        }
    }

    /// The services this session carries out effects with.
    pub fn services(&self) -> &Services {
        &self.services
    }

    /// What the runtime knows about its own ability to protect.
    fn signals(&self, state: &State) -> Signals {
        let now = state.now.timestamp();
        if self.clients.active() {
            let outlook = self.clients.outlook(state);
            return Signals {
                incomplete_coverage: outlook.incomplete_coverage,
                notifications_allowed: self.services.notification_permission().is_allowed(),
                sync_available: outlook.sync_available,
                reconnect: outlook.reconnect,
                multi_client: true,
            };
        }
        Signals {
            incomplete_coverage: self
                .sync
                .as_ref()
                .is_some_and(|sync| sync.incomplete_coverage(now)),
            notifications_allowed: self.services.notification_permission().is_allowed(),
            sync_available: self.sync.is_some() && self.inventory == lifecycle::Inventory::Ready,
            reconnect: self
                .sync
                .as_ref()
                .is_some_and(sync::Runtime::needs_reconnect),
            multi_client: false,
        }
    }

    /// Starts from nothing and restores what the person already had.
    ///
    /// No demo data is involved: `State::default()` is the disconnected app, while
    /// `State::new()` is the synthetic demo. The clock and the surface are the runtime's,
    /// never the store's.
    pub fn initial(&mut self) -> State {
        let now = Local::now();
        let mut state = State {
            now,
            month: MonthView {
                expanded: false,
                month: first_of_month(now.date_naive()),
                today: now.date_naive(),
            },
            ..State::default()
        };

        // The session declares the route it can actually serve, before anything dispatches:
        // live client runtimes address one validated client per request, the injected legacy
        // harness owns a single provider. Nothing about this is persisted, and a session that
        // declares nothing keeps the strict client-scoped route.
        state.edit.single_provider = !self.clients.active();
        // The cache is filtered against the current clock, so the clock is set first.
        let loaded = self.services.store.load(&mut state);
        if self.log_diagnostics {
            state.diagnostics.enable_logging();
        }
        // One gate for the whole session: a failed read blocks every later write.
        self.services.allow_writes(loaded.is_ok());
        if loaded.is_err() {
            state.warnings.persistence = true;
        }

        state.now = now;
        state.month.today = now.date_naive();
        state.surface = Surface::Agenda;
        state.preview = Preview::Off;
        // Swift starts the session in presentation mode when the person saved it as the
        // default; the mode itself is a session toggle, the default is the setting.
        state.presentation_mode = state.settings.presentation_default;
        state.fallbacks.clear();
        state.effects.clear();

        self.configure_accounts(&mut state);
        self.recover_accounts(&mut state);
        // Every saved client reads its own inventory; its calendar joins the merged
        // coordinator only after that read succeeds.
        self.clients.start(&mut state);
        state.refresh();
        state.health = health(&state, self.signals(&state));
        // The Swift controller asks for notification authorization once at launch.
        self.services.begin_authorization();
        present(&mut state);
        // A prompt first fetch, when the host attached a runtime.
        self.request_sync(&state);
        state
    }

    /// One poll: advance, present, carry effects, refresh the calendar, keep notifications
    /// in step, and recompute the protection block.
    ///
    /// Returns true when a view must repaint.
    pub fn poll(&mut self, state: &mut State, now: DateTime<Local>) -> bool {
        self.poll_with_grace(state, now, false)
    }

    fn poll_with_grace(&mut self, state: &mut State, now: DateTime<Local>, grace: bool) -> bool {
        let mut repaint = state.advance(now);
        repaint |= self.poll_desktop(state);
        if self.clients.active() {
            // One turn for every live client: scoped commands first, then each worker's
            // results, then the merged publication and the one cache write.
            repaint |= self.clients.poll(
                state,
                &mut self.desktop.imports,
                self.services.writes_allowed(),
            );
            self.services.attach_sync(self.clients.has_sync());
        }
        if self.configure_accounts(state) {
            self.recover_accounts(state);
            repaint = true;
        }
        repaint |= self.poll_accounts(state);
        // The last completion may be the only wake. Switch on this turn,
        // before any result from the previous Calendar transport can publish.
        if self.client_change_pending(state) && self.configure_accounts(state) {
            self.recover_accounts(state);
            repaint = true;
        }
        let switching = self.client_change_pending(state);
        if let lifecycle::Inventory::Unavailable(at) = self.inventory
            && !switching
            && now.timestamp() >= at
        {
            self.recover_accounts(state);
            repaint = true;
        }
        // A completion can be the only wake before a meeting starts. Present its
        // reminders and drain their effects in this same turn. A read-only fetch and its
        // completion are never blocked by the write gate; only the runtime's cache write is.
        if !switching
            && self.inventory == lifecycle::Inventory::Ready
            && let Some(runtime) = &mut self.sync
        {
            runtime.set_writes_allowed(self.services.writes_allowed());
            repaint |= runtime.poll(state);
        }
        let quiet = grace || state.presentation_mode;
        if quiet && !state.alert.is_empty() && state.preview.is_alert() {
            state.preview = Preview::Off;
            state.effects.retain(|effect| !is_preview_effect(effect));
            repaint = true;
        }
        let settings = state.surface == Surface::Settings;
        let due = if quiet {
            state.derived.due.clone()
        } else {
            Vec::new()
        };
        let refresh_requested = state
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Refresh | Effect::SaveSettings));
        if settings != self.settings_visible
            || (!due.is_empty() && due != self.quiet_due)
            || refresh_requested
        {
            self.services.refresh_permission();
        }
        self.settings_visible = settings;
        self.quiet_due = due;
        // The launch read may have completed after initial() returned. Prompt
        // only on the host thread, and only once for a confirmed undecided status.
        self.services.begin_authorization();
        // Only one destination can be foregrounded. An unrelated notification
        // must never displace a valid request from this same turn.
        if let Some(id) = self
            .services
            .notifications
            .take_clicks()
            .into_iter()
            .rev()
            .find(|id| {
                id == "meeting-shield.reconnect" || id.starts_with(shell::NOTIFICATION_PREFIX)
            })
        {
            state.notification.request = Some(id);
        }
        repaint |= route_notification(state);
        if state.notification.selected.is_some()
            && (!quiet
                || state.surface != Surface::Alert
                || state
                    .notification
                    .selected
                    .as_ref()
                    .is_some_and(|id| !state.derived.due.contains(id)))
        {
            state.notification.selected = None;
        }
        if (!grace || state.presentation_mode)
            && state.notification.selected.is_none()
            && !state.notification.open_agenda
            && (state.surface != Surface::Settings || state.preview.is_alert())
        {
            repaint |= present(state);
        }

        let mut effects = state.take_effects();
        // The native alert floats over Settings and join strips. A surface change
        // can queue another presentation for an overlay that never went away.
        effects.retain(|effect| !matches!(effect, Effect::PlayAlertSound { .. }));
        let reminders = &state.alert.reminders;
        self.presented_reminders.retain(|(id, start)| {
            !state.presentation_mode
                && reminders
                    .iter()
                    .any(|r| r.event.id == *id && r.event.start.timestamp() == *start)
        });
        let visible = !quiet && !state.preview.is_alert() && !reminders.is_empty();
        let initial = visible && self.presented_reminders.len() < reminders.len();
        if initial {
            self.presented_reminders = reminders
                .iter()
                .map(|r| (r.event.id.clone(), r.event.start.timestamp()))
                .collect();
        }
        let audible = visible && state.settings.sound_enabled && !state.alert.compact;
        if initial && audible {
            effects.push(Effect::PlayAlertSound {
                urgent: state.settings.urgent_repeat_sound,
            });
        }
        if !audible || !state.settings.urgent_repeat_sound {
            self.sound_repeat = None;
        } else {
            let now = now.timestamp();
            let interval = state.settings.sound_repeat_seconds;
            let pending = self.sound_repeat.take().filter(|repeat| {
                !initial
                    && repeat.interval == interval
                    && state.alert.reminders.iter().any(|r| {
                        r.event.id == repeat.id && r.event.start.timestamp() == repeat.start
                    })
            });
            let due = pending.as_ref().is_some_and(|repeat| repeat.at <= now);
            if due {
                effects.push(Effect::PlayAlertSound { urgent: true });
            }
            self.sound_repeat = state
                .alert
                .reminders
                .iter()
                .filter_map(|r| {
                    let start = r.event.start.timestamp();
                    let at = match interval {
                        Some(seconds @ (15 | 30)) => pending
                            .as_ref()
                            .filter(|_| !due)
                            .map_or(now + i64::from(seconds), |repeat| repeat.at),
                        Some(_) => return None,
                        None => start - shield_engine::scheduler::DANGER_POINT_SECONDS,
                    };
                    (at > now && at < r.event.end.timestamp()).then(|| SoundRepeat {
                        id: r.event.id.clone(),
                        start,
                        interval,
                        at,
                    })
                })
                .min_by_key(|repeat| repeat.at);
        }
        // A refresh request or a change to the fetch inputs asks the calendar runtime.

        let carried: Vec<Effect> = effects
            .into_iter()
            .filter(|effect| match effect {
                // Only the native host handles this explicit Settings request.
                Effect::OpenNotificationSettings => false,
                _ => true,
            })
            .collect();

        let mut write_attempted = false;
        let mut write_failed = false;
        let mut refresh_attempted = false;
        let mut refresh_refused = false;

        if !carried.is_empty() {
            self.services.snapshot(state);
            let report = shell::run(&self.services, state, carried);
            self.services.drop_snapshot();

            // Only a confirmed success acknowledges, and only the occurrence its result names.
            repaint |= shell::apply_launch_results(state, &report).changed();
            for carried in &report.carried {
                if let Some(strip) = &carried.strip {
                    state.browser_result(&carried.effect, strip);
                }
            }

            for carried in &report.carried {
                match carried.effect {
                    Effect::SaveSettings | Effect::SaveReminders => {
                        write_attempted = true;
                        write_failed |= carried.outcome.refused();
                    }
                    Effect::Refresh => {
                        refresh_attempted = true;
                        refresh_refused |= carried.outcome.refused();
                    }
                    _ => {}
                }
            }

            // An acknowledgement queues its own persistence effect; carry it now so the
            // dismissal is durable before the next poll.
            let follow_up = state.take_effects();
            if !follow_up.is_empty() {
                self.services.snapshot(state);
                let follow_up_report = shell::run(&self.services, state, follow_up);
                self.services.drop_snapshot();
                for carried in &follow_up_report.carried {
                    if matches!(carried.effect, Effect::SaveSettings | Effect::SaveReminders) {
                        write_attempted = true;
                        write_failed |= carried.outcome.refused();
                    }
                }
                repaint = true;
            }
        }

        if write_attempted {
            self.clients.settings_result(state, !write_failed);
        }
        if write_attempted && state.warnings.persistence != write_failed {
            state.warnings.persistence = write_failed;
            repaint = true;
        }

        if refresh_attempted {
            // With no runtime attached, a refresh cannot fetch at all: say so. An attached
            // runtime owns the status line itself and clears it on a successful refresh.
            if self.sync.is_none() && !self.clients.active() {
                let status = refresh_refused.then(|| AUTH_UNAVAILABLE.to_string());
                if state.warnings.status != status {
                    state.warnings.status = status;
                    repaint = true;
                }
            }
        }

        if refresh_requested && (self.inventory == lifecycle::Inventory::Ready || refresh_attempted)
        {
            self.request_sync(state);
        }
        let next = if self.clients.active() {
            self.clients.next_wake()
        } else {
            match self.inventory {
                _ if switching => None,
                lifecycle::Inventory::Unavailable(at) => Some(at),
                lifecycle::Inventory::Reading => None,
                lifecycle::Inventory::Ready => {
                    self.sync.as_ref().and_then(sync::Runtime::next_refresh_at)
                }
            }
        };
        let next = next
            .into_iter()
            .chain(self.sound_repeat.as_ref().map(|r| r.at))
            .min();
        if let Some(refresh) = next {
            // The host arms one timer from `derived.next_action_at`: the earlier of the
            // reminder wake and the refresh deadline, so a fetch cannot be late.
            let merged = Some(
                state
                    .derived
                    .next_action_at
                    .map_or(refresh, |current| current.min(refresh)),
            );
            if state.derived.next_action_at != merged {
                state.derived.next_action_at = merged;
                repaint = true;
            }
        }

        let sync = shell::sync_notifications(
            &self.services,
            state,
            &mut self.notified,
            quiet && state.notification.selected.is_none(),
        );
        if sync.ran {
            let alternate = sync.undelivered.first().cloned();
            if alternate != state.notification.alternate {
                state.notification.alternate = alternate;
                repaint = true;
            }
            let warning = sync.refused.map(str::to_string);
            if state.warnings.notification != warning {
                state.warnings.notification = warning;
                repaint = true;
            }
        }
        if sync.changed() {
            repaint = true;
        }

        // The protection block follows what is actually true now: a denied permission, a
        // failed write, a paused account or cached data must never read as healthy.
        let next = health(state, self.signals(state));
        if health_differs(&state.health, &next) {
            state.health = next;
            repaint = true;
        }

        repaint
    }
}

// ---------------------------------------------------------------------------------------------
// The executable's two entrypoints
// ---------------------------------------------------------------------------------------------

/// The process-wide session behind [`initial`] and [`poll`].
#[cfg(not(test))]
static SESSION: std::sync::OnceLock<Mutex<Session>> = std::sync::OnceLock::new();

#[cfg(not(test))]
fn session() -> &'static Mutex<Session> {
    SESSION.get_or_init(|| Mutex::new(Session::system()))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The state the executable starts with: nothing invented, everything restored.
#[cfg(not(test))]
pub fn initial() -> State {
    lock(session()).initial()
}

/// Advances the real runtime by one poll. See the module docs for what happens in order.
#[cfg(not(test))]
pub fn poll(state: &mut State, now: DateTime<Local>, grace: bool) -> bool {
    lock(session()).poll_with_grace(state, now, grace)
}

/// Asks the calendar runtime for a refresh: call it from the host's wake hook.
#[cfg(not(test))]
pub fn request_sync(state: &State) {
    lock(session()).request_sync(state);
}

#[cfg(not(test))]
pub fn refresh_permission() {
    lock(session()).services.refresh_permission();
}

fn route_notification(state: &mut State) -> bool {
    let Some(identifier) = state.notification.request.take() else {
        return false;
    };
    if identifier == "meeting-shield.reconnect" {
        state.surface = Surface::Settings;
        state.notification.selected = None;
        return true;
    }
    let Some(id) = identifier.strip_prefix(shell::NOTIFICATION_PREFIX) else {
        return false;
    };
    state.refresh();
    state.alert.invalidate_selection();
    state.alert.expand();
    if let Some(index) = state.alert.reminders.iter().position(|r| r.event.id == id) {
        state.notification.selected = Some(id.to_owned());
        state.alert.select(index);
        state.surface = Surface::Alert;
    } else {
        state.notification.selected = None;
        state.notification.open_agenda = true;
        state.surface = Surface::Agenda;
    }
    true
}

/// Attach an authorized transport after startup, retaining the host wake registered at launch.
#[cfg(not(test))]
pub fn attach_sync(runtime: sync::Runtime, state: &State) {
    let mut session = lock(session());
    session.attach_sync(runtime);
    session.request_sync(state);
}

/// Registers the wake the sync worker calls when a fetch result lands.
#[cfg(not(test))]
pub fn set_sync_wake(wake: sync::Wake) {
    lock(session()).set_sync_wake(wake);
}

// ---------------------------------------------------------------------------------------------
// Presentation and health
// ---------------------------------------------------------------------------------------------

/// Opens the alert surface when a reminder is due and nothing is showing it.
///
/// A due reminder outranks a synthetic preview: Swift shows the preview as a sheet inside
/// Settings, and a meeting that becomes due must reach the person. The runtime leaves the
/// preview, drops the effect the preview queued and presents the real alert. Dropping it is
/// safe because a preview queues only display and diagnostic lines — never work that reaches
/// the host — and the boundary would drop them anyway.
///
/// A fallback strip keeps its own place, so an alert never covers it.
fn present(state: &mut State) -> bool {
    // Presentation mode is a quiet channel, not a suppression of the reminder itself. Swift
    // `ReminderPresentationDecision`: a due reminder chooses `.deliverNotifications` instead of
    // `.presentFullScreen`, and a window that is already showing is hidden. The reminder stays
    // alerting, so notifications still deliver and the alert returns when the mode ends.
    if state.presentation_mode {
        return hide_alert(state);
    }

    if state.alert.is_empty() {
        return false;
    }

    if state.preview.is_alert() {
        state.preview = Preview::Off;
        state.effects.retain(|effect| !is_preview_effect(effect));
        if state.surface == Surface::Alert {
            return true;
        }
        state.present_alert();
        return true;
    }

    if matches!(state.surface, Surface::Alert | Surface::Fallback) {
        return false;
    }
    state.present_alert();
    true
}

/// Hides the alert window without touching a reminder.
///
/// Called while presenting: the window must not be on screen, but nothing about the meeting
/// changes, so no dismissal, snooze or acknowledgement is recorded.
fn hide_alert(state: &mut State) -> bool {
    if state.surface != Surface::Alert {
        return false;
    }
    state.surface = Surface::Agenda;
    state.effects.push(Effect::Close(Surface::Alert));
    true
}

/// Effects that only exist to describe the preview. They never carry host work.
fn is_preview_effect(effect: &Effect) -> bool {
    matches!(
        effect,
        Effect::Log("alertPreview") | Effect::Log("menuPreview")
    )
}

/// What the runtime knows about its own ability to protect.
#[derive(Clone, Copy, Debug)]
struct Signals {
    incomplete_coverage: bool,
    reconnect: bool,
    /// The system allows a notification banner.
    notifications_allowed: bool,
    /// A calendar fetch can run.
    sync_available: bool,
    /// True while live clients are attached: a single global sign-in has no target.
    multi_client: bool,
}

/// The protection block for what is actually known.
///
/// A disconnected app says so instead of showing the default "healthy" line, and a connected
/// one is only "healthy" when nothing is degraded: every account enabled, alerts on for a
/// calendar, a fetch possible, no cached-only data, notifications allowed and local state
/// readable. Anything less is "partly protected" with the reason in the schedule line.
fn health(state: &State, signals: Signals) -> Health {
    if state.accounts.is_empty() {
        return Health {
            level: HealthLevel::Unavailable,
            title: "Calendar not connected".to_string(),
            coverage: "No calendar account is connected.".to_string(),
            schedule:
                "Meeting Shield cannot remind you about meetings until an account is connected."
                    .to_string(),
            // One global sign-in has no target when several clients can own an account: the
            // per-client controls in Settings are the only safe way to choose one.
            actions: if signals.multi_client {
                vec![HealthAction::OpenSettings]
            } else {
                vec![HealthAction::Reconnect, HealthAction::OpenSettings]
            },
        };
    }

    if !state.accounts.iter().any(|account| account.enabled) {
        return Health {
            level: HealthLevel::Unavailable,
            title: "Accounts are paused".to_string(),
            coverage: "Every connected account is paused.".to_string(),
            schedule: "Turn an account back on in Settings to protect its meetings.".to_string(),
            actions: vec![HealthAction::OpenSettings],
        };
    }

    let alerting = state.calendars.iter().any(|calendar| {
        calendar.selected
            && calendar.alert_enabled
            && calendar.access != CalendarAccess::None
            && state
                .account(&calendar.account_id)
                .is_some_and(|a| a.enabled)
    });
    if !alerting {
        return Health {
            level: HealthLevel::Unavailable,
            title: "Alerts are off".to_string(),
            coverage: "No calendar has alerts turned on.".to_string(),
            schedule: "Turn alerts on for a calendar in Settings.".to_string(),
            actions: vec![HealthAction::OpenSettings],
        };
    }

    let mut reasons: Vec<&str> = Vec::new();
    if signals.incomplete_coverage {
        reasons.push("Some selected calendars could not be refreshed.");
    }
    if signals.reconnect {
        reasons.push("Reconnect Google Calendar in Settings to resume refreshes.");
    }
    if !signals.sync_available {
        reasons.push("Calendar refresh is unavailable. Meetings come from the local cache.");
    }
    if state.events.iter().any(|event| event.from_cache) {
        reasons.push("Cached meetings may be out of date.");
    }
    if !signals.notifications_allowed {
        reasons.push("Notifications are off, so reminders only appear in the app.");
    } else if state.warnings.notification.is_some() {
        reasons.push("A reminder could not be delivered by notification.");
    }
    if state.warnings.persistence {
        reasons.push("Local settings could not be read or saved.");
    }
    if state.accounts.iter().any(|account| !account.enabled) {
        reasons.push("One connected account is paused.");
    }

    let meetings = state.agenda().len();
    let window = state.settings.visibility.summary();
    let coverage = match meetings {
        0 => format!("No meetings in {window}"),
        1 => format!("1 meeting in {window}"),
        count => format!("{count} meetings in {window}"),
    };

    if reasons.is_empty() {
        return Health {
            level: HealthLevel::Healthy,
            title: "Protection is healthy".to_string(),
            coverage,
            schedule: format!("Alerts {} before each meeting", state.settings.lead_label()),
            actions: vec![HealthAction::Refresh, HealthAction::OpenSettings],
        };
    }

    Health {
        level: HealthLevel::Partial,
        title: "Partly protected".to_string(),
        coverage,
        schedule: reasons.join(" "),
        actions: if signals.sync_available {
            vec![HealthAction::Refresh, HealthAction::OpenSettings]
        } else {
            vec![HealthAction::OpenSettings]
        },
    }
}

/// Whether two protection blocks say the same thing.
fn health_differs(before: &Health, after: &Health) -> bool {
    before.level != after.level
        || before.title != after.title
        || before.coverage != after.coverage
        || before.schedule != after.schedule
        || before.actions != after.actions
}

fn first_of_month(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date)
}

#[cfg(test)]
mod tests;
