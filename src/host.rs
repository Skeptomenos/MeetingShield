//! The host: the executable's launch mode, app lifetime and window, tray, wake and overlay wiring.
//!
//! Ownership: the Host worker owns this file, `src/host/` and `src/main.rs`. The production
//! runtime ([`meeting_shield::production`]), `shell`, `state` and `ui` belong to Integration;
//! this module only decides *when* a surface is shown and *which* native object carries it.
//!
//! # Two launches, one executable
//!
//! - [`Mode::Production`] (the default): a menu-bar accessory app. It starts from
//!   [`meeting_shield::production::initial`] — the real engine, storage and scheduler, with no
//!   synthetic meeting — and advances through [`meeting_shield::production::poll`]. Every effect
//!   the startup queued is carried by that poll; the host neither clears nor reorders them.
//! - [`Mode::Demo`] (`--demo`, and any Rune tooling or devtools argument): synthetic state
//!   through [`demo_initial`] and [`shell::poll_demo`]. It builds no tray, no login item, no
//!   browser or Google client. Only `--demo --fullscreen-alert` creates a single synthetic
//!   display overlay (Escape quits). A scoped request a demo click queues
//!   is dropped before any service could see it.
//!
//! Tooling wins over production on purpose. A snapshot, a scene or a devtools flag drives and
//! renders the app, so it must never be pointed at the real runtime: sample state is the safe
//! side of that choice, and `--demo` names it explicitly.
//!
//! Nothing here runs in a test: the pure policy in [`window`] and [`tray`], the display plan in
//! [`overlays`] and the wake policy in [`power`] are tested, and the live objects are only
//! reachable from [`launch`].
//!
//! # What the host does not do
//!
//! No authentication, no Keychain, no installer and no user-data read here. Tests never call
//! [`launch`], [`tray::install`], [`overlays::present`] or [`power::hook`].

mod overlays;
mod popover;
mod power;
mod runtime_check;
mod tray;
mod window;

use std::cell::RefCell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use meeting_shield::demo;
use meeting_shield::native;
use meeting_shield::production;
use meeting_shield::shell;
use meeting_shield::state::{ClientCommand, Effect, State, Surface};
use meeting_shield::ui;
use rune::{App, AppHandle, AppSpec};

/// A named state `--scene` renders, in the shape Rune's `AppSpec` takes.
pub type Scene = (&'static str, fn(&mut State));

/// How this launch runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Synthetic state; the only mode that may show sample data.
    Demo { surface: Surface },
    /// The real engine, storage and scheduler.
    Production { surface: Surface },
}

impl Mode {
    /// Reads the launch mode from arguments.
    ///
    /// `--demo`, `--production`, `--surface`/`--window` and their `=` forms belong to this app.
    /// Every other argument that starts with `--` is a Rune tooling or devtools flag, and any of
    /// them selects the synthetic launch; a positional value (a snapshot path, say) is ignored.
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Self {
        let args: Vec<String> = args.into_iter().collect();
        let mut surface = Surface::Agenda;
        let mut sample = false;
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "--demo" => sample = true,
                // Accepted so an explicit production launch reads like the default.
                "--production" => {}
                "--surface" | "--window" => {
                    if let Some(name) = args.get(index + 1)
                        && !name.starts_with("--")
                    {
                        if let Some(parsed) = Surface::from_name(name) {
                            surface = parsed;
                        }
                        index += 1;
                    }
                }
                other => {
                    if let Some(name) = other
                        .strip_prefix("--surface=")
                        .or_else(|| other.strip_prefix("--window="))
                    {
                        if let Some(parsed) = Surface::from_name(name) {
                            surface = parsed;
                        }
                    } else if other.starts_with("--") {
                        // A tooling or devtools flag: never drive the real runtime with it.
                        sample = true;
                    }
                }
            }
            index += 1;
        }
        if sample {
            Self::Demo { surface }
        } else {
            Self::Production { surface }
        }
    }

    /// The surface this launch opens on.
    pub fn surface(self) -> Surface {
        match self {
            Self::Demo { surface } | Self::Production { surface } => surface,
        }
    }

    /// True for the synthetic launch; the only mode that renders or acts on sample data.
    pub fn is_demo(self) -> bool {
        matches!(self, Self::Demo { .. })
    }
}

/// The launch mode, for Rune's `poll`, which cannot capture it.
static MODE: OnceLock<Mode> = OnceLock::new();

type TrayInstaller = fn(AppHandle<State>) -> bool;

thread_local! {
    /// The running app, for the tray, the overlays and the scheduled wakes.
    static HANDLE: RefCell<Option<AppHandle<State>>> = const { RefCell::new(None) };
    /// What the host last presented, so transitions are computed once.
    static LAST: RefCell<Option<window::Shown>> = const { RefCell::new(None) };
    static SETTINGS_REQUEST: RefCell<window::SettingsRequest> = RefCell::default();
    static INSTALL_TRAY: std::cell::Cell<Option<TrayInstaller>> = const { std::cell::Cell::new(None) };
    static DEMO_SURFACE: std::cell::Cell<Option<Surface>> = const { std::cell::Cell::new(None) };
    static DEMO_TICK: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    /// The pause after a wake in which a new alert stays closed.
    static GRACE: RefCell<native::system::WakeGrace> = RefCell::new(native::system::WakeGrace::new());
}

/// Wake keys this host owns, so a re-arm replaces a deadline instead of adding one.
mod wake {
    /// The engine's next reminder, meeting start or meeting end.
    pub const REMINDER: rune::WakeKey = rune::WakeKey::new(1);
    /// The end of the wake grace window.
    pub const GRACE: rune::WakeKey = rune::WakeKey::new(2);
    /// The join strip's exact expiry.
    pub const STRIP_EXPIRY: rune::WakeKey = rune::WakeKey::new(3);
    /// The join strip's next whole-second countdown tick.
    pub const STRIP_TICK: rune::WakeKey = rune::WakeKey::new(4);
    pub const ORBIT: rune::WakeKey = rune::WakeKey::new(5);
    /// The local midnight when the menu bar date icon changes.
    pub const TRAY_DAY: rune::WakeKey = rune::WakeKey::new(6);
}

/// The state a production launch starts from.
///
/// The runtime owns the start: it restores local settings, the catalogue and reminder state and
/// queues whatever a first sync asks for. The host only moves the launch surface when the person
/// asked for one other than the agenda, and it never clears the queue.
pub fn production_initial(surface: Surface) -> State {
    let mut state = production::initial();
    if surface != Surface::Agenda {
        state.surface = surface;
    }
    state
}

/// The demo state a synthetic launch opens on.
pub fn demo_initial(surface: Surface) -> State {
    demo_initial_at(surface, Local::now())
}

fn demo_initial_at(surface: Surface, launched_at: DateTime<Local>) -> State {
    if surface == Surface::Migration {
        return demo::migration_preview();
    }
    let mut state = demo::state();
    // The sample events are minute-aligned, but UI timers start at launch.
    state.now = launched_at;
    if surface == Surface::Fallback {
        for strip in demo::fallbacks() {
            state.show_fallback(strip);
        }
    }
    state.surface = surface;
    state.effects.clear();
    state
}

/// The demo clock: synthetic state through the demo services only.
pub fn demo_poll(state: &mut State, now: DateTime<Local>) -> bool {
    // A demo click can queue a scoped sign-in. No client runs in this launch, so the request
    // is dropped and its row returns to idle instead of showing an attempt that never ends.
    let dropped = drop_demo_client_requests(state);
    shell::poll_demo(state, now) || dropped
}

/// Ends the client attempts a demo interaction queued, without a client.
///
/// The demo has no credential and no provider, so a scoped request can never run there. The
/// host discards it and returns the exact waiting row to idle. Production drains the same queue
/// in its runtime, so only a demo launch reaches this.
fn drop_demo_client_requests(state: &mut State) -> bool {
    let mut changed = false;
    for command in state.take_client_commands() {
        let Some((client, instance)) = demo_command_target(&command) else {
            continue;
        };
        let Some(row) = state.google_client_mut(client) else {
            continue;
        };
        if row.instance == instance && (row.connecting || row.attempt.is_some()) {
            row.connecting = false;
            row.attempt = None;
            changed = true;
        }
    }
    changed
}

/// The exact row one queued request names; `None` for a global import.
fn demo_command_target(command: &ClientCommand) -> Option<(&str, u64)> {
    match command {
        ClientCommand::Connect {
            client, instance, ..
        }
        | ClientCommand::Cancel {
            client, instance, ..
        }
        | ClientCommand::Remove {
            client, instance, ..
        } => Some((client, *instance)),
        ClientCommand::Import { target } => target
            .as_ref()
            .map(|(client, instance)| (client.as_str(), *instance)),
    }
}

// Only an explicit interactive demo can cover the desktop. Tooling, including
// snapshots of the same scene, keeps its normal launch path.
fn fullscreen_requested(args: &[String]) -> bool {
    let mut demo = false;
    let mut fullscreen = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--demo" => demo = true,
            "--fullscreen-alert" => fullscreen = true,
            "--surface" if args.next() == Some("alert") => {}
            "--scene" if args.next() == Some("alert-timeline") => {}
            "--surface=alert" | "--scene=alert-timeline" => {}
            _ => return false,
        }
    }
    demo && fullscreen
}

fn fullscreen_demo(
    displays: &[rune::Display],
    scenes: &'static [Scene],
) -> Option<rune::WindowSpec<State>> {
    let display = overlays::strip_display(displays)?;
    let mut spec = app_spec(Surface::Alert, scenes);
    spec.on_key = Some(fullscreen_key);
    spec.poll = Some(|state, _, tx| {
        let changed = interactive_demo_poll(state, Instant::now());
        arm_demo_wakes(state, tx);
        changed
    });
    let app = spec.with_state(demo::timeline());
    Some(rune::WindowSpec::from_app("alert", app).options(overlays::alert_options(display)))
}

fn fullscreen_key(state: &mut State, event: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    if event.key == rune::Key::Escape {
        tx.quit();
        return true;
    }
    state.surface == Surface::Alert && overlays::alert_key(state, event, tx)
}

/// Launches the app for `mode`.
pub fn launch(mode: Mode, scenes: &'static [Scene]) {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let Some(result) = runtime_check::run_if_requested(&args) {
        if result == std::process::ExitCode::FAILURE {
            std::process::exit(1);
        }
        return;
    }
    let _ = MODE.set(mode);
    #[cfg(target_os = "macos")]
    rune::prewarm_gpu();
    let surface = mode.surface();
    if mode.is_demo() {
        if !rune::is_headless() && fullscreen_requested(&args) {
            rune::run_windows(move |displays| fullscreen_demo(displays, scenes));
            return;
        }
        let app = demo_app(surface, scenes);
        if surface == Surface::Fallback {
            HANDLE.with(|slot| *slot.borrow_mut() = Some(app.handle()));
        }
        app.run();
    } else {
        production_app(surface, scenes).run();
    }
}

fn app_spec(surface: Surface, scenes: &'static [Scene]) -> AppSpec<State> {
    let mut spec = AppSpec {
        scenes,
        poll: Some(poll_entry),
        on_key: Some(|state, event, tx| {
            state.surface == Surface::Alert && overlays::alert_key(state, event, tx)
        }),
        ..AppSpec::without_init(window_title(surface), surface.size(), ui::app_view)
    };
    // Both the agenda and the join strip are smaller than Rune's default minimum.
    if matches!(surface, Surface::Agenda | Surface::Fallback) {
        spec.min_size = Some(surface.size());
    }
    spec
}

fn window_title(surface: Surface) -> &'static str {
    match surface {
        Surface::Settings => "Meeting Shield – Einstellungen",
        Surface::Alert => "Meeting Shield – Erinnerung",
        Surface::Fallback => "Meeting Shield – Beitritt",
        Surface::Agenda | Surface::Migration => surface.title(),
    }
}

fn settings_chrome() -> rune::Chrome {
    rune::Chrome {
        full_size_content: true,
        traffic_lights: Some((24., 20.)),
        drag_regions: false,
    }
}

/// The demo launch: one window, the demo clock, no native service.
fn demo_app(surface: Surface, scenes: &'static [Scene]) -> App<State> {
    DEMO_SURFACE.set(Some(surface));
    let mut spec = app_spec(surface, scenes);
    // Keep the noon fixture on its synthetic clock during headless capture.
    let args: Vec<_> = std::env::args_os().collect();
    if args.iter().any(|arg| arg == "--snap")
        && args
            .windows(2)
            .any(|pair| pair[0] == "--scene" && pair[1] == "alert-timeline")
    {
        spec.poll = None;
    }
    let app = spec.with_state(demo_initial(surface));
    if surface == Surface::Settings {
        app.chrome(settings_chrome())
    } else {
        app
    }
}

fn request_settings(app: &AppHandle<State>) {
    SETTINGS_REQUEST.with_borrow_mut(window::SettingsRequest::request);
    app.wake();
}

fn accessory(app: App<State>, install: TrayInstaller) -> App<State> {
    let handle = app.handle();
    HANDLE.replace(Some(handle));
    // A windowless app polls before it has a first frame. Waiting for
    // on_ready here would leave the tray unavailable until the first open.
    INSTALL_TRAY.set(Some(install));
    app.chrome(settings_chrome())
        .accessory()
        .windowless()
        .on_reopen(|_, _, _| {
            // Accessory apps have no default reopen. An already visible
            // window may still be behind another app or on a hidden desktop.
            with_handle(request_settings);
            true
        })
        .on_close(|state, _| window::close_primary(state))
}

fn production_primary(surface: Surface, scenes: &'static [Scene], state: State) -> App<State> {
    // The primary window is reserved for settings and migration. The tray owns a
    // separate transient panel, so its dimensions never leak into this window.
    let primary = if surface == Surface::Migration {
        surface
    } else {
        Surface::Settings
    };
    let app = app_spec(primary, scenes).with_state(state);
    meeting_shield::settings::install_diagnostic_export(app.handle());
    app
}

/// The production launch: a menu-bar accessory app whose window opens from the tray.
fn production_app(surface: Surface, scenes: &'static [Scene]) -> App<State> {
    let app = production_primary(surface, scenes, production_initial(surface));
    let completion = app.handle();
    production::set_sync_wake(std::sync::Arc::new(move || completion.wake()));
    accessory(app, tray::install)
        .on_power(power::hook)
        .on_clock_change(tray::clock_changed)
        .on_displays(overlays::displays_changed)
}

/// Rune's poll, for both launches.
fn poll_entry(state: &mut State, _seconds: f64, tx: &mut rune::Tx) -> bool {
    let mode = MODE.get().copied().unwrap_or(Mode::Production {
        surface: Surface::Agenda,
    });
    // Take the click before the runtime drains effects. Opening the pane does
    // not ask for notification permission or touch the configured browser.
    let open_settings = take_notification_settings(mode, state);
    let headless_demo = mode.is_demo() && rune::is_headless();
    let mut changed = if headless_demo {
        demo_poll(state, Local::now())
    } else {
        poll_once(mode, state)
    };
    if open_settings && !cfg!(test) && rune_notify::open_settings().is_err() {
        state.warnings.status =
            Some("Mitteilungseinstellungen konnten nicht geöffnet werden.".into());
        changed = true;
    }
    // A standalone strip has no parent window. End its demo when the final
    // result closes instead of painting a full agenda into the strip.
    if matches!(
        mode,
        Mode::Demo {
            surface: Surface::Fallback
        }
    ) && state.fallbacks.is_empty()
    {
        with_handle(|app| app.quit());
        return false;
    }
    if mode.is_demo()
        && matches!(state.surface, Surface::Agenda | Surface::Settings)
        && DEMO_SURFACE.replace(Some(state.surface)) != Some(state.surface)
    {
        tx.set_title(window_title(state.surface));
        tx.set_window_size_limits(Some(state.surface.size()), None);
        tx.resize_window_instant(state.surface.size());
    }
    // Every turn arms its own deadlines, in either launch and whether or not this turn changed
    // anything: an idle app is exactly when a reminder or a strip's ten seconds need a turn.
    if mode.is_demo() && !headless_demo {
        arm_demo_wakes(state, tx);
    } else {
        arm_wakes(state, tx);
    }
    if !mode.is_demo() {
        // Use one timestamp so a turn straddling midnight cannot skip a day.
        let now = Local::now();
        tray::sync_icon(now);
        tx.wake_at_unix_key(
            wake::TRAY_DAY,
            tray::next_day_boundary(now).timestamp_millis(),
        );
    }
    changed
}

/// One turn of the clock, in the mode this process launched in.
///
/// Splitting the turn from the process-global mode keeps both launches directly testable.
pub fn poll_once(mode: Mode, state: &mut State) -> bool {
    match mode {
        Mode::Demo { .. } => interactive_demo_poll(state, Instant::now()),
        Mode::Production { .. } => production_poll(state),
    }
}

// Rune applies a scene after initialisation. Start at its own clock on the
// first poll and advance the existing state, including any user actions.
fn interactive_demo_poll(state: &mut State, tick: Instant) -> bool {
    let elapsed = DEMO_TICK
        .replace(Some(tick))
        .map_or(Duration::ZERO, |previous| {
            tick.saturating_duration_since(previous)
        });
    let delta = chrono::Duration::from_std(elapsed).unwrap_or_default();
    demo_poll(state, state.now + delta)
}

// A synthetic Unix deadline can already be hours in the past on the Mac.
// Relative ticks drive the demo clock without a busy loop or real services.
fn arm_demo_wakes(state: &State, tx: &mut rune::Tx) {
    let next_second = Duration::from_secs(1)
        - Duration::from_nanos(u64::from(
            state.now.timestamp_subsec_nanos() % 1_000_000_000,
        ));
    tx.wake_after_key(wake::ORBIT, next_second);
    apply_wake(
        tx,
        wake::STRIP_TICK,
        window::strip_tick_wake(state, state.now),
    );
}

fn take_notification_settings(mode: Mode, state: &mut State) -> bool {
    let mut requested = false;
    state.effects.retain(|effect| {
        if matches!(effect, Effect::OpenNotificationSettings) {
            requested = true;
            false
        } else {
            true
        }
    });
    requested && !mode.is_demo() && !state.preview.is_alert()
}

fn production_poll(state: &mut State) -> bool {
    // The settings sidebar requests an agenda; a native close just hides the window.
    let return_to_agenda = state.effects.contains(&Effect::Close(Surface::Settings));
    let changed = production::poll(state, Local::now(), grace_holds(state));
    let presented = present(state);
    if (std::mem::take(&mut state.notification.open_agenda) || return_to_agenda)
        && state.surface == Surface::Agenda
    {
        with_handle(popover::open);
    }
    changed || presented
}

/// Presents whatever the new state asks for, and returns true when it changed something.
fn present(state: &mut State) -> bool {
    if let Some(install) = INSTALL_TRAY.take()
        && let Some(app) = handle()
    {
        let available = install(app);
        SETTINGS_REQUEST.with_borrow_mut(|request| request.startup(available));
    }
    tray::sync_label(state);
    let previous = LAST.with(|slot| *slot.borrow());
    let mut next = window::desired(
        state,
        grace_holds(state),
        previous.is_some_and(|shown| shown.alert),
    );
    let focus = SETTINGS_REQUEST.with_borrow_mut(|request| request.apply(state, next));
    if focus {
        next.window = true;
    }
    if state.surface != Surface::Agenda || state.browser_failure().is_some() {
        popover::close();
    }
    let ops = window::plan(previous, next);
    LAST.with(|slot| *slot.borrow_mut() = Some(next));
    if ops.is_empty() && !focus {
        return false;
    }
    for op in ops {
        match op {
            window::Op::OpenWindow if focus => {}
            window::Op::OpenWindow => with_handle(|handle| handle.open()),
            window::Op::HideWindow => with_handle(|handle| handle.hide()),
            window::Op::PresentAlert => overlays::present(next.compact),
            window::Op::CloseAlert => overlays::close(),
            window::Op::PresentFallback => overlays::present_strip(),
            window::Op::CloseFallback => overlays::close_strip(),
        }
    }
    if focus {
        with_handle(|app| {
            app.unhide_app();
            app.open();
            app.focus();
        });
    }
    true
}

/// Drops the host's belief that the alert is on screen, so the next turn presents it again.
///
/// Used when a display change or a closed alert window leaves the presentation behind the state
/// that still holds the reminder. It never touches the state, so no meeting is dismissed by it.
pub(crate) fn forget_alert_presentation() {
    LAST.with(|slot| {
        if let Some(shown) = slot.borrow_mut().as_mut() {
            shown.alert = false;
        }
    });
}

fn with_handle(op: impl FnOnce(&AppHandle<State>)) {
    HANDLE.with(|slot| {
        if let Some(handle) = slot.borrow().as_ref() {
            op(handle);
        }
    });
}

fn handle() -> Option<AppHandle<State>> {
    HANDLE.with(|slot| slot.borrow().clone())
}

fn grace_active() -> bool {
    GRACE.with(|grace| grace.borrow().is_active(Instant::now()))
}

/// Whether a new alert is held back right now.
///
/// The pause is a setting as well as a wake: turning "wake grace" off ends the suppression the
/// moment it is switched, instead of leaving a meeting unheard until the window runs out.
fn grace_holds(state: &State) -> bool {
    state.settings.wake_grace && grace_active()
}

fn enter_grace() {
    GRACE.with(|grace| grace.borrow_mut().enter(Instant::now()));
}

/// Arms one turn at the instant the engine next has to act.
///
/// A menu-bar app rests between turns, so the reminder pipeline cannot rely on frames. The
/// deadline is wall-clock time, so Rune re-evaluates it after a sleep, a wake or a clock change —
/// exactly the moments a reminder can come due — without the host polling for them.
fn arm_reminder_wake(state: &State, tx: &mut rune::Tx) {
    let Some(at) = state.derived.next_action_at else {
        // The runtime merges sound repeats, reminders and refresh into this key.
        // Turning repeats off may remove the final deadline altogether.
        tx.cancel_wake(wake::REMINDER);
        return;
    };
    // The engine reports Unix seconds; Rune's wall clock takes milliseconds.
    tx.wake_at_unix_key(wake::REMINDER, at.saturating_mul(1000));
}

/// Arms every deadline this turn owns.
///
/// Used by production and headless tooling. The strip's two keys are independent:
/// the expiry ends the strip at its exact instant, and the countdown repaints it as each second
/// ends, so neither depends on the other's timing.
fn arm_wakes(state: &State, tx: &mut rune::Tx) {
    if state.orbit_active() {
        tx.wake_at_unix_key(wake::ORBIT, (Local::now().timestamp() + 1) * 1000);
    } else {
        tx.cancel_wake(wake::ORBIT);
    }
    arm_reminder_wake(state, tx);
    apply_wake(tx, wake::STRIP_EXPIRY, window::strip_expiry_wake(state));
    apply_wake(
        tx,
        wake::STRIP_TICK,
        window::strip_tick_wake(state, Local::now()),
    );
    arm_grace_wake(tx);
}

/// Applies one armed deadline under its own key.
fn apply_wake(tx: &mut rune::Tx, key: rune::WakeKey, wake: window::Wake) {
    match wake {
        window::Wake::AtUnixMillis(at) => tx.wake_at_unix_key(key, at),
        window::Wake::After(after) => tx.wake_after_key(key, after),
        window::Wake::Cancel => tx.cancel_wake(key),
    }
}

/// Arms one turn for the end of the grace window, while it is still running.
///
/// The window is measured on the monotonic clock, so it is armed the same way.
fn arm_grace_wake(tx: &mut rune::Tx) {
    let remaining = GRACE.with(|grace| grace.borrow().remaining(Instant::now()));
    if let Some(remaining) = remaining {
        tx.wake_after_key(wake::GRACE, remaining + Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_shield::state::{BrowserKind, Settings};

    #[test]
    fn only_production_registers_diagnostic_export_and_only_a_click_requests_save() {
        let surface = Surface::Settings;
        for production in [false, true] {
            let mut state = demo_initial(surface);
            state.pane = meeting_shield::state::SettingsPane::General;
            let _app = if production {
                production_primary(Surface::Agenda, &[], state.clone())
            } else {
                demo_app(surface, &[])
            };
            let mut rt =
                rune::Runtime::new(state, ui::app_view, (800., 2400.), rune::Env::new(true, 1.));
            rt.frame(0.);
            assert!(rt.file_dialog().is_none());
            assert!(rt.find("export-diagnostics").is_some());
            rt.click("export-diagnostics");
            rt.frame(0.);
            assert!(rt.state.effects.is_empty());
            if production {
                assert_eq!(
                    rt.file_dialog().map(|(kind, _)| kind),
                    Some(rune::FileDialogKind::Save)
                );
                rt.resolve_file_dialog(None).unwrap();
                rt.frame(0.);
                assert!(rt.file_dialog().is_none());
            } else {
                assert!(rt.file_dialog().is_none());
                assert!(
                    rt.state
                        .edit
                        .diagnostic_export_status
                        .as_deref()
                        .is_some_and(|s| s.contains("Demomodus"))
                );
            }
        }
    }

    #[test]
    fn windowless_first_poll_recovers_from_tray_failure_without_waiting_for_a_frame() {
        let mut state = demo::state();
        state.events.clear();
        state.refresh();
        state.surface = Surface::Agenda;
        let app = app_spec(Surface::Settings, &[]).with_state(state.clone());
        let _app = accessory(app, |_| false);
        assert!(present(&mut state));
        assert_eq!(state.surface, Surface::Settings);
        assert!(!present(&mut state), "tray setup and focus must run once");
        HANDLE.take();
        LAST.take();
    }

    #[test]
    fn a_replaced_or_cancelled_sound_deadline_cannot_wake_the_host() {
        let mut s = State::default();
        let mut tx = rune::Tx::default();
        s.derived.next_action_at = Some(15);
        arm_reminder_wake(&s, &mut tx);
        assert!(tx.has_immediate_wake_at(0., 15_000_000_000));
        s.derived.next_action_at = Some(30);
        arm_reminder_wake(&s, &mut tx);
        assert!(!tx.has_immediate_wake_at(0., 15_000_000_000));
        assert!(tx.has_immediate_wake_at(0., 30_000_000_000));
        s.derived.next_action_at = None;
        arm_reminder_wake(&s, &mut tx);
        assert!(!tx.has_arming_wakes());
    }

    #[test]
    fn notification_settings_requires_a_production_click_and_consumes_only_that_request() {
        let surface = Surface::Settings;
        for mode in [Mode::Demo { surface }, Mode::Production { surface }] {
            let mut s = demo_initial(surface);
            s.effects.push(Effect::SaveSettings);
            assert!(!take_notification_settings(mode, &mut s));
            s.dispatch(meeting_shield::state::Action::OpenNotificationSettings);
            assert_eq!(take_notification_settings(mode, &mut s), !mode.is_demo());
            assert_eq!(s.effects, [Effect::SaveSettings]);
            assert!(!take_notification_settings(mode, &mut s));
        }
    }

    #[test]
    fn narrow_surfaces_override_the_default_window_minimum() {
        for surface in [Surface::Agenda, Surface::Fallback] {
            assert_eq!(app_spec(surface, &[]).min_size, Some(surface.size()));
        }
    }

    #[test]
    fn agenda_and_settings_round_trip_without_acknowledging_a_reminder() {
        let mut state = demo_initial(Surface::Agenda);
        let due = state.derived.due.clone();
        for (key, destination) in [
            ("open-settings", Surface::Settings),
            ("settings-done", Surface::Agenda),
        ] {
            let spec = app_spec(state.surface, &[]);
            let mut rt = rune::Runtime::new(state, spec.view, spec.size, rune::Env::new(true, 2.));
            rt.frame(0.);
            rt.click(key);
            rt.frame(1. / 60.);
            assert_eq!(rt.state.surface, destination);
            assert_eq!(rt.state.derived.due, due);
            state = rt.state;
        }
        assert!(state.effects.contains(&Effect::Close(Surface::Settings)));
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn the_default_launch_is_production() {
        assert_eq!(
            Mode::from_args(args(&[])),
            Mode::Production {
                surface: Surface::Agenda
            }
        );
    }

    #[test]
    fn sample_state_needs_an_explicit_flag() {
        assert_eq!(
            Mode::from_args(args(&["--demo"])),
            Mode::Demo {
                surface: Surface::Agenda
            }
        );
        assert_eq!(
            Mode::from_args(args(&["--demo", "--surface", "fallback"])),
            Mode::Demo {
                surface: Surface::Fallback
            }
        );
    }

    #[test]
    fn no_tooling_argument_launches_production() {
        for values in [
            args(&["--scene", "alert"]),
            args(&["--snap", "out.png"]),
            args(&["--screenshot"]),
            args(&["--tree"]),
            args(&["--frames", "3"]),
            args(&["--list-scenes"]),
            args(&["--nope"]),
        ] {
            let mode = Mode::from_args(values.clone());
            assert!(mode.is_demo(), "{values:?} must not drive the real runtime");
        }
    }

    #[test]
    fn a_positional_value_is_not_a_flag() {
        // `--snap out.png`: the path is a value, and the flag already chose the demo.
        assert_eq!(
            Mode::from_args(args(&["--snap", "out.png"])).surface(),
            Surface::Agenda
        );
        assert!(Mode::from_args(args(&["--snap", "out.png"])).is_demo());
    }

    #[test]
    fn a_surface_name_is_read_in_every_form() {
        for (values, expected) in [
            (args(&["--surface", "settings"]), Surface::Settings),
            (args(&["--window", "settings"]), Surface::Settings),
            (args(&["--surface=settings"]), Surface::Settings),
            (args(&["--window=popover"]), Surface::Agenda),
        ] {
            let mode = Mode::from_args(values.clone());
            assert_eq!(mode.surface(), expected, "{values:?}");
        }
    }

    #[test]
    fn a_valueless_surface_flag_changes_nothing_but_is_not_a_name() {
        assert_eq!(
            Mode::from_args(args(&["--surface", "--demo"])),
            Mode::Demo {
                surface: Surface::Agenda
            },
            "a flag is never read as a surface name"
        );
        assert_eq!(
            Mode::from_args(args(&["--surface", "no-such-surface"])).surface(),
            Surface::Agenda
        );
    }

    #[test]
    fn an_explicit_production_flag_matches_the_default() {
        assert_eq!(
            Mode::from_args(args(&["--production"])),
            Mode::Production {
                surface: Surface::Agenda
            }
        );
    }

    #[test]
    fn the_production_start_never_carries_sample_data() {
        // The runtime's own start needs storage, so a test cannot call it; this pins the shape
        // the launch hands Rune: default state, agenda surface, nothing synthetic.
        let state = State::default();
        assert!(state.events.is_empty());
        assert!(state.accounts.is_empty());
        assert!(state.calendars.is_empty());
        assert!(state.alert.is_empty());
        assert!(state.effects.is_empty());
        assert_eq!(state.surface, Surface::Agenda);
        assert_eq!(state.settings.browser.browser, BrowserKind::SystemDefault);
        assert!(state.settings.browser.profile.is_none());
        assert!(!state.settings.has_client_configuration);
    }

    #[test]
    fn a_default_state_renders_every_surface() {
        for surface in Surface::ALL {
            let mut state = State::default();
            state.surface = surface;
            let mut rt = rune::Runtime::new(
                state,
                meeting_shield::ui::app_view,
                surface.size(),
                rune::Env::new(true, 2.0),
            );
            rt.frame(0.0);
            assert!(
                rt.elements().iter().any(|element| element.text.is_some()),
                "{surface:?} paints no text"
            );
        }
    }

    #[test]
    fn a_disconnected_state_derives_nothing() {
        let mut state = State::default();
        let before = state.now;
        state.advance(before + chrono::Duration::seconds(1));
        assert!(state.derived.agenda.is_empty());
        assert!(state.derived.due.is_empty());
        assert!(state.alert.is_empty());
    }

    #[test]
    fn fullscreen_requires_explicit_demo_and_excludes_tooling() {
        assert!(fullscreen_requested(&args(&[
            "--demo",
            "--fullscreen-alert"
        ])));
        assert!(fullscreen_requested(&args(&[
            "--demo",
            "--surface",
            "alert",
            "--scene",
            "alert-timeline",
            "--fullscreen-alert"
        ])));
        for flags in [
            &["--fullscreen-alert"][..],
            &["--demo", "--surface", "alert"],
            &["--demo", "--fullscreen-alert", "--snap", "out.png"],
            &["--demo", "--fullscreen-alert", "--list-scenes"],
            &["--demo", "--fullscreen-alert", "--production"],
            &["--demo", "--fullscreen-alert", "--scene", "agenda"],
        ] {
            assert!(!fullscreen_requested(&args(flags)));
        }
    }

    #[test]
    fn fullscreen_demo_is_one_interactive_primary_overlay_and_escape_quits() {
        let main = rune::Display {
            id: None,
            name: None,
            position: (200, 30),
            size: (3024, 1964),
            scale: 2.,
            primary: true,
        };
        let other = rune::Display {
            primary: false,
            position: (-1400, 0),
            ..main.clone()
        };
        let window = fullscreen_demo(&[other, main.clone()], crate::SCENES).unwrap();
        assert!(window.options.borderless && !window.options.click_through);
        assert_eq!(window.options.position, Some(main.position));
        assert_eq!(window.options.physical_size, Some(main.size));
        assert!(fullscreen_demo(&[], crate::SCENES).is_none());
        let mut state = demo::timeline();
        let mut tx = rune::Tx::default();
        assert!(fullscreen_key(
            &mut state,
            &rune::KeyEvent {
                key: rune::Key::Escape,
                mods: Default::default()
            },
            &mut tx
        ));
        assert_eq!(tx.cold().and_then(|c| c.shell), Some(rune::Shell::Quit));
        assert!(state.effects.is_empty());
        assert!(!state.alert.confirming_dismiss);
    }

    #[test]
    fn synthetic_time_advances_across_polls_and_expires_a_demo_strip() {
        let mut state = demo::timeline();
        let noon = state.now;
        state.show_fallback(demo::fallback());
        let initial = state.fallbacks.len();
        let start = Instant::now();
        interactive_demo_poll(&mut state, start);
        let mut tx = rune::Tx::default();
        arm_demo_wakes(&state, &mut tx);
        assert!(tx.has_arming_wakes());
        assert!(!tx.has_immediate_wake_at(0., i128::MAX));
        interactive_demo_poll(&mut state, start + Duration::from_millis(9999));
        assert_eq!(state.fallbacks.len(), initial);
        interactive_demo_poll(&mut state, start + Duration::from_secs(10));
        assert_eq!(state.now, noon + chrono::Duration::seconds(10));
        assert_eq!(state.fallbacks.len(), initial - 1);
    }

    #[test]
    fn interactive_timeline_keeps_noon_and_accepts_actions() {
        let mut state = demo_initial(Surface::Alert);
        let (_, scene) = crate::SCENES
            .iter()
            .find(|(name, _)| *name == "alert-timeline")
            .unwrap();
        scene(&mut state);
        let noon = state.now;
        poll_once(
            Mode::Demo {
                surface: Surface::Alert,
            },
            &mut state,
        );
        assert_eq!(state.now, noon);
        assert_eq!(state.surface, Surface::Alert);
        assert!(!state.alert.is_empty());
        state.dispatch(meeting_shield::state::Action::ToggleCompact);
        poll_once(
            Mode::Demo {
                surface: Surface::Alert,
            },
            &mut state,
        );
        assert!(state.alert.compact);
        assert!(state.effects.is_empty());
    }

    #[test]
    fn compact_demo_starts_with_a_full_ninety_seconds() {
        let launch = demo::now() + chrono::Duration::milliseconds(59_500);
        let mut state = demo_initial_at(Surface::Alert, launch);
        state.dispatch(meeting_shield::state::Action::ToggleCompact);
        assert_eq!(
            state.alert.compact_until,
            Some(launch + chrono::Duration::seconds(90))
        );
    }

    #[test]
    fn a_demo_strip_gets_ten_seconds_from_launch_even_late_in_the_minute() {
        let launch = demo::now() + chrono::Duration::milliseconds(59_500);
        let mut state = demo_initial_at(Surface::Fallback, launch);
        let due = state.derived.due.clone();
        demo_poll(&mut state, launch);
        assert_eq!(state.surface, Surface::Fallback);
        assert_eq!(state.fallbacks.len(), 2);
        let deadline = state.fallbacks[0].expires_at();
        assert_eq!(deadline, launch + chrono::Duration::seconds(10));
        demo_poll(&mut state, deadline - chrono::Duration::milliseconds(1));
        assert_eq!(state.fallbacks.len(), 2);
        assert!(demo_poll(&mut state, deadline));
        assert!(state.fallbacks.is_empty());
        assert_eq!(state.derived.due, due);
    }

    #[test]
    fn a_demo_start_hands_out_no_client_work() {
        let mut state = demo_initial(Surface::Settings);
        assert!(
            state
                .google_clients()
                .iter()
                .all(|row| row.ready && !row.connecting && row.attempt.is_none()),
            "the demo seeds ready rows, never a pending sign-in"
        );
        assert!(state.take_client_commands().is_empty());
    }

    #[test]
    fn a_demo_turn_ends_a_client_request_no_client_will_run() {
        use meeting_shield::state::Action;
        let mut state = demo_initial(Surface::Settings);
        let client = state
            .google_clients()
            .into_iter()
            .next()
            .expect("the demo seeds a client");
        assert!(client.ready && !client.connecting);
        state.dispatch(Action::AddAccountForClient {
            client: client.id.clone(),
            instance: client.instance,
        });
        assert!(
            state.google_clients().iter().any(|row| row.connecting),
            "the click starts exactly one attempt"
        );
        demo_poll(&mut state, Local::now());
        assert!(
            state.take_client_commands().is_empty(),
            "a demo turn leaves no client request for a service to run"
        );
        assert!(
            state
                .google_clients()
                .iter()
                .all(|row| !row.connecting && row.attempt.is_none()),
            "the demo never shows a sign-in that cannot finish"
        );
    }

    #[test]
    fn demo_state_is_still_the_demo() {
        let state = demo_initial(Surface::Agenda);
        assert!(state.next_event().is_some());
        assert!(!state.calendars.is_empty());
        assert!(state.effects.is_empty());

        let fallback = demo_initial(Surface::Fallback);
        assert_eq!(fallback.fallbacks.len(), demo::fallbacks().len());
        assert_eq!(fallback.surface, Surface::Fallback);
        let migrated = demo_initial(Surface::Migration);
        assert!(migrated.migration.is_some());
        assert!(migrated.events.iter().all(|event| event.from_cache));
    }

    #[test]
    fn a_state_with_settings_but_no_meeting_asks_for_nothing() {
        let mut state = State::default();
        state.settings = Settings::default();
        assert_eq!(
            window::plan(None, window::desired(&state, false, false)),
            Vec::new()
        );
    }

    #[test]
    fn a_wake_holds_a_new_alert_back_until_the_setting_or_the_window_ends_it() {
        let mut state = State::default();
        assert!(!grace_holds(&state), "no pause outside a wake");

        enter_grace();
        state.settings.wake_grace = true;
        assert!(grace_holds(&state), "a wake holds a new alert back");

        // Turning the setting off is the person asking for alerts now, not in a minute.
        state.settings.wake_grace = false;
        assert!(!grace_holds(&state), "the setting ends the pause at once");
    }
}
