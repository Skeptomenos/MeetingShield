//! Notification authorization, ported from the Swift oracle.
//!
//! Swift asks for notification authorization once at launch
//! (`MeetingShieldController.beginNotificationAuthorization`): `requestAuthorization` with
//! `.alert` and `.sound`, then it refreshes the status and the warning. It never asks when the
//! person already denied notifications — the warning then points at System Settings.
//!
//! The status is not fixed for the life of the process: the person can change it in System
//! Settings. [`Authorization`] therefore keeps a settled answer that a callback can
//! replace on a lifecycle event (`Services::refresh_permission`).
//!
//! A read that times out is not an answer. While it is the latest observation, the effective
//! status is [`FAIL_CLOSED`] (`Unavailable`), so a quiet post is refused even when the last
//! settled answer was `Allowed`; the settled value is kept internally and a later successful
//! read recovers it. A decided answer is never erased by a stale `NotDetermined` sample.
//!
//! ```ignore
//! let permission = services.notification_permission();
//! services.begin_authorization();       // prompts only when NotDetermined, once
//! services.refresh_permission();        // on wake, unlock, network return, app activation
//! ```
//!
//! ## Lifecycle (Session owner)
//!
//! `Session` owns the hooks. Call `Services::refresh_permission` on wake, unlock, network
//! return, app activation and after the person edits notification settings, then recompute the
//! protection block from the returned value. Register the app-loop wake once with
//! `Services::set_permission_wake`; a prompt answer lands on a background thread and must wake
//! the loop.
//!
//! Only the current read's callback can settle it. A prompt answer invalidates pending reads.
//!
//! The ask and the reads are injected, so tests use a recording backend and never touch
//! `UNUserNotificationCenter`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::native::notifications::{Permission, PermissionCallback};

/// What to do about authorization, given the current status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing to ask: allowed, provisional, denied or unavailable.
    Idle,
    /// The system has not been asked yet.
    Request,
}

/// Swift's `requestAuthorization` happens only while the status is `notDetermined`.
pub fn step(permission: Permission) -> Step {
    if permission == Permission::NotDetermined {
        Step::Request
    } else {
        Step::Idle
    }
}

/// The one value used while no read is trustworthy: fail closed.
pub const FAIL_CLOSED: Permission = Permission::Unavailable;

/// The process's notification authorization.
///
/// One instance belongs to the production [`Services`](super::Services). It survives across
/// polls, so a prompt is never repeated, a settled answer is never lost to a timed-out read, and
/// a delayed callback cannot overwrite a newer answer.
#[derive(Default)]
pub struct Authorization {
    inner: Mutex<Inner>,
    prompted: AtomicBool,
    wake: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

#[derive(Default)]
struct Inner {
    /// The last real answer from the system.
    settled: Option<Permission>,
    /// Only the callback owns the strong reference. A dropped callback can be
    /// retried immediately on the next lifecycle refresh.
    pending: Option<Pending>,
}

struct Pending {
    started: Instant,
    token: std::sync::Weak<()>,
    needs_wake: bool,
}

impl Inner {
    fn effective(&self) -> Permission {
        if self.pending.is_some() {
            // A failed re-read cannot keep authorizing on an old answer or on nothing.
            return FAIL_CLOSED;
        }
        self.settled.unwrap_or(FAIL_CLOSED)
    }
}

impl Authorization {
    pub fn new() -> Self {
        Self::default()
    }

    /// The settled answer, without reading. `None` until a read or a prompt has succeeded.
    pub fn current(&self) -> Option<Permission> {
        lock(&self.inner).settled
    }

    /// Register a callback without holding a lock across the bridge. The lease
    /// bounds coalescing on a future refresh; it never blocks the caller.
    pub fn read(
        self: &Arc<Self>,
        refresh: bool,
        register: impl FnOnce(PermissionCallback),
    ) -> Permission {
        let token;
        let key;
        {
            let mut inner = lock(&self.inner);
            if !refresh && (inner.settled.is_some() || inner.pending.is_some()) {
                return inner.effective();
            }
            if let Some(active) = &inner.pending
                && active.token.strong_count() > 0
                && active.started.elapsed() < Duration::from_secs(2)
            {
                return inner.effective();
            }
            token = Arc::new(());
            key = Arc::downgrade(&token);
            inner.pending = Some(Pending {
                started: Instant::now(),
                token: key.clone(),
                needs_wake: false,
            });
        }
        let this = Arc::clone(self);
        register(Box::new(move |permission| {
            let mut inner = lock(&this.inner);
            let Some(active) = inner
                .pending
                .as_ref()
                .filter(|p| p.token.ptr_eq(&Arc::downgrade(&token)))
            else {
                return;
            };
            let wake = active.needs_wake;
            inner.pending = None;
            if permission != Permission::NotDetermined
                || !matches!(
                    inner.settled,
                    Some(Permission::Allowed | Permission::Denied | Permission::Provisional)
                )
            {
                inner.settled = Some(permission);
            }
            drop(inner);
            if wake {
                this.wake();
            }
        }));
        // Inline answers are consumed by this turn. Arm the wake under the
        // same lock as completion so a racing answer cannot fall between turns.
        let mut inner = lock(&self.inner);
        if let Some(active) = &mut inner.pending
            && active.token.ptr_eq(&key)
        {
            active.needs_wake = true;
        }
        inner.effective()
    }

    /// Asks for authorization when the status is `NotDetermined`, at most once per process.
    ///
    /// `ask` runs the injected request; its callback lands the answer here and wakes the app
    /// loop through the registered hook. The answer supersedes any pending status read.
    pub fn begin(
        self: &Arc<Self>,
        permission: Permission,
        ask: impl FnOnce(PermissionCallback),
    ) -> bool {
        if step(permission) != Step::Request {
            return false;
        }
        if self.prompted.swap(true, Ordering::SeqCst) {
            return false;
        }
        let this = Arc::clone(self);
        ask(Box::new(move |permission| {
            let mut inner = lock(&this.inner);
            let changed = inner.pending.take().is_some() || inner.settled != Some(permission);
            inner.settled = Some(permission);
            drop(inner);
            if changed {
                this.wake();
            }
        }));
        true
    }

    /// Registers the app-loop wake used after a prompt answer arrives off-thread.
    pub fn set_wake_hook(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        *lock(&self.wake) = Some(wake);
    }

    /// Whether this process has already asked.
    pub fn prompted(&self) -> bool {
        self.prompted.load(Ordering::SeqCst)
    }

    fn wake(&self) {
        let hook = lock(&self.wake).clone();
        if let Some(hook) = hook {
            hook();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::notifications::{
        MeetingNotification, Notifications, PermissionCallback, Poster,
    };
    use crate::native::preview;
    use crate::production::{Persistence, Services, Session};
    use crate::shell::{Capabilities as _, Notify, Outcome};
    use crate::state::State;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};
    use std::time::Duration as StdDuration;

    /// A notification backend that answers from memory, records prompts and can hold them.
    #[derive(Clone)]
    struct FakePoster {
        status: Arc<Mutex<Permission>>,
        silent: Arc<Mutex<bool>>,
        answer: Option<Permission>,
        prompts: Arc<Mutex<Vec<bool>>>,
        pending: Arc<Mutex<Vec<PermissionCallback>>>,
        capture: bool,
        hold_reads: bool,
    }

    impl FakePoster {
        fn new(status: Permission) -> Self {
            Self {
                status: Arc::new(Mutex::new(status)),
                silent: Arc::new(Mutex::new(false)),
                answer: None,
                prompts: Arc::new(Mutex::new(Vec::new())),
                pending: Arc::new(Mutex::new(Vec::new())),
                capture: false,
                hold_reads: false,
            }
        }

        /// A backend that changes its answer when asked, as macOS does.
        fn answering(status: Permission, answer: Permission) -> Self {
            Self {
                answer: Some(answer),
                ..Self::new(status)
            }
        }

        /// A backend that holds the prompt callback until the test delivers it.
        fn capturing(status: Permission) -> Self {
            Self {
                capture: true,
                ..Self::new(status)
            }
        }

        /// A backend that never answers a read, as a bridge that drops the callback would.
        fn silent(self) -> Self {
            self.set_silent(true);
            self
        }

        fn set_silent(&self, silent: bool) {
            *lock(&self.silent) = silent;
        }

        fn set_status(&self, status: Permission) {
            *lock(&self.status) = status;
        }

        fn prompts(&self) -> Vec<bool> {
            lock(&self.prompts).clone()
        }

        fn take_pending(&self) -> Vec<PermissionCallback> {
            std::mem::take(&mut *lock(&self.pending))
        }
    }

    impl Poster for FakePoster {
        fn permission(&self, callback: PermissionCallback) {
            if self.hold_reads {
                lock(&self.pending).push(callback);
                return;
            }
            if *lock(&self.silent) {
                return;
            }
            callback(*lock(&self.status));
        }

        fn request_permission(&self, sound: bool, callback: PermissionCallback) {
            lock(&self.prompts).push(sound);
            if self.capture {
                lock(&self.pending).push(callback);
                return;
            }
            if let Some(answer) = self.answer {
                self.set_status(answer);
            }
            callback(*lock(&self.status));
        }

        fn post(&self, _notification: &MeetingNotification) -> bool {
            true
        }

        fn remove(&self, _ids: &[String]) {}
    }

    struct NullStore;

    impl Persistence for NullStore {
        fn load(&self, _state: &mut State) -> Result<(), String> {
            Ok(())
        }

        fn save(&self, _state: &State) -> Result<(), String> {
            Ok(())
        }
    }

    fn services(poster: &FakePoster) -> Services {
        Services::with_parts(
            Box::new(preview::Environment::new()),
            Box::new(preview::Runner::new()),
            Box::new(preview::LoginItem::default()),
            Notifications::with_poster(poster.clone()),
            Box::new(NullStore),
        )
    }

    fn session(poster: &FakePoster) -> Session {
        Session::with_services(services(poster))
    }

    fn wake_counter() -> (Arc<AtomicUsize>, Arc<dyn Fn() + Send + Sync>) {
        let count = Arc::new(AtomicUsize::new(0));
        let target = Arc::clone(&count);
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            target.fetch_add(1, Ordering::SeqCst);
        });
        (count, hook)
    }

    #[test]
    fn policy_asks_only_when_not_determined() {
        assert_eq!(step(Permission::NotDetermined), Step::Request);
        for permission in [
            Permission::Allowed,
            Permission::Provisional,
            Permission::Denied,
            Permission::Unavailable,
        ] {
            assert_eq!(step(permission), Step::Idle, "{permission:?}");
        }
    }

    #[test]
    fn a_not_determined_permission_is_requested_at_launch() {
        let poster = FakePoster::new(Permission::NotDetermined);
        let mut session = session(&poster);

        let _state = session.initial();

        assert_eq!(
            poster.prompts(),
            vec![true],
            "Swift asks for authorization at launch, with sound"
        );
    }

    #[test]
    fn the_permission_refreshes_after_the_person_answers() {
        let poster = FakePoster::answering(Permission::NotDetermined, Permission::Allowed);
        let mut session = session(&poster);

        let _state = session.initial();

        assert_eq!(
            session.services().notification_permission(),
            Permission::Allowed
        );
    }

    #[test]
    fn a_prompt_is_not_repeated() {
        let poster = FakePoster::new(Permission::NotDetermined);
        let mut session = session(&poster);

        let _ = session.initial();
        let _ = session.initial();

        assert_eq!(poster.prompts().len(), 1, "at most one prompt per process");
    }

    #[test]
    fn a_prompt_is_not_repeated_across_refreshes() {
        let poster = FakePoster::new(Permission::NotDetermined);
        let mut session = session(&poster);

        let _ = session.initial();
        let _ = session.services().refresh_permission();
        let _ = session.services().refresh_permission();

        assert_eq!(poster.prompts().len(), 1);
    }

    #[test]
    fn an_allowed_permission_is_never_requested() {
        let poster = FakePoster::new(Permission::Allowed);
        let mut session = session(&poster);

        let _ = session.initial();

        assert!(poster.prompts().is_empty());
    }

    #[test]
    fn a_denied_permission_is_never_requested() {
        let poster = FakePoster::new(Permission::Denied);
        let mut session = session(&poster);

        let _ = session.initial();

        assert!(
            poster.prompts().is_empty(),
            "Swift does not re-prompt after a denial"
        );
    }

    #[test]
    fn withheld_permission_never_blocks_a_quiet_poll() {
        let poster = FakePoster {
            hold_reads: true,
            ..FakePoster::new(Permission::Allowed)
        };
        let mut session = session(&poster);
        let (wakes, hook) = wake_counter();
        session.set_sync_wake(hook);
        let mut state = crate::demo::state();
        state.presentation_mode = true;
        let now = state.now;
        let start = std::time::Instant::now();
        session.poll(&mut state, now);
        assert!(
            start.elapsed() < StdDuration::from_millis(100),
            "poll took {:?}",
            start.elapsed()
        );
        assert!(state.notification.alternate.is_some());
        session.services().refresh_permission();
        session.poll(&mut state, now);
        let mut reads = poster.take_pending();
        assert_eq!(reads.len(), 1);
        reads.pop().unwrap()(Permission::Denied);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(
            session.services().notification_permission(),
            Permission::Denied
        );
        session.poll(&mut state, now);
        assert!(state.notification.alternate.is_some());
        session.services().refresh_permission();
        assert_eq!(
            session.services().authorization.current(),
            Some(Permission::Denied)
        );
        session.poll(&mut state, now);
        assert!(state.notification.alternate.is_some());
        let answer = poster.take_pending().pop().unwrap();
        std::thread::spawn(move || answer(Permission::Allowed))
            .join()
            .unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        session.poll(&mut state, now);
        assert!(state.notification.alternate.is_none());
        assert_eq!(session.notified.len(), state.derived.due.len());
    }

    #[test]
    fn delayed_launch_read_prompts_once_on_the_next_host_turn() {
        let poster = FakePoster {
            hold_reads: true,
            ..FakePoster::capturing(Permission::NotDetermined)
        };
        let mut session = session(&poster);
        let mut state = session.initial();
        let now = state.now;
        poster.take_pending().pop().unwrap()(Permission::NotDetermined);
        assert!(poster.prompts().is_empty());
        session.poll(&mut state, now);
        session.poll(&mut state, now);
        assert_eq!(poster.prompts(), [true]);
        let answer = poster.take_pending().pop().unwrap();
        session.services().refresh_permission();
        let stale = poster.take_pending().pop().unwrap();
        answer(Permission::Allowed);
        stale(Permission::Denied);
        assert_eq!(
            session.services().notification_permission(),
            Permission::Allowed
        );
    }

    #[test]
    fn a_refresh_sees_a_permission_changed_in_system_settings() {
        let poster = FakePoster::new(Permission::Allowed);
        let services = services(&poster);

        assert_eq!(services.notification_permission(), Permission::Allowed);
        poster.set_status(Permission::Denied);
        assert_eq!(
            services.refresh_permission(),
            Permission::Denied,
            "a change in System Settings must be visible after a refresh"
        );
    }

    #[test]
    fn a_transient_read_failure_recovers_on_refresh() {
        let poster = FakePoster::new(Permission::Allowed).silent();
        let services = services(&poster);

        assert_eq!(
            services.notification_permission(),
            Permission::Unavailable,
            "a read that never answers fails closed"
        );
        poster.set_silent(false);
        assert_eq!(
            services.refresh_permission(),
            Permission::Allowed,
            "a later successful read replaces the fail-closed fallback"
        );
    }

    #[test]
    fn a_failed_reread_fails_closed_and_recovers() {
        let poster = FakePoster::new(Permission::Allowed);
        let services = services(&poster);
        assert_eq!(services.notification_permission(), Permission::Allowed);

        poster.set_silent(true);
        assert_eq!(
            services.refresh_permission(),
            Permission::Unavailable,
            "a failed re-read cannot keep authorizing"
        );
        assert_eq!(
            services.notify(Notify::Post(MeetingNotification::new(
                "reminder-1",
                "Design review"
            ))),
            Outcome::Refused("notifications are not allowed"),
            "a quiet post is refused while the status is unknown"
        );

        poster.set_silent(false);
        assert_eq!(
            services.refresh_permission(),
            Permission::Allowed,
            "the next successful read recovers"
        );
    }

    #[test]
    fn a_delayed_prompt_callback_is_applied_after_a_timed_out_read() {
        let poster = FakePoster::capturing(Permission::NotDetermined);
        let mut session = session(&poster);
        let (wakes, hook) = wake_counter();
        session.services().set_permission_wake(hook);
        let _ = session.initial();
        let answer = poster
            .take_pending()
            .pop()
            .expect("the launch prompt was captured");

        poster.set_silent(true);
        assert_eq!(
            session.services().refresh_permission(),
            Permission::Unavailable,
            "a timed-out re-read fails closed until the answer arrives"
        );

        poster.set_silent(false);
        answer(Permission::Allowed);

        assert_eq!(
            session.services().notification_permission(),
            Permission::Allowed,
            "a late answer is still the person's answer and is recovered"
        );
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "the recovered answer wakes the app loop"
        );
    }

    #[test]
    fn a_pending_prompt_answer_survives_a_not_determined_refresh() {
        let poster = FakePoster::capturing(Permission::NotDetermined);
        let mut session = session(&poster);
        let _ = session.initial();
        let answer = poster
            .take_pending()
            .pop()
            .expect("the launch prompt was captured");

        assert_eq!(
            session.services().refresh_permission(),
            Permission::NotDetermined,
            "the intermediate read is still undecided"
        );
        answer(Permission::Allowed);

        poster.set_status(Permission::NotDetermined);
        assert_eq!(
            session.services().refresh_permission(),
            Permission::Allowed,
            "a stale NotDetermined read must not erase the person's answer"
        );
    }

    #[test]
    fn a_delayed_prompt_callback_wins_over_a_read_it_answers() {
        let poster = FakePoster::capturing(Permission::NotDetermined);
        let mut session = session(&poster);
        let _ = session.initial();
        let answer = poster
            .take_pending()
            .pop()
            .expect("the launch prompt was captured");

        poster.set_status(Permission::Denied);
        assert_eq!(session.services().refresh_permission(), Permission::Denied);

        answer(Permission::Allowed);

        assert_eq!(
            session.services().notification_permission(),
            Permission::Allowed,
            "the answer is newer knowledge than the read taken while the prompt was open"
        );
    }

    #[test]
    fn a_prompt_callback_wakes_the_registered_hook() {
        let poster = FakePoster::capturing(Permission::NotDetermined);
        let mut session = session(&poster);
        let (wakes, hook) = wake_counter();
        session.services().set_permission_wake(hook);
        let _ = session.initial();
        let answer = poster
            .take_pending()
            .pop()
            .expect("the launch prompt was captured");

        answer(Permission::Allowed);

        assert_eq!(wakes.load(Ordering::SeqCst), 1, "the app loop is woken");
    }

    #[test]
    fn an_older_read_does_not_overwrite_a_newer_one() {
        // Two reads race: the older one finishes last with a stale sample. Completion order
        // alone would let it win; the start revision keeps the newer sample.
        let authorization = Arc::new(Authorization::new());
        authorization.read(false, |callback| callback(Permission::Allowed));
        let mut older = None;
        assert_eq!(
            authorization.read(true, |callback| older = Some(callback)),
            Permission::Unavailable
        );
        assert_eq!(authorization.current(), Some(Permission::Allowed));
        lock(&authorization.inner).pending.as_mut().unwrap().started -= StdDuration::from_secs(3);
        let (wakes, hook) = wake_counter();
        authorization.set_wake_hook(hook);
        let mut newer = None;
        authorization.read(true, |callback| newer = Some(callback));
        newer.unwrap()(Permission::Allowed);
        older.unwrap()(Permission::Denied);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        assert_eq!(
            authorization.current(),
            Some(Permission::Allowed),
            "the stale sample did not overwrite the newer one"
        );
    }

    #[test]
    fn the_status_is_read_once_and_reused() {
        let poster = FakePoster::new(Permission::Allowed);
        let services = services(&poster);

        assert_eq!(services.notification_permission(), Permission::Allowed);
        poster.set_status(Permission::Denied);
        assert_eq!(
            services.notification_permission(),
            Permission::Allowed,
            "without a refresh the settled answer stands"
        );
    }
}
