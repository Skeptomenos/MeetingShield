//! Calendar refresh: the engine's coordinator, run off the Rune thread.
//!
//! Owner: sync worker. `src/production.rs` (production worker) owns the declaration
//! `pub mod sync;`, holds the refresh runtimes per session and drives them. Nothing else may
//! reach the engine's coordinator directly.
//!
//! Two entry points exist. One configured desktop client uses [`Runtime`] as described
//! below. Several clients at once use [`Combined`], which drives one runtime per client,
//! routes each to the accounts bound to it, publishes one merged agenda and writes the one
//! shared cache — so no client can trim another's data.
//!
//! # Contract for the production worker
//!
//! ```ignore
//! let cache = shield_engine::sync::SyncCache::load(&cache_path).unwrap_or_default();
//! let mut sync = sync::Runtime::new(transport, cache, cache_path);
//! sync.set_completion_wake(waker); // optional: call a host wake when a fetch lands
//! // On initial start, wake, timer deadline and any fetch-relevant change:
//! sync.request(&state);
//! // On every turn, after the effects of this turn:
//! repaint |= sync.poll(&mut state);
//! // Feed this deadline to the host's timer:
//! let deadline = sync.next_refresh_at();
//! ```
//!
//! * [`Runtime::request`] never blocks. It queues at most one fetch generation; a
//!   second request while one runs is coalesced by the coordinator into one trailing
//!   refresh. [`Runtime::poll`] publishes the cached view, applies a completed fetch
//!   (publishing the new view before running the coordinator's trailing job) and saves
//!   the privacy-filtered cache.
//! * [`Runtime::poll`] also re-requests on its own when `next_refresh_at` has passed or
//!   when the fetch inputs changed (accounts, selection, visibility). Calling
//!   `request` is therefore an optimisation for a prompt start, not the only trigger.
//! * When a runtime is attached it owns [`crate::state::Warnings::status`]: production
//!   reports a carried `Effect::Refresh` as `Outcome::Done` without writing that field,
//!   and does not use [`super::AUTH_UNAVAILABLE`] any more. The runtime clears the line
//!   when a refresh succeeds.
//! * The cache path is `storage::Store::cache_path()` (`event-cache.json`). The runtime
//!   is the only writer of that file; storage reads it through `SyncCache::load` and
//!   `sync::cache::fallback`.
//! * The first catalogue for an account follows the provider's selections. Later
//!   discoveries start unselected. The session persists the catalogue and
//!   requests the selected calendars' events.
//! * Tests: [`Runtime::settle`] (test builds only) waits for the next completion and
//!   applies it, so no test sleeps, polls or depends on thread timing.
//!
//! # Threading
//!
//! [`Runtime::new`] moves the injected transport into one worker thread. A job is the
//! engine's [`Job`]; it owns its inputs and has no access to the coordinator's cache, so
//! only [`Runtime::poll`] on the UI thread can commit a result through
//! `Coordinator::finish`. A late or superseded generation is discarded by the
//! coordinator as `Stale` and never reaches `State`.
//!
//! # What is published
//!
//! * Calendars: provider names, primary flag, colour and access are refreshed; the
//!   person's selection, alert switch, lead override and filters are preserved. A
//!   calendar the provider stops reporting is **not** removed here — removing an
//!   account is the session's job — so a failed catalogue fetch can never erase the
//!   person's settings.
//! * Events: the engine's selected, windowed occurrences with their source identity
//!   (`id`, `ical_uid`, `original_start`, `recurring_event_id`) and links. An event is
//!   marked [`crate::state::Event::from_cache`] when the account did not fetch in this
//!   process or its latest fetch failed.
//! * Status: a failed refresh, a save failure and a lost worker each read as one short
//!   line. A healthy refresh clears it.
//! * Diagnostics: every applied turn records each account's own last success, its failure,
//!   its failure count and the next attempt in [`crate::state::State::diagnostics`]. The
//!   timestamp is the account's own completion, never the clock, so a failed attempt or a
//!   peer's success cannot advance or clear it. A superseded generation records nothing, and
//!   a row leaves with its account: removed, retired and paused accounts are dropped.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
#[cfg(test)]
use std::time::Duration;

use shield_engine::calendar::{
    Busy as EngineBusy, EventType as EngineEventType, GoogleCalendarSummary, NormalizedEvent,
    Rsvp as EngineRsvp,
};
use shield_engine::sync::{
    Account as SyncAccount, Completed, Coordinator, Disposition, Failure, Job, Snapshot, SyncCache,
    Transport, View, Window,
};

use crate::engine_adapter::{local_time, view_link};
use crate::state::{
    Account, AgendaCoverage, Busy, Calendar, CalendarAccess, CalendarOptions, Event, EventType,
    Rsvp, State, VisibilityKind,
};

/// One short status line for a refresh that could not complete.
pub const REFRESH_FAILED: &str =
    "A calendar refresh failed. Saved meetings are shown where available.";

/// One short status line for a request the coordinator refused.
pub const REFRESH_UNAVAILABLE: &str = "Calendar refresh could not start.";

/// One short status line for a worker thread that ended.
pub const REFRESH_STOPPED: &str = "Calendar refresh stopped unexpectedly.";

/// One short status line for a cache write that failed.
pub const CACHE_UNSAVED: &str = "Cached meetings could not be saved.";

/// How long [`Runtime::settle`] waits for the worker. Test builds only.
#[cfg(test)]
const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

/// The host's wake hook, called on the worker thread after a result is queued.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// The fetch inputs that make one generation distinct from the next.
///
/// This mirrors `shield_engine::sync::Inputs`: enabled accounts with their display
/// names, the explicit calendar selection and the visibility window. A change here is
/// what makes a running generation stale.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FetchInputs {
    accounts: BTreeMap<String, String>,
    selection: BTreeSet<String>,
    visibility: (VisibilityKind, i32, i32),
    /// The accounts this runtime may fetch; `None` fetches every account in the state.
    ///
    /// Part of the identity of a generation: when a client gains or loses an account, the
    /// result of the previous selection must not commit.
    scope: Option<BTreeSet<String>>,
}

impl FetchInputs {
    fn scoped(state: &State, scope: Option<&BTreeSet<String>>) -> Self {
        Self {
            accounts: state
                .accounts
                .iter()
                .filter(|account| account.enabled)
                .filter(|account| scope.is_none_or(|only| only.contains(&account.id)))
                .map(|account| (account.id.clone(), account.display_name.clone()))
                .collect(),
            selection: state
                .calendars
                .iter()
                .filter(|calendar| calendar.selected)
                .map(|calendar| scoped(&calendar.account_id, &calendar.id))
                .collect(),
            visibility: (
                state.settings.visibility.kind,
                state.settings.visibility.hours,
                state.settings.visibility.days,
            ),
            scope: scope.cloned(),
        }
    }
}

/// The production refresh runtime.
///
/// Construct once per session, then drive from the host's poll. See the module docs for
/// the contract.
pub struct Runtime {
    coordinator: Coordinator,
    jobs: Sender<Job>,
    completions: Receiver<(Completed, Vec<String>)>,
    /// Jobs dispatched but not received, including generations cancelled on Apply.
    outstanding: usize,
    reconnect: Vec<String>,
    /// Kept so the worker is named and its lifetime is explicit; dropping the sender
    /// ends it. The runtime never joins on drop, so quitting cannot block on a fetch.
    _worker: Option<JoinHandle<()>>,
    wake: Arc<Mutex<Option<Wake>>>,
    path: PathBuf,
    /// The inputs the last request used, or `None` before the first one.
    requested: Option<FetchInputs>,
    coverage: AgendaCoverage,
    /// The enabled account ids the last request saw.
    enabled: BTreeSet<String>,
    /// Accounts that completed a fetch in this process.
    fresh: BTreeSet<String>,
    /// The last status derived from a view.
    view_status: Option<String>,
    published_status: Option<String>,
    /// A request the coordinator refused.
    request_error: Option<Failure>,
    /// The cache save is due.
    cache_dirty: bool,
    /// The last cache save failed.
    cache_unsaved: bool,
    /// Whether the cache file may be written.
    ///
    /// Production closes this after a failed read of the app's local state, so a fetch still
    /// publishes live meetings while the file the app could not decode stays untouched. The
    /// fetch and its completion are read-only and never gated.
    writes_allowed: bool,
    /// The view must be republished on the next poll.
    republish: bool,
    /// The worker ended or could not start. No further fetch is possible.
    stopped: bool,
    /// The accounts this runtime may fetch. `None` fetches every account in the state.
    ///
    /// [`Combined`] narrows a per-client runtime to the accounts bound to that client, so no
    /// transport can reach an identity or a calendar it does not own.
    scope: Option<BTreeSet<String>>,
    /// A [`Combined`] owns publishing and the one cache write while this stays true.
    ///
    /// The guard is deliberately in [`Runtime::save_cache`]: a runtime that is driven one
    /// turn by mistake still cannot trim another client's cache or replace the shared file.
    managed: bool,
}

impl Runtime {
    /// A runtime over an injected transport and an already-loaded cache.
    ///
    /// The transport is moved to the worker thread; nothing else touches it. The cache
    /// is the coordinator's starting copy (the caller loads it with `SyncCache::load`,
    /// an empty cache when the file is missing or unreadable). `path` is where
    /// [`Runtime::poll`] saves it, privacy-filtered.
    pub fn new(transport: Box<dyn Transport + Send>, cache: SyncCache, path: PathBuf) -> Self {
        Self::worker(transport, cache, path, Vec::new)
    }

    pub fn from_provider(
        provider: Arc<dyn crate::google::Provider>,
        cache: SyncCache,
        path: PathBuf,
    ) -> Self {
        Self::worker(provider.transport(), cache, path, move || {
            provider.reconnect_required()
        })
    }

    /// A runtime over a transport and an injected "needs a sign-in" signal. Test builds only.
    ///
    /// Production reaches the same worker path through [`Runtime::from_provider`]; this
    /// constructor lets a synthetic test decide what the provider reports after a fetch.
    #[cfg(test)]
    pub(super) fn new_with_reconnect(
        transport: Box<dyn Transport + Send>,
        cache: SyncCache,
        path: PathBuf,
        reconnect: impl Fn() -> Vec<String> + Send + 'static,
    ) -> Self {
        Self::worker(transport, cache, path, reconnect)
    }

    fn worker(
        transport: Box<dyn Transport + Send>,
        cache: SyncCache,
        path: PathBuf,
        reconnect: impl Fn() -> Vec<String> + Send + 'static,
    ) -> Self {
        let (job_sender, job_receiver) = mpsc::channel::<Job>();
        let (done_sender, done_receiver) = mpsc::channel();
        let wake: Arc<Mutex<Option<Wake>>> = Arc::new(Mutex::new(None));
        let worker_wake = Arc::clone(&wake);

        let worker = thread::Builder::new()
            .name("meeting-shield-calendar-sync".to_string())
            .spawn(move || {
                let mut transport = transport;
                while let Ok(job) = job_receiver.recv() {
                    let completed = job.run(transport.as_mut());
                    if done_sender.send((completed, reconnect())).is_err() {
                        break;
                    }
                    let wake = lock(&worker_wake).clone();
                    if let Some(wake) = wake {
                        wake();
                    }
                }
            })
            .ok();

        let stopped = worker.is_none();
        let cache_dirty = cache != SyncCache::default();
        Self {
            coordinator: Coordinator::new(cache),
            jobs: job_sender,
            completions: done_receiver,
            outstanding: 0,
            reconnect: Vec::new(),
            _worker: worker,
            wake,
            path,
            requested: None,
            coverage: AgendaCoverage::Unknown,
            enabled: BTreeSet::new(),
            fresh: BTreeSet::new(),
            view_status: None,
            published_status: None,
            request_error: None,
            cache_dirty,
            cache_unsaved: false,
            writes_allowed: true,
            republish: false,
            stopped,
            scope: None,
            managed: false,
        }
    }

    /// Registers the host wake called after a fetch result is queued.
    ///
    /// The host passes a waker that ends its idle wait (for example one that posts to the
    /// Rune event loop). The call happens on the worker thread, so the hook must be
    /// cheap and must not touch [`State`].
    pub fn set_completion_wake(&mut self, wake: Wake) {
        *lock(&self.wake) = Some(wake);
    }

    /// Opens or closes the cache write.
    ///
    /// Closing it never blocks a fetch or a completion: only [`Runtime::save_cache`] is
    /// affected, so a damaged local file cannot stop the app from showing live meetings.
    pub fn set_writes_allowed(&mut self, allowed: bool) {
        self.writes_allowed = allowed;
    }

    /// Asks the coordinator for a refresh.
    ///
    /// Idle: starts a fetch. Running with different inputs: replaces the result that is
    /// still in flight. Running with the same inputs: queues one trailing refresh. No
    /// enabled account: trims the cache and schedules nothing.
    ///
    /// The published view follows on the next [`Runtime::poll`].
    pub fn request(&mut self, state: &State) {
        self.update_inputs(state, true);
    }

    /// Requests a fresh generation even when nothing about the fetch inputs changed.
    ///
    /// A successful reconnect after a lapsed sign-in keeps the same client id, the same
    /// account and the same selection, so an ordinary [`Runtime::request`] would be a no-op
    /// once a result is already held. Forgetting the recorded generation makes the next
    /// request read as a new one: the coverage line returns to Loading and the coordinator
    /// opens (or coalesces) a fetch.
    pub(super) fn request_fresh(&mut self, state: &State) {
        self.requested = None;
        // The person just signed in again, so the previous "needs authorization" evidence
        // is obsolete. It comes back only if this fetch reports it again.
        self.reconnect.clear();
        self.request(state);
    }

    /// Reject old completions even if Apply later returns to the original client.
    pub(super) fn suspend(&mut self) {
        self.coordinator.cancel();
        self.requested = None;
        self.coverage = AgendaCoverage::Unknown;
        self.fresh.clear();
    }

    /// An obsolete transport may still be saving refreshed credentials. Wait
    /// for its normal completion wake without applying the obsolete payload.
    pub(super) fn drained(&mut self) -> bool {
        self.suspend();
        while self.outstanding != 0 {
            match self.completions.try_recv() {
                Ok(_) => self.outstanding -= 1,
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {
                    self.note_worker_lost();
                    break;
                }
            }
        }
        true
    }

    /// Persist removals before a replacement reads the cache, including when
    /// the client was cleared and there will be no replacement.
    pub(super) fn retire(&mut self, state: &State) {
        self.update_inputs(state, false);
        if self.cache_dirty {
            self.save_cache();
        }
        // A rejected replacement keeps this runtime. Its next poll must
        // request a fresh generation even when the selection is identical.
        self.requested = None;
    }

    // -- owner interface for [`Combined`] ---------------------------------------------

    /// Narrows this runtime to the accounts of one client.
    ///
    /// An empty set fetches nothing. A changed set changes the generation's inputs, so the
    /// next turn replaces the result still in flight instead of committing it.
    pub(super) fn set_scope(&mut self, scope: BTreeSet<String>) {
        self.scope = Some(scope);
    }

    /// Hands publishing and the single cache write to the owning [`Combined`].
    pub(super) fn set_managed(&mut self) {
        self.managed = true;
    }

    /// One turn for a runtime whose owner publishes: fetch, commit, request. Never draws
    /// into `state` and never writes the cache.
    pub(super) fn pump(&mut self, state: &mut State) {
        if !self.stopped {
            self.request_if_inputs_changed(state);
            self.drain_completions(state, false);
            if !self.stopped {
                self.request_if_due(state);
            }
        }
        // The owner publishes every turn, so a queued republish needs no separate flag.
        self.republish = false;
    }

    /// Drops these accounts from this runtime's cache. The owner calls it for a client that
    /// was confirmed removed, so its meetings cannot leak into a later turn.
    pub(super) fn purge_accounts(&mut self, purge: &BTreeSet<String>) {
        if purge.is_empty() {
            return;
        }
        let held = purge.iter().any(|account| {
            self.enabled.contains(account)
                || self.scope.as_ref().is_some_and(|s| s.contains(account))
        });
        let keep: BTreeSet<String> = self
            .coordinator
            .cache()
            .iter()
            .map(|(account, _)| account.clone())
            .filter(|account| !purge.contains(account))
            .collect();
        self.coordinator.retain_accounts(&keep);
        self.enabled.retain(|account| !purge.contains(account));
        self.fresh.retain(|account| !purge.contains(account));
        self.reconnect.retain(|account| !purge.contains(account));
        if held {
            // A result still in flight for a purged account must not commit: cancel this
            // client's generation and let the next turn request one without the account.
            self.coordinator.cancel();
            self.requested = None;
        }
        self.cache_dirty = true;
    }

    /// The accounts this runtime may fetch, in account order.
    pub(super) fn enabled(&self) -> &BTreeSet<String> {
        &self.enabled
    }

    /// The cache this runtime holds: the shared starting copy, trimmed to its scope.
    pub(super) fn cache(&self) -> &SyncCache {
        self.coordinator.cache()
    }

    /// Where the shared cache is written. Every runtime of one session names the same file.
    pub(super) fn cache_path(&self) -> &PathBuf {
        &self.path
    }

    /// The coordinator's view at `now`, uncommitted to any state.
    pub(super) fn view(&self, now: i64) -> View {
        self.coordinator.view(now)
    }

    /// Accounts that completed a fetch in this process.
    pub(super) fn fresh(&self) -> &BTreeSet<String> {
        &self.fresh
    }

    /// The worker ended. Nothing can refresh through this runtime again.
    pub(super) fn has_stopped(&self) -> bool {
        self.stopped
    }

    /// The coordinator refused the last request.
    pub(super) fn request_refused(&self) -> bool {
        self.request_error.is_some()
    }

    /// The last cache save failed.
    pub(super) fn cache_unsaved(&self) -> bool {
        self.cache_unsaved
    }

    /// Takes the pending cache write, so one owner can write the merged document.
    pub(super) fn take_cache_dirty(&mut self) -> bool {
        std::mem::take(&mut self.cache_dirty)
    }

    /// A job is dispatched and its result has not been received yet.
    #[cfg(test)]
    pub(super) fn pending(&self) -> usize {
        self.outstanding
    }

    /// The coverage one client can claim, from what is true now.
    pub(super) fn coverage_now(&self, state: &State) -> AgendaCoverage {
        if self.enabled.is_empty() {
            AgendaCoverage::Unknown
        } else if self.stopped || self.request_error.is_some() || !self.reconnect.is_empty() {
            AgendaCoverage::Partial
        } else if self.requested.as_ref() != Some(&FetchInputs::scoped(state, self.scope.as_ref()))
        {
            // Publishing the first catalogue may select provider defaults.
            AgendaCoverage::Loading
        } else {
            self.coverage
        }
    }

    /// Waits for the next completion and applies it without drawing into the state.
    ///
    /// Test builds only: the owner's [`Combined::settle`] drives it, so no test sleeps or
    /// polls a thread.
    #[cfg(test)]
    pub(super) fn settle_quiet(&mut self, state: &mut State) -> bool {
        self.request_if_inputs_changed(state);
        let completed = match self.completions.recv_timeout(SETTLE_TIMEOUT) {
            Ok(completed) => completed,
            Err(_) => {
                self.note_worker_lost();
                return false;
            }
        };
        self.commit(completed, state, false)
    }

    fn update_inputs(&mut self, state: &State, fetch: bool) {
        self.request_error = None;
        self.republish = true;

        let prefs = state.engine.preferences(state);
        let accounts: Vec<SyncAccount> = state
            .accounts
            .iter()
            .filter(|account| {
                self.scope
                    .as_ref()
                    .is_none_or(|only| only.contains(&account.id))
            })
            .map(|account| SyncAccount {
                id: account.id.clone(),
                display_name: account.display_name.clone(),
            })
            .collect();
        let enabled: BTreeSet<String> = state
            .accounts
            .iter()
            .filter(|account| account.enabled)
            .filter(|account| {
                self.scope
                    .as_ref()
                    .is_none_or(|only| only.contains(&account.id))
            })
            .map(|account| account.id.clone())
            .collect();

        // A removed or paused account keeps no freshness: the coordinator trims the
        // cache, and the trim is written on the next poll.
        let trimmed = enabled != self.enabled;
        self.enabled = enabled.clone();
        self.reconnect.retain(|id| enabled.contains(id));
        self.fresh.retain(|id| enabled.contains(id));
        let inputs = FetchInputs::scoped(state, self.scope.as_ref());
        if self.requested.as_ref() != Some(&inputs) {
            self.coverage = AgendaCoverage::Loading;
        }
        self.requested = Some(inputs);

        let now = state.now.timestamp();
        match self.coordinator.request(&accounts, &prefs, now) {
            Ok(Some(job)) if fetch && !enabled.is_empty() => self.dispatch(job),
            // Nothing to fetch. The request above already trimmed the cache; cancel the
            // empty generation so no deadline is armed.
            Ok(Some(job)) => {
                drop(job);
                self.coordinator.cancel();
            }
            Ok(None) => {
                if enabled.is_empty() {
                    self.coordinator.cancel();
                }
            }
            Err(failure) => {
                self.request_error = Some(failure);
                if enabled.is_empty() {
                    self.coordinator.cancel();
                }
            }
        }
        self.cache_dirty |= trimmed;
    }

    /// One turn: publish the cache, commit a completed fetch, schedule the next one.
    ///
    /// Returns true when something a view paints changed.
    pub fn poll(&mut self, state: &mut State) -> bool {
        let mut repaint = retain_diagnostics(state, &BTreeSet::new());

        if !self.stopped {
            self.request_if_inputs_changed(state);
            repaint |= self.drain_completions(state, true);
            if !self.stopped {
                self.request_if_due(state);
            }
        }

        if std::mem::take(&mut self.republish) {
            repaint |= self.publish_cached(state);
        }
        if std::mem::take(&mut self.cache_dirty) {
            self.save_cache();
        }
        repaint |= self.publish_status(state);
        repaint
    }

    /// When the next refresh is due, in Unix seconds.
    ///
    /// `None` until a request arms a deadline, and after a cancel (no accounts). The
    /// host arms its timer from this and also gets [`Runtime::set_completion_wake`] for
    /// a fetch that lands earlier.
    pub fn next_refresh_at(&self) -> Option<i64> {
        self.coordinator.next_refresh_at()
    }

    pub(super) fn needs_reconnect(&self) -> bool {
        !self.reconnect.is_empty()
    }

    /// The calendars the provider marks visible in the last catalogue.
    ///
    /// Each entry is the engine-scoped `<account>::<calendar>` id, the same value
    /// [`crate::state::State::calendar_scope`] returns for a [`Calendar`]. The same provider
    /// id in two accounts is therefore two entries, and [`Calendar::id`] alone cannot match
    /// one: pair the raw id with its account.
    ///
    /// The bootstrap for a first connection: fetch the catalogue, select these through
    /// the normal calendar actions, then request again to fetch their events.
    pub fn provider_defaults(&self, now: i64) -> BTreeSet<String> {
        self.coordinator.view(now).provider_defaults()
    }

    /// True when a fetch that landed in this process could not cover a selected calendar.
    ///
    /// The runtime consumes this to explain a calendar that is still selected but that the
    /// provider stopped returning: the catalogue succeeded, so no failure is reported, and
    /// the calendar's meetings quietly leave the view. It is deliberately narrow:
    ///
    /// * Only accounts that fetched successfully in this process count. Before the first
    ///   completion the runtime reads the cache alone, and a failed fetch already reads as
    ///   [`REFRESH_FAILED`]; neither is a coverage gap.
    /// * Only an applied generation counts. A change within the same second as a
    ///   prior completion must wait for its own fetch.
    /// * A selection that is explicitly empty is complete, so an all-off selection never
    ///   reports a gap. The engine derives that, and this method adds no rule of its own.
    pub(super) fn incomplete_coverage(&self, now: i64) -> bool {
        if self.coverage != AgendaCoverage::Partial {
            return false;
        }
        self.coordinator
            .view(now)
            .accounts
            .iter()
            .any(|(id, status)| {
                self.fresh.contains(id) && status.failure.is_none() && !status.coverage_complete
            })
    }

    /// Waits for the next completion and applies it. Test builds only.
    ///
    /// This is an event wait, not a sleep or a poll: the worker sends exactly one result
    /// per job, so a test that requested one job settles deterministically. Returns
    /// whether anything changed; a timeout fails the caller's assertion rather than
    /// hanging.
    #[cfg(test)]
    pub fn settle(&mut self, state: &mut State) -> bool {
        self.request_if_inputs_changed(state);
        let completed = match self.completions.recv_timeout(SETTLE_TIMEOUT) {
            Ok(completed) => completed,
            Err(_) => {
                self.note_worker_lost();
                let _ = self.publish_status(state);
                return false;
            }
        };
        let mut repaint = self.commit(completed, state, true);
        if std::mem::take(&mut self.republish) {
            repaint |= self.publish_cached(state);
        }
        if std::mem::take(&mut self.cache_dirty) {
            self.save_cache();
        }
        repaint |= self.publish_status(state);
        repaint
    }

    // -- internals ------------------------------------------------------------------

    fn dispatch(&mut self, job: Job) {
        if self.jobs.send(job).is_err() {
            self.note_worker_lost();
        } else {
            self.outstanding += 1;
        }
    }

    fn note_worker_lost(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        // No transport is left, so no generation can finish. Leaving the coordinator
        // Running would keep a deadline armed for a fetch that cannot happen.
        self.coordinator.cancel();
    }

    /// Requests when the state's fetch inputs differ from the last request's.
    fn request_if_inputs_changed(&mut self, state: &State) {
        if self.requested.as_ref() != Some(&FetchInputs::scoped(state, self.scope.as_ref())) {
            self.request(state);
        }
    }

    /// Requests when the armed deadline has passed.
    fn request_if_due(&mut self, state: &State) {
        let now = state.now.timestamp();
        if self
            .coordinator
            .next_refresh_at()
            .is_some_and(|due| due <= now)
        {
            self.request(state);
        }
    }

    /// Applies every completion that is already queued.
    fn drain_completions(&mut self, state: &mut State, publish: bool) -> bool {
        let mut repaint = false;
        loop {
            match self.completions.try_recv() {
                Ok(completed) => repaint |= self.commit(completed, state, publish),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.note_worker_lost();
                    break;
                }
            }
        }
        repaint
    }

    /// Commits one generation, drawing into the state and saving the cache only when this
    /// runtime is its own publisher.
    ///
    /// A [`Combined`] passes `false`: it publishes one merged agenda and writes one merged
    /// cache, so a single client can never trim another client's data.
    fn commit(
        &mut self,
        (completed, reconnect): (Completed, Vec<String>),
        state: &mut State,
        publish: bool,
    ) -> bool {
        self.outstanding -= 1;
        let now = state.now.timestamp();
        let completion = self.coordinator.finish(completed, now);
        let mut repaint = false;

        // The provider's answer after this job is the freshest evidence there is, whether or
        // not the payload still applies: a superseded generation still signed in again, and a
        // stale "needs authorization" list must not outlive it.
        self.reconnect = reconnect
            .into_iter()
            .filter(|id| self.enabled.contains(id))
            .collect();

        if matches!(completion.disposition, Disposition::Applied) {
            let view = self.coordinator.view(now);
            // An account refreshed in this process, and without a failure since, is
            // live data. Everything else comes from the cache.
            for (id, status) in &view.accounts {
                if status.failure.is_none() && status.fetched_at == Some(now) {
                    self.fresh.insert(id.clone());
                }
            }
            self.view_status = refresh_status(&view);
            self.coverage = if self.enabled.iter().all(|id| {
                view.accounts.get(id).is_some_and(|status| {
                    status.failure.is_none()
                        && status.fetched_at == Some(now)
                        && status.coverage_complete
                })
            }) {
                AgendaCoverage::Complete
            } else {
                AgendaCoverage::Partial
            };
            if publish {
                repaint |= record_diagnostics(state, &view, |_| self.coordinator.next_refresh_at());
                repaint |= publish_view(state, &view, &self.fresh);
            }
        }

        if let Some(failure) = completion.scheduling_error {
            self.request_error = Some(failure);
        }
        // The coordinator's trailing job runs only after the new view is published.
        if let Some(job) = completion.next {
            self.dispatch(job);
        }
        if matches!(completion.disposition, Disposition::Applied) {
            if publish {
                self.save_cache();
            } else {
                self.cache_dirty = true;
            }
        }
        repaint
    }

    /// Publishes the coordinator's current view without a new fetch.
    fn publish_cached(&mut self, state: &mut State) -> bool {
        let now = state.now.timestamp();
        let view = self.coordinator.view(now);
        self.view_status = refresh_status(&view);
        let mut repaint = record_diagnostics(state, &view, |_| self.coordinator.next_refresh_at());
        repaint |= publish_view(state, &view, &self.fresh);
        repaint
    }

    fn save_cache(&mut self) {
        // The only write this runtime performs. A closed gate leaves the file untouched and
        // reports no new failure, so the status line stays about the read that already failed.
        if !self.writes_allowed {
            return;
        }
        // A [`Combined`] owns the single merged write; this runtime's copy is a read model.
        if self.managed {
            return;
        }
        self.cache_unsaved = self.coordinator.save(&self.path).is_err();
    }

    fn status(&self) -> Option<String> {
        if self.stopped {
            Some(REFRESH_STOPPED.to_string())
        } else if self.request_error.is_some() {
            Some(REFRESH_UNAVAILABLE.to_string())
        } else if self.cache_unsaved {
            Some(CACHE_UNSAVED.to_string())
        } else if !self.reconnect.is_empty() {
            Some("Google Calendar needs authorization. Reconnect in Settings.".into())
        } else {
            self.view_status.clone()
        }
    }

    fn publish_status(&mut self, state: &mut State) -> bool {
        let coverage = self.coverage_now(state);
        // All enabled accounts must cover the interval. Use the actual request
        // bounds saved by the coordinator, never the later completion time.
        let window = self
            .enabled
            .iter()
            .filter_map(|id| {
                self.coordinator
                    .cache()
                    .get(id)
                    .map(|snapshot| snapshot.window)
            })
            .reduce(|a, b| shield_engine::sync::Window {
                start: a.start.max(b.start),
                end: a.end.min(b.end),
            });
        let fetched_at = self
            .enabled
            .iter()
            .filter_map(|id| {
                self.coordinator
                    .cache()
                    .get(id)
                    .map(|snapshot| snapshot.fetched_at)
            })
            .min();
        let changed = state.warnings.agenda_coverage != coverage
            || state.warnings.fetch_window != window
            || state.warnings.fetched_at != fetched_at;
        state.warnings.fetched_at = fetched_at;
        state.warnings.fetch_window = window;
        state.warnings.agenda_coverage = coverage;
        let next = self.status();
        if state.warnings.status.is_some() && state.warnings.status != self.published_status {
            // A sign-in or removal failure takes precedence over background refresh.
            return changed;
        }
        self.published_status.clone_from(&next);
        if state.warnings.status == next {
            return changed;
        }
        state.warnings.status = next;
        true
    }
}

// ---------------------------------------------------------------------------------------------
// Many clients, one agenda
// ---------------------------------------------------------------------------------------------

/// Concurrent per-client runtimes behind one agenda, one status line and one cache write.
///
/// # Contract for the production worker
///
/// Each client runtime starts with the same cache snapshot and file path.
///
/// * Every runtime fetches only the accounts bound to its own client. An account is routed
///   by `State::account_client_id`; an account bound to no client is never fetched and is
///   published from the cache instead, so a failed, unready or conflicting client keeps its
///   saved meetings visible.
/// * One writer owns `event-cache.json`. A runtime is [`Runtime::set_managed`] here, so its
///   own save is refused; this type merges the starting cache with every live client's
///   snapshots and writes that once. A removed client's accounts are dropped from every
///   copy, so its meetings cannot come back.
/// * Removing a client needs [`Combined::drained`] first: an obsolete transport may still be
///   settling a credential write, and its payload must never publish.
/// * Each client has its own provider, transport, generation, deadline and cancellation. A
///   held or failed client cannot discard another client's fresh result.
pub(super) struct Combined {
    /// One runtime per desktop client, in client id order.
    clients: BTreeMap<String, Client>,
    /// The cache every runtime started from, minus accounts that were removed.
    ///
    /// Captured from the first inserted runtime: every runtime is constructed over the full
    /// shared cache, so one copy is the whole starting document.
    preserved: Option<SyncCache>,
    /// Where the merged cache is written, remembered even after the last client leaves.
    path: Option<PathBuf>,
    wake: Option<Wake>,
    writes_allowed: bool,
    /// The merged cache must be written on the next turn.
    dirty: bool,
    /// The last merged write failed.
    cache_unsaved: bool,
    /// The status line this owner last published.
    published_status: Option<String>,
    /// Events of accounts that no live client may fetch, or whose runtime holds no rows.
    cache_only: CacheOnly,
    /// Accounts the person confirmed removed. Their rows stay out of every write and out
    /// of the agenda, so a completion that was already in flight cannot put them back.
    retired: BTreeSet<String>,
    /// The account ids the last routing saw, so a re-added account is told apart from one
    /// that is still listed while its removal is being confirmed.
    seen: BTreeSet<String>,
}

struct Client {
    runtime: Runtime,
    /// Only the retirement check may consume completions until the old worker is idle.
    draining: bool,
    /// The accounts routed to this client at the last turn.
    scope: BTreeSet<String>,
    /// Every account ever routed to this client, so a removal can still find its rows
    /// after a binding was deleted before the client itself was removed.
    known: BTreeSet<String>,
}

/// The cached view of accounts without a live client.
#[derive(Default)]
struct CacheOnly {
    accounts: Vec<SyncAccount>,
    coordinator: Option<Coordinator>,
}

/// One turn's published input: the union of every live and cached view.
struct Merged {
    view: View,
    events: Vec<Event>,
}

impl Combined {
    pub(super) fn new() -> Self {
        Self {
            clients: BTreeMap::new(),
            preserved: None,
            path: None,
            wake: None,
            // Closed until the first poll reports the session's real gate: a removal that
            // runs before that turn must never write over a file the app could not read.
            writes_allowed: false,
            dirty: false,
            cache_unsaved: false,
            published_status: None,
            cache_only: CacheOnly::default(),
            retired: BTreeSet::new(),
            seen: BTreeSet::new(),
        }
    }

    /// Adds or replaces one client's runtime.
    ///
    /// The caller drains a replaced runtime first. `runtime` must be constructed over the
    /// full shared cache and the shared cache path; the first insertion is what this owner
    /// keeps as the starting document for accounts no client currently owns.
    pub(super) fn insert(&mut self, client: String, mut runtime: Runtime) {
        runtime.set_managed();
        if let Some(wake) = &self.wake {
            runtime.set_completion_wake(wake.clone());
        }
        if self.preserved.is_none() {
            self.preserved = Some(runtime.cache().clone());
        }
        if self.path.is_none() {
            self.path = Some(runtime.cache_path().clone());
        }
        // A new runtime is a new generation: the cached view must be rebuilt from scratch.
        self.cache_only.coordinator = None;
        self.clients.insert(
            client,
            Client {
                runtime,
                draining: false,
                scope: BTreeSet::new(),
                known: BTreeSet::new(),
            },
        );
    }

    /// Registers the host wake on every runtime, including ones inserted later.
    pub(super) fn set_wake(&mut self, wake: Wake) {
        self.wake = Some(wake.clone());
        for entry in self.clients.values_mut() {
            entry.runtime.set_completion_wake(wake.clone());
        }
    }

    /// True when no client has a runtime: the app is not refreshing anything.
    pub(super) fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    /// Waits for one client's in-flight results to settle without applying them.
    ///
    /// False means a completion is still on its way; the host wakes again and retries.
    /// Call it before [`Combined::remove`], so a retired transport's credential write has
    /// finished and its payload can no longer commit.
    pub(super) fn drained(&mut self, client: &str) -> bool {
        match self.clients.get_mut(client) {
            Some(entry) => {
                entry.draining = !entry.runtime.drained();
                !entry.draining
            }
            None => true,
        }
    }

    /// Drops one client and everything it alone owned.
    ///
    /// Its accounts leave the merged cache and every remaining runtime's copy, so no later
    /// turn can publish a meeting from a client that no longer exists. This is deletion:
    /// [`Combined::detach`] is the same-id reconfiguration that keeps the rows.
    ///
    /// The purge covers every account ever routed here, because the person confirms the
    /// account removals first and only then the client: by that point the bindings are gone
    /// and the current scope is empty. An account another client still routes stays.
    pub(super) fn remove(&mut self, client: &str) {
        let Some(entry) = self.clients.remove(client) else {
            return;
        };
        let still_routed: BTreeSet<String> = self
            .clients
            .values()
            .flat_map(|other| other.known.union(&other.scope).cloned())
            .collect();
        let purge: BTreeSet<String> = entry
            .known
            .union(&entry.scope)
            .filter(|account| !still_routed.contains(*account))
            .cloned()
            .collect();
        drop(entry.runtime);
        self.purge(&purge);
    }

    /// Drops one account's cached rows: the confirmed account-removal path.
    ///
    /// Exactly this account leaves the merged cache and every runtime's copy. Other
    /// accounts, including the same client's, keep their data.
    pub(super) fn remove_account(&mut self, account: &str) {
        let purge: BTreeSet<String> = [account.to_string()].into_iter().collect();
        self.purge(&purge);
    }

    /// Removes these accounts from the durable copy and from every runtime's copy.
    fn purge(&mut self, purge: &BTreeSet<String>) {
        if !purge.is_empty() {
            self.retired.extend(purge.iter().cloned());
            if let Some(preserved) = &mut self.preserved {
                let keep: BTreeSet<String> = preserved
                    .iter()
                    .map(|(account, _)| account.clone())
                    .filter(|account| !purge.contains(account))
                    .collect();
                preserved.retain_accounts(&keep);
            }
            for other in self.clients.values_mut() {
                other.runtime.purge_accounts(purge);
            }
            self.dirty = true;
        }
        self.cache_only.coordinator = None;
        // The write is due now, not when some later turn happens to mark the cache dirty:
        // a confirmed removal must reach the file on this turn, within the gate.
        self.save_if_due();
    }

    /// Drops one client's runtime and keeps everything it saved.
    ///
    /// This is the same-id reconfiguration path: the old provider is obsolete (a new secret,
    /// a new namespace) but the client, its accounts and their meetings are not removed. The
    /// runtime's latest snapshots move into the merged document before it leaves, so a later
    /// inventory failure, a sibling refresh or a relaunch still shows its saved meetings.
    /// [`Combined::drained`] first: a pending result must not be dropped half-applied.
    pub(super) fn detach(&mut self, client: &str) {
        let Some(entry) = self.clients.remove(client) else {
            return;
        };
        let Client {
            runtime,
            scope,
            known,
            ..
        } = entry;
        if let Some(preserved) = &mut self.preserved {
            for (account, snapshot) in runtime.cache().iter() {
                if known.contains(account) || scope.contains(account) {
                    preserved.insert(account.clone(), snapshot.clone());
                }
            }
        }
        if self.path.is_none() {
            self.path = Some(runtime.cache_path().clone());
        }
        drop(runtime);
        self.cache_only.coordinator = None;
        self.dirty = true;
        self.save_if_due();
    }

    /// Asks every client for a refresh with the bindings that are true now.
    pub(super) fn request(&mut self, state: &State) {
        self.route(state);
        for entry in self.clients.values_mut().filter(|entry| !entry.draining) {
            entry.runtime.request(state);
        }
    }

    /// Forces one client's fresh fetch without touching a peer.
    ///
    /// Called after a successful reconnect: the client id, the account and the selection are
    /// unchanged, so only a request that ignores the recorded generation fetches again. A
    /// client that is not attached is a no-op; the caller re-inserts it first.
    pub(super) fn request_client(&mut self, client: &str, state: &State) {
        let scope = scope_for(state, client);
        let Some(entry) = self.clients.get_mut(client).filter(|entry| !entry.draining) else {
            return;
        };
        entry.runtime.set_scope(scope.clone());
        entry.known.extend(scope.iter().cloned());
        entry.scope = scope;
        entry.runtime.request_fresh(state);
        self.cache_only.coordinator = None;
    }

    /// One turn: fetch, route, publish one agenda, write one cache.
    pub(super) fn poll(&mut self, state: &mut State, writes_allowed: bool) -> bool {
        self.writes_allowed = writes_allowed;
        self.route(state);
        let mut repaint = retain_diagnostics(state, &self.retired);
        for entry in self.clients.values_mut().filter(|entry| !entry.draining) {
            entry.runtime.pump(state);
            if entry.runtime.take_cache_dirty() {
                self.dirty = true;
            }
        }
        let merged = self.merged(state);
        repaint |= self.publish_merged(state, &merged);
        self.save_if_due();
        repaint |= self.publish_warnings(state, &merged);
        repaint
    }

    /// When the earliest client is due, in Unix seconds.
    pub(super) fn next_refresh_at(&self) -> Option<i64> {
        self.clients
            .values()
            .filter(|entry| !entry.draining)
            .filter_map(|entry| entry.runtime.next_refresh_at())
            .min()
    }

    /// True when any client needs the person to sign in again.
    pub(super) fn needs_reconnect(&self) -> bool {
        self.clients
            .values()
            .any(|entry| entry.runtime.needs_reconnect())
    }

    /// True when a client fetched in this process but could not cover a selected calendar.
    pub(super) fn incomplete_coverage(&self, now: i64) -> bool {
        self.clients
            .values()
            .any(|entry| entry.runtime.incomplete_coverage(now))
    }

    /// Waits for every dispatched result and applies it. Test builds only.
    ///
    /// The caller is the test store: it can be read, so the merged write is open.
    #[cfg(test)]
    pub(super) fn settle(&mut self, state: &mut State) -> bool {
        self.writes_allowed = true;
        self.route(state);
        let mut repaint = retain_diagnostics(state, &self.retired);
        loop {
            let mut waited = false;
            for entry in self.clients.values_mut() {
                if entry.runtime.pending() > 0 {
                    entry.runtime.settle_quiet(state);
                    waited = true;
                }
            }
            if !waited {
                break;
            }
        }
        for entry in self.clients.values_mut() {
            if entry.runtime.take_cache_dirty() {
                self.dirty = true;
            }
        }
        let merged = self.merged(state);
        repaint |= self.publish_merged(state, &merged);
        self.save_if_due();
        repaint |= self.publish_warnings(state, &merged);
        repaint
    }

    // -- internals ------------------------------------------------------------------

    /// Binds every runtime to the accounts its client owns.
    ///
    /// Nothing is dropped here. A missing account is not proof that the person removed it:
    /// an inventory read can fail for a turn, and a client can be detached for a same-id
    /// reconfiguration. Only [`Combined::remove`] deletes cached data.
    fn route(&mut self, state: &State) {
        // An account that appears again after being absent is new work, not a retired row.
        // One that is merely still listed while its removal is confirmed stays retired.
        let present: BTreeSet<String> = state
            .accounts
            .iter()
            .map(|account| account.id.clone())
            .collect();
        for account in present.difference(&self.seen) {
            self.retired.remove(account);
        }
        self.seen = present;

        for (client, entry) in &mut self.clients {
            let scope = scope_for(state, client);
            entry.runtime.set_scope(scope.clone());
            // A binding this client never held before is fresh ownership: the row may come
            // back. The account that is being retired for this same client is already in
            // `known`, so a removal confirmation cannot be undone by the next routing.
            for account in &scope {
                if !entry.known.contains(account) {
                    self.retired.remove(account);
                }
            }
            entry.known.extend(scope.iter().cloned());
            entry.scope = scope;
        }
    }

    /// True when a live client's own cache holds rows for this account.
    ///
    /// A routed account with no rows (its runtime was trimmed by an inventory hiccup, or it
    /// was replaced and has not fetched yet) falls back to the merged cache instead, so its
    /// saved meetings stay on screen.
    fn covered(&self, account: &str) -> bool {
        self.clients.values().any(|entry| {
            entry.scope.contains(account) && entry.runtime.cache().get(account).is_some()
        })
    }

    /// The cached view of enabled accounts that no live runtime can publish from its own copy.
    fn sync_cache_only(&mut self, state: &State, now: i64) {
        let accounts: Vec<SyncAccount> = state
            .accounts
            .iter()
            .filter(|account| {
                account.enabled && !self.retired.contains(&account.id) && !self.covered(&account.id)
            })
            .map(|account| SyncAccount {
                id: account.id.clone(),
                display_name: account.display_name.clone(),
            })
            .collect();
        let ids: Vec<&String> = accounts.iter().map(|account| &account.id).collect();
        let current: Vec<&String> = self
            .cache_only
            .accounts
            .iter()
            .map(|account| &account.id)
            .collect();
        let rebuild = self.cache_only.coordinator.is_none() || ids != current;

        if rebuild {
            let preserved = self.preserved.clone();
            self.cache_only = CacheOnly {
                accounts,
                coordinator: None,
            };
            if let Some(preserved) = preserved
                && !self.cache_only.accounts.is_empty()
            {
                // A private copy: request() trims it to the accounts it restores, and the
                // job it returns is thrown away — these accounts have no transport.
                let mut coordinator = Coordinator::new(preserved);
                let prefs = state.engine.preferences(state);
                if let Ok(Some(job)) = coordinator.request(&self.cache_only.accounts, &prefs, now) {
                    drop(job);
                }
                self.cache_only.coordinator = Some(coordinator);
            }
            return;
        }

        // Selection and visibility belong to the person and change without a re-routing.
        if let Some(coordinator) = &mut self.cache_only.coordinator {
            let prefs = state.engine.preferences(state);
            if let Ok(Some(job)) = coordinator.request(&self.cache_only.accounts, &prefs, now) {
                drop(job);
            }
        }
    }

    /// The union of every live view and the cached-only accounts.
    fn merged(&mut self, state: &State) -> Merged {
        let now = state.now.timestamp();
        self.sync_cache_only(state, now);

        let mut view = View::default();
        let mut events = Vec::new();
        for entry in self.clients.values() {
            let scoped = entry.runtime.view(now);
            let fresh = entry.runtime.fresh();
            for event in &scoped.events {
                if self.retired.contains(&event.account) {
                    // A confirmed removal outranks a generation that was already running.
                    continue;
                }
                // "From cache" is per account: a failed or never-fetched client's meetings
                // are saved copies, while a fresh client's are live.
                let from_cache = scoped.accounts.get(&event.account).is_none_or(|status| {
                    status.failure.is_some() || !fresh.contains(&event.account)
                });
                events.push(view_event(event, from_cache));
            }
            view.calendars.extend(scoped.calendars);
            view.accounts.extend(
                scoped
                    .accounts
                    .into_iter()
                    .filter(|(account, _)| !self.retired.contains(account)),
            );
            view.persistence_failed |= scoped.persistence_failed;
        }
        if let Some(coordinator) = &self.cache_only.coordinator {
            let cached = coordinator.view(now);
            for event in &cached.events {
                events.push(view_event(event, true));
            }
            view.calendars.extend(cached.calendars);
            // A live account's own status wins: its failure must still be reported even
            // when its saved meetings come from the merged cache.
            for (account, status) in cached.accounts {
                view.accounts.entry(account).or_insert(status);
            }
            view.persistence_failed |= cached.persistence_failed;
        }
        Merged { view, events }
    }

    fn publish_merged(&mut self, state: &mut State, merged: &Merged) -> bool {
        // The global minimum wakes the host. Only the owning client can promise a retry.
        let mut changed = record_diagnostics(state, &merged.view, |id| {
            self.clients
                .values()
                .find(|entry| !entry.draining && entry.scope.contains(id))
                .and_then(|entry| entry.runtime.next_refresh_at())
        });
        changed |= publish_agenda(state, &merged.view, merged.events.clone());
        changed
    }

    fn publish_warnings(&mut self, state: &mut State, merged: &Merged) -> bool {
        let coverage = self.merged_coverage(state);
        let (window, fetched_at) = self.bounds();
        let changed = state.warnings.agenda_coverage != coverage
            || state.warnings.fetch_window != window
            || state.warnings.fetched_at != fetched_at;
        state.warnings.fetched_at = fetched_at;
        state.warnings.fetch_window = window;
        state.warnings.agenda_coverage = coverage;

        let next = self.status(merged);
        if state.warnings.status.is_some() && state.warnings.status != self.published_status {
            // A sign-in or removal failure takes precedence over background refresh.
            return changed;
        }
        self.published_status.clone_from(&next);
        if state.warnings.status == next {
            return changed;
        }
        state.warnings.status = next;
        true
    }

    /// The weakest coverage any client can claim, so one gap is never hidden.
    fn merged_coverage(&self, state: &State) -> AgendaCoverage {
        let mut coverage: Option<AgendaCoverage> = None;
        for entry in self.clients.values() {
            let scoped = entry.runtime.coverage_now(state);
            if scoped == AgendaCoverage::Unknown {
                continue;
            }
            coverage = Some(match coverage {
                None => scoped,
                Some(current) => lower_coverage(current, scoped),
            });
        }
        if self.cache_only.coordinator.is_some() {
            coverage = Some(match coverage {
                None => AgendaCoverage::Partial,
                Some(current) => lower_coverage(current, AgendaCoverage::Partial),
            });
        }
        coverage.unwrap_or(AgendaCoverage::Unknown)
    }

    /// The interval every account with data covers, and the oldest fetch in it.
    fn bounds(&self) -> (Option<Window>, Option<i64>) {
        let mut window: Option<Window> = None;
        let mut fetched_at: Option<i64> = None;
        for entry in self.clients.values() {
            for id in entry.runtime.enabled() {
                if self.retired.contains(id) {
                    continue;
                }
                if let Some(snapshot) = entry.runtime.cache().get(id) {
                    extend_bounds(&mut window, &mut fetched_at, snapshot);
                }
            }
        }
        if let Some(coordinator) = &self.cache_only.coordinator {
            for (_, snapshot) in coordinator.cache().iter() {
                extend_bounds(&mut window, &mut fetched_at, snapshot);
            }
        }
        (window, fetched_at)
    }

    fn status(&self, merged: &Merged) -> Option<String> {
        if self
            .clients
            .values()
            .any(|entry| entry.runtime.has_stopped())
        {
            return Some(REFRESH_STOPPED.to_string());
        }
        if self
            .clients
            .values()
            .any(|entry| entry.runtime.request_refused())
        {
            return Some(REFRESH_UNAVAILABLE.to_string());
        }
        if self.cache_unsaved
            || self
                .clients
                .values()
                .any(|entry| entry.runtime.cache_unsaved())
        {
            return Some(CACHE_UNSAVED.to_string());
        }
        if self.needs_reconnect() {
            return Some("Google Calendar needs authorization. Reconnect in Settings.".into());
        }
        refresh_status(&merged.view)
    }

    /// Writes the one merged cache: the starting document plus every live client's scope.
    /// The merged document: the durable rows plus every live client's own scope.
    fn merged_cache(&self) -> SyncCache {
        let mut merged = self.preserved.clone().unwrap_or_default();
        for entry in self.clients.values() {
            for (account, snapshot) in entry.runtime.cache().iter() {
                if entry.scope.contains(account) && !self.retired.contains(account) {
                    merged.insert(account.clone(), snapshot.clone());
                }
            }
        }
        merged
    }

    /// Folds the live rows into the durable copy and writes it, within the one write gate.
    ///
    /// The in-memory copy is refreshed even while the gate is closed: it is what republishes
    /// saved meetings when a runtime is detached or trimmed. Only the file write waits.
    fn save_if_due(&mut self) {
        if !self.dirty {
            return;
        }
        let merged = self.merged_cache();
        self.preserved = Some(merged.clone());
        if !self.writes_allowed {
            return;
        }
        self.dirty = false;
        let Some(path) = self.path.clone() else {
            return;
        };
        self.cache_unsaved = merged.save(&path).is_err();
    }
}

/// The accounts a client may fetch: exactly those the state binds to that client id.
fn scope_for(state: &State, client: &str) -> BTreeSet<String> {
    state
        .accounts
        .iter()
        .filter(|account| state.account_client_id(&account.id) == Some(client))
        .map(|account| account.id.clone())
        .collect()
}

/// Records one published view's per-account refresh state into the diagnostics the person sees.
///
/// `fetched_at` is the account's own last successful completion, read from the cache, so a
/// failed attempt passes the older time it could not replace. `deadline` is the next attempt
/// the coordinator has armed, recorded only for an account that failed. Only a published
/// generation reaches this call: a superseded result writes nothing.
fn record_diagnostics(
    state: &mut State,
    view: &View,
    deadline: impl Fn(&str) -> Option<i64>,
) -> bool {
    let mut changed = false;
    for (id, status) in &view.accounts {
        changed |= state.diagnostics.record(
            id,
            status.fetched_at,
            status.failure,
            status.failure_count,
            status.failure.and_then(|_| deadline(id)),
        );
    }
    changed
}

/// Drops the diagnostics of accounts this turn cannot fetch.
///
/// A removed, retired or paused account keeps no row: it would describe a fetch that can no
/// longer happen, and a paused account must not look like a retrying one. A live account's row
/// is read back from its cache when the inventory returns, so the drop costs nothing.
fn retain_diagnostics(state: &mut State, retired: &BTreeSet<String>) -> bool {
    if retired.is_empty() {
        return state.diagnostics.retain_accounts(&state.accounts);
    }
    let live: Vec<Account> = state
        .accounts
        .iter()
        .filter(|account| !retired.contains(&account.id))
        .cloned()
        .collect();
    state.diagnostics.retain_accounts(&live)
}

/// The weaker of two coverage claims.
fn lower_coverage(left: AgendaCoverage, right: AgendaCoverage) -> AgendaCoverage {
    fn rank(coverage: AgendaCoverage) -> u8 {
        match coverage {
            AgendaCoverage::Unknown => 0,
            AgendaCoverage::Loading => 1,
            AgendaCoverage::Partial => 2,
            AgendaCoverage::Complete => 3,
        }
    }
    if rank(left) <= rank(right) {
        left
    } else {
        right
    }
}

/// Intersects one snapshot's window and fetch time into the merged bounds.
fn extend_bounds(window: &mut Option<Window>, fetched_at: &mut Option<i64>, snapshot: &Snapshot) {
    *window = Some(match *window {
        None => snapshot.window,
        Some(current) => Window {
            start: current.start.max(snapshot.window.start),
            end: current.end.min(snapshot.window.end),
        },
    });
    *fetched_at = Some(fetched_at.map_or(snapshot.fetched_at, |current| {
        current.min(snapshot.fetched_at)
    }));
}

/// Writes the view into the state: calendars, events, then the engine's derived lists.
fn publish_view(state: &mut State, view: &View, fresh: &BTreeSet<String>) -> bool {
    let events =
        view.events
            .iter()
            .map(|event| {
                let from_cache = view.accounts.get(&event.account).is_none_or(|status| {
                    status.failure.is_some() || !fresh.contains(&event.account)
                });
                view_event(event, from_cache)
            })
            .collect();
    publish_agenda(state, view, events)
}

/// Publishes one agenda's calendars and events, then re-derives the engine's lists.
fn publish_agenda(state: &mut State, view: &View, events: Vec<Event>) -> bool {
    let calendars_changed = publish_calendars(state, view);
    if calendars_changed {
        state.effects.push(crate::state::Effect::SaveSettings);
    }
    let events_changed = replace_events(state, events);
    if calendars_changed || events_changed {
        state.refresh();
        true
    } else {
        false
    }
}

/// Refreshes provider metadata and appends calendars that are new to this state.
///
/// Selection, alert switches, lead overrides and filters belong to the person and are
/// never rewritten from a fetch. A calendar the provider no longer reports is left in
/// place: only account removal may drop a calendar, so a failed or partial catalogue can
/// never erase a choice.
fn publish_calendars(state: &mut State, view: &View) -> bool {
    let mut calendars = state.calendars.clone();
    let mut changed = false;

    for summary in &view.calendars {
        if let Some(existing) = calendars.iter_mut().find(|calendar| {
            calendar.account_id == summary.account && calendar.id == summary.source_calendar_id
        }) {
            let access = access(summary);
            if existing.display_name != summary.display_name
                || existing.primary != summary.is_primary
                || existing.color != summary.color_hex
                || existing.access != access
            {
                existing.display_name = summary.display_name.clone();
                existing.primary = summary.is_primary;
                existing.color = summary.color_hex.clone();
                existing.access = access;
                changed = true;
            }
            continue;
        }

        // A calendar for an account this state does not hold is stale output.
        if !state
            .accounts
            .iter()
            .any(|account| account.id == summary.account && account.enabled)
        {
            continue;
        }

        // Consult the pre-publication catalogue for the entire batch. A choice
        // to deselect every calendar still counts as a configured account.
        let selected = summary.is_selected
            && !state
                .calendars
                .iter()
                .any(|calendar| calendar.account_id == summary.account);
        calendars.push(Calendar {
            id: summary.source_calendar_id.clone(),
            account_id: summary.account.clone(),
            display_name: summary.display_name.clone(),
            primary: summary.is_primary,
            selected,
            alert_enabled: selected,
            lead_override: None,
            color: summary.color_hex.clone(),
            access: access(summary),
            options: CalendarOptions::default(),
        });
        changed = true;
    }

    if changed {
        state.calendars = calendars;
    }
    changed
}

/// Replaces the published events with an already converted agenda.
///
/// A [`Combined`] converts each client's view separately, because "from cache" is a
/// per-account fact that one merged view cannot express.
fn replace_events(state: &mut State, events: Vec<Event>) -> bool {
    // The same order the agenda and the cache restore use: start, title, id.
    let mut events = events;
    events.sort_by(|first, second| {
        first
            .start
            .cmp(&second.start)
            .then_with(|| first.title.to_lowercase().cmp(&second.title.to_lowercase()))
            .then_with(|| first.id.cmp(&second.id))
    });

    if state.events == events {
        return false;
    }
    state.events = events;
    true
}

/// One engine occurrence as a view event, with its source identity intact.
///
/// This is the single conversion from a live or cached [`NormalizedEvent`] to the view
/// event. Storage calls this same function on restart. Preserve `ical_uid`,
/// `original_start` and `recurring_event_id`: the scheduler keys an occurrence by them,
/// so dropping one would re-key a recurring instance and let a dismissed meeting alert
/// again.
pub(crate) fn view_event(event: &NormalizedEvent, from_cache: bool) -> Event {
    Event {
        id: crate::state::OccurrenceKey::from_event(event).encode(),
        title: event.title.clone(),
        start: local_time(event.start),
        end: local_time(event.end),
        calendar_id: unscoped_calendar(&event.account, &event.calendar),
        account_id: event.account.clone(),
        all_day: event.is_all_day,
        from_cache,
        room: event.meeting_room.clone(),
        links: event.links().iter().map(view_link).collect(),
        rsvp: view_rsvp(event.rsvp),
        busy: view_busy(event.busy),
        kind: view_event_type(event.event_type),
        ical_uid: event.ical_uid.clone(),
        original_start: event.original_start,
        recurring_event_id: event.recurring_event_id.clone(),
    }
}

/// One short line for the accounts that did not refresh.
fn refresh_status(view: &View) -> Option<String> {
    let failed = view
        .accounts
        .values()
        .filter(|status| status.failure.is_some())
        .count();
    match failed {
        0 => None,
        1 => Some(REFRESH_FAILED.to_string()),
        count => Some(format!(
            "{count} calendar accounts could not be refreshed. Saved meetings are shown where available."
        )),
    }
}

fn access(summary: &GoogleCalendarSummary) -> CalendarAccess {
    match summary.access_role.as_deref() {
        Some("freeBusyReader") => CalendarAccess::Limited,
        Some("reader" | "writer" | "owner") => CalendarAccess::Full,
        // An unknown role is not proof of full access.
        Some(_) => CalendarAccess::Limited,
        None => CalendarAccess::Full,
    }
}

fn view_rsvp(rsvp: EngineRsvp) -> Rsvp {
    match rsvp {
        EngineRsvp::Accepted => Rsvp::Accepted,
        EngineRsvp::Tentative => Rsvp::Tentative,
        EngineRsvp::NeedsAction => Rsvp::NeedsAction,
        EngineRsvp::Declined => Rsvp::Declined,
        EngineRsvp::Unknown => Rsvp::Unknown,
    }
}

fn view_busy(busy: EngineBusy) -> Busy {
    match busy {
        EngineBusy::Busy => Busy::Busy,
        EngineBusy::Free => Busy::Free,
        EngineBusy::Unknown => Busy::Unknown,
    }
}

fn view_event_type(kind: EngineEventType) -> EventType {
    match kind {
        EngineEventType::Default => EventType::Default,
        EngineEventType::FocusTime => EventType::FocusTime,
        EngineEventType::OutOfOffice => EventType::OutOfOffice,
        EngineEventType::WorkingLocation => EventType::WorkingLocation,
        EngineEventType::Birthday => EventType::Birthday,
        EngineEventType::FromGmail => EventType::FromGmail,
        EngineEventType::Unknown => EventType::Unknown,
    }
}

/// The view calendar id from the engine's account-scoped form.
fn unscoped_calendar(account: &str, calendar: &str) -> String {
    calendar
        .strip_prefix(account)
        .and_then(|rest| rest.strip_prefix("::"))
        .unwrap_or(calendar)
        .to_string()
}

fn scoped(account: &str, calendar: &str) -> String {
    format!("{account}::{calendar}")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
