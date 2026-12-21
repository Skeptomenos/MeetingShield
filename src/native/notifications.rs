//! Meeting reminders delivered as macOS notifications.
//!
//! Scheduling belongs to the engine and the reminder pipeline: this module posts one
//! notification when the pipeline says it is due, removes it when the meeting is handled, and
//! hands a click back to the app.
//!
//! ## Delivery
//!
//! [`Notifications::system`] posts through `rune-notify` (`UNUserNotificationCenter`), pinned to
//! the same Rune revision. Posting, permission reads and removal go to the live system only from
//! the packaged app; every test uses a recording [`Poster`], so no test asks macOS for
//! permission or posts a banner. An unbundled binary gets [`Permission::Unavailable`] from
//! `rune-notify` instead of an exception.
//!
//! Scheduling stays with the reminder pipeline: this module posts one notification when the
//! pipeline says it is due and removes it when the meeting is handled.
//!
//! ## Clicks
//!
//! macOS installs one notification delegate per process, so clicks route through a process-wide
//! hub rather than a `Notifications` field: the raw posted identifier is queued FIFO and
//! [`Notifications::set_wake`] wakes the app loop. [`Notifications::take_clicks`] drains the
//! queue; the production `Session` maps each identifier to its stable occurrence and ignores a
//! click it no longer knows. A test build installs no delegate: synthetic clicks enter the same
//! hub through a test seam.
//!
//! ## Authorization
//!
//! `production::authorization` reads [`Permission`] and asks once at launch while the status is
//! `NotDetermined`, with sound, as the Swift controller does. `rune-notify` exposes only the
//! authorization status, not `alertSetting`, `alertStyle` or `scheduledDeliverySetting`, so the
//! Swift warnings for "banners disabled" and "scheduled delivery" cannot be reproduced here.

use std::collections::VecDeque;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// What macOS currently allows for this app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Allowed,
    Provisional,
    NotDetermined,
    Denied,
    Unavailable,
}

impl Permission {
    /// Whether a banner can appear.
    pub fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed | Self::Provisional)
    }
}

/// One reminder notification.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MeetingNotification {
    /// Stable identifier: posting the same id again replaces the notification.
    pub id: String,
    pub title: String,
    pub body: String,
    /// Play the notification sound.
    pub sound: bool,
}

impl MeetingNotification {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            body: String::new(),
            sound: false,
        }
    }

    pub fn body(mut self, body: impl Into<String>) -> Self {
        self.body = body.into();
        self
    }

    pub fn sound(mut self, sound: bool) -> Self {
        self.sound = sound;
        self
    }

    /// Rejects a notification the system cannot identify or show.
    pub fn validate(&self) -> Result<(), DeliveryError> {
        if self.id.trim().is_empty() {
            return Err(DeliveryError::EmptyIdentifier);
        }
        if self.title.trim().is_empty() {
            return Err(DeliveryError::EmptyTitle);
        }
        Ok(())
    }
}

/// Why a notification was not delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryError {
    EmptyIdentifier,
    EmptyTitle,
    /// The system refused the notification.
    Refused,
}

impl std::fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::EmptyIdentifier => "a notification needs an identifier",
            Self::EmptyTitle => "a notification needs a title",
            Self::Refused => "the system refused the notification",
        })
    }
}

impl std::error::Error for DeliveryError {}

/// Callback receiving the system's answer. It may run on a background thread.
pub type PermissionCallback = Box<dyn FnOnce(Permission) + Send + 'static>;

/// The notification backend. Tests substitute a recording fake; the app uses
/// [`Notifications::system`].
pub trait Poster: Send + Sync {
    fn permission(&self, callback: PermissionCallback);
    fn request_permission(&self, sound: bool, callback: PermissionCallback);
    /// Returns whether the system accepted the notification.
    fn post(&self, notification: &MeetingNotification) -> bool;
    fn remove(&self, ids: &[String]);
}

/// Backend for a process that cannot post notifications.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailablePoster;

impl Poster for UnavailablePoster {
    fn permission(&self, callback: PermissionCallback) {
        callback(Permission::Unavailable);
    }

    fn request_permission(&self, _sound: bool, callback: PermissionCallback) {
        callback(Permission::Unavailable);
    }

    fn post(&self, _notification: &MeetingNotification) -> bool {
        false
    }

    fn remove(&self, _ids: &[String]) {}
}

/// The wake a click fires: the app loop's "something happened, poll" callback.
type Wake = Arc<dyn Fn() + Send + Sync>;
/// An optional per-click consumer, kept for [`on_click`] compatibility.
type ClickSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Process-wide click routing.
///
/// macOS installs one notification delegate per process, so the handler cannot belong to a
/// `Notifications` instance: one instance registers, and every click's raw identifier lands in
/// this FIFO and wakes the app loop. A click may arrive before the app has set its wake (a click
/// that launched the app), so the identifier is buffered until [`Notifications::take_clicks`].
struct ClickHub {
    clicks: Mutex<VecDeque<String>>,
    wake: Mutex<Option<Wake>>,
    sink: Mutex<Option<ClickSink>>,
}

impl ClickHub {
    const fn new() -> Self {
        Self {
            clicks: Mutex::new(VecDeque::new()),
            wake: Mutex::new(None),
            sink: Mutex::new(None),
        }
    }

    fn receive(&self, id: String) {
        lock(&self.clicks).push_back(id.clone());

        // Release each lock before calling out: a wake may drain the queue or replace itself.
        let sink = lock(&self.sink).clone();
        if let Some(sink) = sink {
            sink(&id);
        }
        let wake = lock(&self.wake).clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    fn take(&self) -> Vec<String> {
        lock(&self.clicks).drain(..).collect()
    }

    fn set_wake(&self, wake: Wake) {
        *lock(&self.wake) = Some(wake);
    }

    fn set_sink(&self, sink: ClickSink) {
        *lock(&self.sink) = Some(sink);
    }

    #[cfg(test)]
    fn reset(&self) {
        lock(&self.clicks).clear();
        *lock(&self.wake) = None;
        *lock(&self.sink) = None;
    }
}

/// The system backend's hub: the one the installed OS handler feeds.
fn system_hub() -> Arc<ClickHub> {
    static HUB: OnceLock<Arc<ClickHub>> = OnceLock::new();
    HUB.get_or_init(|| Arc::new(ClickHub::new())).clone()
}

/// The OS handler is installed once, whichever system backend asks first.
static INSTALLED: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static TEST_INSTALLS: AtomicUsize = AtomicUsize::new(0);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Installs the OS click handler exactly once for the process.
///
/// Only [`Notifications::system`] calls this. An injected backend stays local and never registers
/// a delegate. A test build never reaches `rune-notify`: it counts the install instead, so
/// synthetic click routing can be exercised without a delegate, prompt or window.
fn install_click_handler() {
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    #[cfg(not(test))]
    {
        rune_notify::on_click(|click| system_hub().receive(click.id));
    }
    #[cfg(test)]
    {
        TEST_INSTALLS.fetch_add(1, Ordering::SeqCst);
    }
}

/// The app's notification surface.
pub struct Notifications {
    poster: Arc<dyn Poster>,
    /// This instance's click routing. The system backend shares the one OS-fed hub; an injected
    /// backend gets its own, so two test or preview instances cannot steal each other's clicks.
    hub: Arc<ClickHub>,
}

impl std::fmt::Debug for Notifications {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notifications").finish_non_exhaustive()
    }
}

impl Notifications {
    /// The real macOS backend: `rune-notify` when wired, otherwise [`UnavailablePoster`].
    ///
    /// Constructing it installs the process's single click handler, so build it before the app
    /// loop starts to receive a click that launched the app.
    pub fn system() -> Self {
        install_click_handler();
        Self {
            poster: system_poster(),
            hub: system_hub(),
        }
    }

    /// A backend chosen by the caller, for integration tests and previews.
    ///
    /// The instance gets its own click hub and never installs the OS handler.
    pub fn with_poster(poster: impl Poster + 'static) -> Self {
        Self {
            poster: Arc::new(poster),
            hub: Arc::new(ClickHub::new()),
        }
    }

    /// Reads the current permission without prompting.
    pub fn permission(&self, callback: impl FnOnce(Permission) + Send + 'static) {
        self.poster.permission(Box::new(callback));
    }

    /// Asks the person to allow notifications, optionally including sound.
    pub fn request_permission(
        &self,
        sound: bool,
        callback: impl FnOnce(Permission) + Send + 'static,
    ) {
        self.poster.request_permission(sound, Box::new(callback));
    }

    /// Posts one reminder notification.
    pub fn deliver(&self, notification: &MeetingNotification) -> Result<(), DeliveryError> {
        notification.validate()?;
        if self.poster.post(notification) {
            Ok(())
        } else {
            Err(DeliveryError::Refused)
        }
    }

    /// Removes delivered or scheduled notifications by identifier.
    pub fn remove(&self, ids: &[String]) {
        self.poster.remove(ids);
    }

    /// Takes the raw notification identifiers clicked since the last call, oldest first.
    ///
    /// The identifier is exactly what was posted (`meeting-shield.reminder.<event-id>`); the
    /// caller owns stable-occurrence validation.
    pub fn take_clicks(&self) -> Vec<String> {
        self.hub.take()
    }

    /// Sets the callback fired when one of the app's notifications is clicked.
    ///
    /// The callback runs on the notification center's thread; it should only wake the app loop.
    /// A later call replaces the wake. Only [`Notifications::system`] installs the OS handler
    /// (at construction); an injected backend stays local.
    pub fn set_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.hub.set_wake(wake);
    }

    /// Test seam: injects one click into this instance, exactly as the OS handler would.
    #[cfg(test)]
    pub(crate) fn simulate_click(&self, id: &str) {
        self.hub.receive(id.to_string());
    }
}

/// Installs the click handler for a notification the person clicked.
///
/// On macOS call this on the main thread before `App::run` so a click that launched the app is
/// not dropped. The handler runs on the notification center's thread; hand work to the app loop.
/// This attaches a per-click consumer to the system backend's hub; construct
/// [`Notifications::system`] to install the OS handler. Prefer [`Notifications::set_wake`] with
/// [`Notifications::take_clicks`] for the app.
pub fn on_click(handler: impl Fn(&str) + Send + Sync + 'static) {
    system_hub().set_sink(Arc::new(handler));
}

fn system_poster() -> Arc<dyn Poster> {
    Arc::new(RuneNotify)
}

/// The macOS notification center backend.
///
/// No test calls into this type: posting, reading permission or removing here reaches the live
/// `UNUserNotificationCenter`. Tests use [`super::preview::Poster`] or [`UnavailablePoster`], and
/// only the packaged app (`script/rune_app.sh`) ever holds a real bundle identity.
struct RuneNotify;

fn map_permission(permission: rune_notify::Permission) -> Permission {
    match permission {
        rune_notify::Permission::Allowed => Permission::Allowed,
        rune_notify::Permission::Provisional => Permission::Provisional,
        rune_notify::Permission::NotDetermined => Permission::NotDetermined,
        rune_notify::Permission::Denied => Permission::Denied,
        _ => Permission::Unavailable,
    }
}

impl Poster for RuneNotify {
    fn permission(&self, callback: PermissionCallback) {
        rune_notify::permission(move |permission| callback(map_permission(permission)));
    }

    fn request_permission(&self, sound: bool, callback: PermissionCallback) {
        let options = rune_notify::PermissionOptions::new().sound(sound);
        rune_notify::request_permission_with_options(options, move |permission| {
            callback(map_permission(permission));
        });
    }

    fn post(&self, notification: &MeetingNotification) -> bool {
        rune_notify::post(
            &rune_notify::Notification::new(&notification.id, &notification.title)
                .body(&notification.body)
                .sound(notification.sound),
        )
    }

    fn remove(&self, ids: &[String]) {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        rune_notify::remove(&ids);
    }
}

/// Test seam: how many times the OS click handler has been installed in this process.
#[cfg(test)]
fn click_install_count() -> usize {
    TEST_INSTALLS.load(Ordering::SeqCst)
}

/// Test seam: clears the system hub and the install guard so one test cannot see another's.
#[cfg(test)]
fn reset_click_state() {
    system_hub().reset();
    INSTALLED.store(false, Ordering::SeqCst);
    TEST_INSTALLS.store(0, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Click tests share process-global routing; serialize them.
    static CLICK_TESTS: Mutex<()> = Mutex::new(());

    fn click_test_lock() -> std::sync::MutexGuard<'static, ()> {
        CLICK_TESTS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    #[derive(Default)]
    struct Recorded {
        posted: Mutex<Vec<MeetingNotification>>,
        removed: Mutex<Vec<String>>,
        requested_sound: Mutex<Option<bool>>,
    }

    struct RecordingPoster {
        recorded: Arc<Recorded>,
        permission: Permission,
        accepts: bool,
    }

    impl Poster for RecordingPoster {
        fn permission(&self, callback: PermissionCallback) {
            callback(self.permission);
        }

        fn request_permission(&self, sound: bool, callback: PermissionCallback) {
            *self.recorded.requested_sound.lock().unwrap() = Some(sound);
            callback(self.permission);
        }

        fn post(&self, notification: &MeetingNotification) -> bool {
            self.recorded
                .posted
                .lock()
                .unwrap()
                .push(notification.clone());
            self.accepts
        }

        fn remove(&self, ids: &[String]) {
            self.recorded.removed.lock().unwrap().extend_from_slice(ids);
        }
    }

    fn notifications(permission: Permission, accepts: bool) -> (Notifications, Arc<Recorded>) {
        let recorded = Arc::new(Recorded::default());
        (
            Notifications::with_poster(RecordingPoster {
                recorded: recorded.clone(),
                permission,
                accepts,
            }),
            recorded,
        )
    }

    #[test]
    fn delivers_a_reminder_with_its_sound_flag() {
        let (notifications, recorded) = notifications(Permission::Allowed, true);
        let reminder = MeetingNotification::new("reminder-1", "Design review")
            .body("Starts in 5 minutes")
            .sound(true);

        notifications.deliver(&reminder).unwrap();

        assert_eq!(recorded.posted.lock().unwrap().as_slice(), [reminder]);
    }

    #[test]
    fn rejects_a_notification_without_an_identifier() {
        let (notifications, recorded) = notifications(Permission::Allowed, true);

        assert_eq!(
            notifications.deliver(&MeetingNotification::new(" ", "Design review")),
            Err(DeliveryError::EmptyIdentifier)
        );
        assert!(recorded.posted.lock().unwrap().is_empty());
    }

    #[test]
    fn rejects_a_notification_without_a_title() {
        let (notifications, recorded) = notifications(Permission::Allowed, true);

        assert_eq!(
            notifications.deliver(&MeetingNotification::new("reminder-1", "")),
            Err(DeliveryError::EmptyTitle)
        );
        assert!(recorded.posted.lock().unwrap().is_empty());
    }

    #[test]
    fn reports_a_refused_notification() {
        let (notifications, _) = notifications(Permission::Denied, false);

        assert_eq!(
            notifications.deliver(&MeetingNotification::new("reminder-1", "Design review")),
            Err(DeliveryError::Refused)
        );
    }

    #[test]
    fn forwards_permission_without_prompting() {
        let (notifications, _) = notifications(Permission::NotDetermined, true);
        let seen = Arc::new(Mutex::new(None));
        let target = seen.clone();

        notifications.permission(move |permission| *target.lock().unwrap() = Some(permission));

        assert_eq!(*seen.lock().unwrap(), Some(Permission::NotDetermined));
    }

    #[test]
    fn asks_for_sound_permission_when_the_alert_uses_sound() {
        let (notifications, recorded) = notifications(Permission::Allowed, true);

        notifications.request_permission(true, |_| {});

        assert_eq!(*recorded.requested_sound.lock().unwrap(), Some(true));
    }

    #[test]
    fn removes_by_identifier() {
        let (notifications, recorded) = notifications(Permission::Allowed, true);

        notifications.remove(&["reminder-1".to_owned()]);

        assert_eq!(
            recorded.removed.lock().unwrap().as_slice(),
            ["reminder-1".to_owned()]
        );
    }

    #[test]
    fn an_unbundled_app_cannot_deliver() {
        let notifications = Notifications::with_poster(UnavailablePoster);
        let seen = Arc::new(Mutex::new(None));
        let target = seen.clone();

        notifications.permission(move |permission| *target.lock().unwrap() = Some(permission));

        assert_eq!(*seen.lock().unwrap(), Some(Permission::Unavailable));
        assert_eq!(
            notifications.deliver(&MeetingNotification::new("reminder-1", "Design review")),
            Err(DeliveryError::Refused)
        );
    }

    #[test]
    fn only_allowed_permissions_deliver() {
        assert!(Permission::Allowed.is_allowed());
        assert!(Permission::Provisional.is_allowed());
        for permission in [
            Permission::NotDetermined,
            Permission::Denied,
            Permission::Unavailable,
        ] {
            assert!(!permission.is_allowed());
        }
    }

    #[test]
    fn a_click_wakes_the_callback_and_take_clicks_drains_raw_identifiers() {
        let _guard = click_test_lock();
        reset_click_state();
        let notifications = Notifications::with_poster(UnavailablePoster);
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        notifications.set_wake(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));

        notifications.simulate_click("meeting-shield.reminder.standup-2026-09-14");
        notifications.simulate_click("meeting-shield.reminder.design-review-2026-09-14");

        assert_eq!(wakes.load(Ordering::SeqCst), 2, "one wake per click");
        assert_eq!(
            notifications.take_clicks(),
            [
                "meeting-shield.reminder.standup-2026-09-14".to_string(),
                "meeting-shield.reminder.design-review-2026-09-14".to_string(),
            ],
            "raw identifiers, oldest first"
        );
        assert!(
            notifications.take_clicks().is_empty(),
            "a second take is empty"
        );
    }

    #[test]
    fn a_click_before_the_wake_is_buffered_and_not_lost() {
        let _guard = click_test_lock();
        reset_click_state();
        let notifications = Notifications::with_poster(UnavailablePoster);

        notifications.simulate_click("click-before-wake");

        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        notifications.set_wake(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));

        assert_eq!(
            wakes.load(Ordering::SeqCst),
            0,
            "a wake is not called retroactively"
        );
        assert_eq!(
            notifications.take_clicks(),
            ["click-before-wake".to_string()],
            "the buffered click is still delivered"
        );
    }

    #[test]
    fn a_new_wake_replaces_the_previous_one() {
        let _guard = click_test_lock();
        reset_click_state();
        let notifications = Notifications::with_poster(UnavailablePoster);

        let first = Arc::new(AtomicUsize::new(0));
        let first_counter = first.clone();
        notifications.set_wake(Arc::new(move || {
            first_counter.fetch_add(1, Ordering::SeqCst);
        }));

        let second = Arc::new(AtomicUsize::new(0));
        let second_counter = second.clone();
        notifications.set_wake(Arc::new(move || {
            second_counter.fetch_add(1, Ordering::SeqCst);
        }));

        notifications.simulate_click("click-after-replacement");

        assert_eq!(first.load(Ordering::SeqCst), 0, "the old wake is replaced");
        assert_eq!(second.load(Ordering::SeqCst), 1, "the new wake fires");
        assert_eq!(
            notifications.take_clicks(),
            ["click-after-replacement".to_string()]
        );
    }

    #[test]
    fn the_legacy_handler_receives_the_system_click() {
        let _guard = click_test_lock();
        reset_click_state();
        let system = Notifications::system();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let target = seen.clone();
        on_click(move |id| target.lock().unwrap().push(id.to_string()));

        system.simulate_click("legacy-id");

        assert_eq!(*seen.lock().unwrap(), ["legacy-id".to_string()]);
        assert_eq!(system.take_clicks(), ["legacy-id".to_string()]);
    }

    #[test]
    fn two_injected_notifications_do_not_share_clicks_or_wakes() {
        let _guard = click_test_lock();
        reset_click_state();
        let first = Notifications::with_poster(UnavailablePoster);
        let second = Notifications::with_poster(UnavailablePoster);

        let first_wakes = Arc::new(AtomicUsize::new(0));
        let first_counter = first_wakes.clone();
        first.set_wake(Arc::new(move || {
            first_counter.fetch_add(1, Ordering::SeqCst);
        }));
        let second_wakes = Arc::new(AtomicUsize::new(0));
        let second_counter = second_wakes.clone();
        second.set_wake(Arc::new(move || {
            second_counter.fetch_add(1, Ordering::SeqCst);
        }));

        first.simulate_click("first-only");

        assert_eq!(first_wakes.load(Ordering::SeqCst), 1, "the owner wakes");
        assert_eq!(
            second_wakes.load(Ordering::SeqCst),
            0,
            "the other instance does not wake"
        );
        assert_eq!(first.take_clicks(), ["first-only".to_string()]);
        assert!(
            second.take_clicks().is_empty(),
            "the other instance does not consume the click"
        );

        second.simulate_click("second-only");

        assert_eq!(
            first_wakes.load(Ordering::SeqCst),
            1,
            "the first wake does not fire for the second instance"
        );
        assert_eq!(second_wakes.load(Ordering::SeqCst), 1, "the owner wakes");
        assert!(first.take_clicks().is_empty());
        assert_eq!(second.take_clicks(), ["second-only".to_string()]);
    }

    #[test]
    fn only_the_system_backend_registers_the_click_handler() {
        let _guard = click_test_lock();
        reset_click_state();

        let first = Notifications::with_poster(UnavailablePoster);
        first.set_wake(Arc::new(|| {}));
        let second = Notifications::with_poster(UnavailablePoster);
        second.set_wake(Arc::new(|| {}));
        on_click(|_| {});

        assert_eq!(
            click_install_count(),
            0,
            "an injected backend installs no OS handler"
        );

        let system = Notifications::system();
        system.set_wake(Arc::new(|| {}));
        assert_eq!(
            click_install_count(),
            1,
            "the system backend installs the one OS handler"
        );

        let again = Notifications::system();
        again.set_wake(Arc::new(|| {}));
        assert_eq!(
            click_install_count(),
            1,
            "a second system backend reuses it"
        );
    }
}
