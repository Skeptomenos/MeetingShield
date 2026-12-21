//! Side-effect-free substitutes for every native service.
//!
//! A preview, demo or parity run must never open a browser, play a sound, register a login item,
//! post a notification or touch a real window. These types implement the same traits as the real
//! services and only record what would have happened, so the isolation is a property of the type
//! the runtime was given rather than a flag checked deep inside a service.
//!
//! ```ignore
//! let env = preview::Environment::new();
//! let result = browser::present(&env, url, &selection, true);
//! assert_eq!(env.recorder().events(), ["open -b com.google.Chrome https://…"]);
//! ```
//!
//! Rules for integration:
//!
//! - A preview runtime passes [`Environment`], [`Runner`], [`Surface`], [`Poster`] and
//!   [`LoginItem`]. It never constructs [`browser::Mac`], [`exec::SystemRunner`],
//!   [`login::Mac`] or [`tray::Handle`].
//! - The real types stay explicit: there is no ambient default that a preview reaches by
//!   accident.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::browser::{self, Browser, LaunchError};
use super::exec::Output;
use super::fallback;
use super::login::{self, Error as LoginError, State as LoginState};
use super::notifications::{self, MeetingNotification, Permission, PermissionCallback};

/// Locks a preview mutex, recovering the value if a panicking test poisoned it.
///
/// A preview never reaches the host, so a poisoned lock is evidence, not a second failure:
/// recovering keeps the recording usable without an `unwrap` in shipped code.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records what a service would have done, in order.
#[derive(Debug, Default)]
pub struct Recorder {
    events: Mutex<Vec<String>>,
}

impl Recorder {
    pub fn new() -> Self {
        Self::default()
    }

    fn record(&self, event: impl Into<String>) {
        lock(&self.events).push(event.into());
    }

    /// Everything recorded so far, in order.
    pub fn events(&self) -> Vec<String> {
        lock(&self.events).clone()
    }

    /// Takes the recorded events, leaving the recorder empty.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.events))
    }

    /// Whether any recorded event contains `needle`.
    pub fn contains(&self, needle: &str) -> bool {
        lock(&self.events)
            .iter()
            .any(|event| event.contains(needle))
    }
}

/// A process runner that starts nothing.
#[derive(Debug, Default)]
pub struct Runner {
    recorder: Recorder,
    outputs: Mutex<HashMap<String, Output>>,
}

impl Runner {
    pub fn new() -> Self {
        Self::default()
    }

    /// The result `run` reports for `program`.
    pub fn with_output(self, program: impl Into<String>, output: Output) -> Self {
        lock(&self.outputs).insert(program.into(), output);
        self
    }

    pub fn recorder(&self) -> &Recorder {
        &self.recorder
    }
}

impl super::exec::Runner for Runner {
    fn run(&self, program: &str, args: &[String]) -> io::Result<Output> {
        self.recorder.record(
            format!("run {program} {}", args.join(" "))
                .trim_end()
                .to_owned(),
        );
        Ok(lock(&self.outputs).get(program).cloned().unwrap_or(Output {
            success: true,
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }))
    }

    fn spawn_detached(&self, program: &str, args: &[String]) -> io::Result<()> {
        self.recorder.record(
            format!("spawn {program} {}", args.join(" "))
                .trim_end()
                .to_owned(),
        );
        Ok(())
    }
}

/// A browser environment that reads nothing from the host and opens nothing.
#[derive(Debug, Default)]
pub struct Environment {
    recorder: Recorder,
    home: PathBuf,
    directories: Mutex<HashMap<PathBuf, Vec<String>>>,
    files: Mutex<HashMap<PathBuf, String>>,
    executables: Mutex<HashMap<Browser, PathBuf>>,
}

impl Environment {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_home(self, home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            ..self
        }
    }

    /// Adds a directory listing, for profile discovery.
    pub fn with_directory(self, path: impl Into<PathBuf>, entries: &[&str]) -> Self {
        lock(&self.directories).insert(
            path.into(),
            entries.iter().map(|entry| (*entry).to_owned()).collect(),
        );
        self
    }

    /// Adds a file body, for `Preferences`.
    pub fn with_file(self, path: impl Into<PathBuf>, body: impl Into<String>) -> Self {
        lock(&self.files).insert(path.into(), body.into());
        self
    }

    /// Makes a browser look installed.
    pub fn with_executable(self, browser: Browser, path: impl Into<PathBuf>) -> Self {
        lock(&self.executables).insert(browser, path.into());
        self
    }

    pub fn recorder(&self) -> &Recorder {
        &self.recorder
    }
}

impl browser::Environment for Environment {
    fn home(&self) -> PathBuf {
        self.home.clone()
    }

    fn list(&self, directory: &Path) -> io::Result<Vec<String>> {
        lock(&self.directories)
            .get(directory)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "preview: no directory"))
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        lock(&self.files)
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "preview: no file"))
    }

    fn executable(&self, browser: Browser) -> Option<PathBuf> {
        lock(&self.executables).get(&browser).cloned()
    }

    fn open_url(&self, url: &str) -> Result<(), LaunchError> {
        self.recorder.record(format!("open {url}"));
        Ok(())
    }

    fn open_url_with(&self, bundle_id: &str, url: &str) -> Result<(), LaunchError> {
        self.recorder.record(format!("open -b {bundle_id} {url}"));
        Ok(())
    }

    fn spawn(&self, executable: &Path, args: &[String]) -> Result<(), LaunchError> {
        self.recorder
            .record(format!("spawn {} {}", executable.display(), args.join(" ")));
        Ok(())
    }
}

/// A fallback-strip surface that shows nothing.
#[derive(Debug, Default)]
pub struct Surface {
    recorder: Recorder,
}

impl Surface {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn recorder(&self) -> &Recorder {
        &self.recorder
    }
}

impl fallback::Surface for Surface {
    fn present_surface(&self) {
        self.recorder.record("fallback show");
    }

    fn hide_surface(&self) {
        self.recorder.record("fallback hide");
    }

    fn apply_level(&self, above_alerts: bool) {
        self.recorder.record(if above_alerts {
            "fallback level above-alerts"
        } else {
            "fallback level floating"
        });
    }
}

/// A notification backend that keeps notifications in memory.
#[derive(Debug)]
pub struct Poster {
    recorder: Recorder,
    permission: Mutex<Permission>,
    delivered: Mutex<Vec<MeetingNotification>>,
}

impl Default for Poster {
    fn default() -> Self {
        Self {
            recorder: Recorder::new(),
            permission: Mutex::new(Permission::Allowed),
            delivered: Mutex::new(Vec::new()),
        }
    }
}

impl Poster {
    /// A backend whose system permission is `permission`.
    pub fn with_permission(permission: Permission) -> Self {
        Self {
            permission: Mutex::new(permission),
            ..Self::default()
        }
    }

    pub fn recorder(&self) -> &Recorder {
        &self.recorder
    }

    /// The notifications the app asked to post.
    pub fn delivered(&self) -> Vec<MeetingNotification> {
        lock(&self.delivered).clone()
    }
}

impl notifications::Poster for Poster {
    fn permission(&self, callback: PermissionCallback) {
        callback(*lock(&self.permission));
    }

    fn request_permission(&self, sound: bool, callback: PermissionCallback) {
        self.recorder
            .record(format!("request permission sound={sound}"));
        callback(*lock(&self.permission));
    }

    fn post(&self, notification: &MeetingNotification) -> bool {
        self.recorder.record(format!("post {}", notification.id));
        if *lock(&self.permission) != Permission::Allowed {
            return false;
        }
        lock(&self.delivered).push(notification.clone());
        true
    }

    fn remove(&self, ids: &[String]) {
        self.recorder.record(format!("remove {}", ids.join(",")));
    }
}

/// A login-item service that changes nothing on the host.
#[derive(Debug)]
pub struct LoginItem {
    state: Mutex<LoginState>,
    recorder: Recorder,
}

impl Default for LoginItem {
    fn default() -> Self {
        Self {
            state: Mutex::new(LoginState::Disabled),
            recorder: Recorder::new(),
        }
    }
}

impl LoginItem {
    pub fn with_state(state: LoginState) -> Self {
        Self {
            state: Mutex::new(state),
            ..Self::default()
        }
    }

    pub fn recorder(&self) -> &Recorder {
        &self.recorder
    }
}

impl login::Service for LoginItem {
    fn state(&self) -> LoginState {
        *lock(&self.state)
    }

    fn set_enabled(&self, enabled: bool) -> Result<LoginState, LoginError> {
        self.recorder.record(format!("login item set {enabled}"));
        let next = if enabled {
            LoginState::Enabled
        } else {
            LoginState::Disabled
        };
        *lock(&self.state) = next;
        Ok(next)
    }

    fn open_settings(&self) -> Result<(), LoginError> {
        self.recorder.record("login item settings");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::browser::Selection;
    use crate::native::login::Service as _;
    use crate::native::notifications::DeliveryError;
    use std::time::{Duration, Instant};

    const MEET: &str = "https://meet.google.com/abc-defg-hij";

    #[test]
    fn service_entry_points_accept_boxed_capabilities() {
        // The production runtime holds `Box<dyn …>` capabilities; the services take `&dyn`, so
        // this compiles and runs against preview types without touching the host.
        let environment: Box<dyn browser::Environment + Send + Sync> =
            Box::new(Environment::new().with_home("/Users/preview"));
        let selection = Selection {
            browser: Browser::SystemDefault,
            profile_id: None,
        };
        let presentation = browser::present(environment.as_ref(), MEET, &selection, false);
        assert!(!presentation.is_failure());
        assert_eq!(presentation.opened_in, "System Default");

        let runner: Box<dyn super::super::exec::Runner> = Box::new(Runner::new());
        super::super::sound::play_alert(runner.as_ref()).unwrap();
    }

    #[test]
    fn a_preview_join_records_instead_of_opening() {
        let environment = Environment::new()
            .with_home("/Users/preview")
            .with_directory(
                PathBuf::from("/Users/preview/Library/Application Support/Google/Chrome"),
                &["Default"],
            )
            .with_executable(
                Browser::Chrome,
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            );

        let presentation = browser::present(
            &environment,
            MEET,
            &Selection {
                browser: Browser::Chrome,
                profile_id: Some("Default".to_owned()),
            },
            true,
        );

        assert!(!presentation.is_failure());
        assert_eq!(
            environment.recorder().events(),
            [format!(
                "spawn /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --profile-directory=Default {MEET}"
            )]
        );
    }

    #[test]
    fn a_preview_runner_never_starts_a_process() {
        let runner = Runner::new();

        super::super::sound::play_alert(&runner).unwrap();

        assert_eq!(
            runner.recorder().events(),
            ["spawn /usr/bin/afplay /System/Library/Sounds/Glass.aiff"]
        );
    }

    #[test]
    fn a_preview_notification_stays_in_memory() {
        let poster = Poster::default();
        let reminder = MeetingNotification::new("reminder-1", "Design review");

        assert!(notifications::Poster::post(&poster, &reminder));

        assert_eq!(poster.delivered(), [reminder]);
        assert_eq!(poster.recorder().events(), ["post reminder-1"]);
    }

    #[test]
    fn a_preview_login_item_toggles_only_its_own_state() {
        let item = LoginItem::default();

        assert_eq!(item.set_enabled(true), Ok(LoginState::Enabled));
        assert!(item.state().is_enabled());
        assert_eq!(item.recorder().events(), ["login item set true"]);
    }

    #[test]
    fn the_fallback_timer_runs_on_synthetic_time_against_a_preview_surface() {
        let mut window = fallback::Window::new(Surface::new());
        let start = Instant::now();

        window.present(start);
        assert_eq!(
            window.tick(start + Duration::from_secs(9)),
            fallback::Tick::Waiting
        );

        window.reopen(start + Duration::from_secs(9));
        assert_eq!(
            window.tick(start + fallback::TIMEOUT),
            fallback::Tick::Waiting,
            "reopening restarts the ten seconds"
        );

        window.set_above_alerts(true);
        assert_eq!(
            window.tick(start + Duration::from_secs(18)),
            fallback::Tick::Waiting
        );
        assert_eq!(
            window.tick(start + Duration::from_secs(19)),
            fallback::Tick::Expired
        );

        assert_eq!(
            window.into_surface().recorder().events(),
            [
                "fallback level floating",
                "fallback show",
                "fallback show",
                "fallback level above-alerts",
                "fallback hide",
            ]
        );
    }

    #[test]
    fn a_preview_poster_records_permission_requests() {
        let poster = Poster::with_permission(Permission::NotDetermined);
        let seen = std::sync::Arc::new(Mutex::new(None));
        let target = seen.clone();

        notifications::Poster::request_permission(
            &poster,
            true,
            Box::new(move |permission| {
                *target.lock().unwrap() = Some(permission);
            }),
        );

        assert_eq!(*seen.lock().unwrap(), Some(Permission::NotDetermined));
        assert_eq!(
            poster.recorder().events(),
            ["request permission sound=true"]
        );
    }

    #[test]
    fn a_preview_poster_posts_only_when_allowed() {
        let cases = [
            (Permission::Allowed, true, 1),
            (Permission::Provisional, false, 0),
            (Permission::NotDetermined, false, 0),
            (Permission::Denied, false, 0),
            (Permission::Unavailable, false, 0),
        ];

        for (permission, accepted, delivered) in cases {
            let poster = Poster::with_permission(permission);
            let reminder = MeetingNotification::new("reminder-1", "Design review");

            assert_eq!(
                notifications::Poster::post(&poster, &reminder),
                accepted,
                "{permission:?}"
            );
            assert_eq!(poster.delivered().len(), delivered, "{permission:?}");
        }
    }

    #[test]
    fn a_refused_delivery_is_typed() {
        let notifications = notifications::Notifications::with_poster(Poster::with_permission(
            Permission::Unavailable,
        ));

        assert_eq!(
            notifications.deliver(&MeetingNotification::new("reminder-1", "Design review")),
            Err(DeliveryError::Refused)
        );
    }

    #[test]
    fn every_permission_but_allowed_refuses_delivery() {
        for permission in [
            Permission::Provisional,
            Permission::NotDetermined,
            Permission::Denied,
            Permission::Unavailable,
        ] {
            let notifications =
                notifications::Notifications::with_poster(Poster::with_permission(permission));
            assert_eq!(
                notifications.deliver(&MeetingNotification::new("reminder-1", "Design review")),
                Err(DeliveryError::Refused),
                "{permission:?}"
            );
        }
    }
}
