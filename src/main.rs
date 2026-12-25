//! The executable: one launch mode, one window, and the native services behind it.
//!
//! ```sh
//! cargo run                                    # menu bar app, real engine, disconnected start
//! cargo run -- --surface settings              # the settings window instead of the agenda
//! cargo run -- --demo                          # synthetic state, no native service
//! cargo run -- --demo --runtime-check timeout  # isolated native Join lifecycle
//! cargo run -- --scene alert --snap out.png    # headless render of one surface
//! cargo run -- --demo --surface alert \
//!   --scene alert-stress --snap out.png        # the alert's worst case in its own window
//! ```
//!
//! The launch mode is parsed by [`host::Mode`] and everything native lives in [`host`]: the tray,
//! the accessories, the wake and display hooks and the overlays. This file only names the scenes
//! `--scene` accepts and, for the tests, the demo entrypoint.
//!
//! Sample state needs an explicit `--demo` or a tooling flag. Every other launch is production and
//! starts disconnected: the real engine, no synthetic meeting and no queued effect of ours.

use meeting_shield::demo;
#[cfg(test)]
use meeting_shield::state::State;
use meeting_shield::state::Surface;
#[cfg(test)]
use std::sync::OnceLock;

mod host;

#[cfg(test)]
mod isolation_tests;

/// The scene table `--scene` accepts, in the order it is listed.
///
/// A scene mutates a synthetic state, which is why any tooling flag that can select one forces
/// the demo launch (see [`host::Mode`]). `migration` renders the read-only Swift migration report.
const SCENES: &[host::Scene] = &[
    ("agenda", |s| s.surface = Surface::Agenda),
    ("agenda-normal", |s| *s = demo::normal_agenda()),
    ("agenda-stale", |s| *s = demo::stale_agenda()),
    ("alert", |s| s.surface = Surface::Alert),
    ("alert-timeline", |s| *s = demo::timeline()),
    // The full-screen alert's worst case, for `--surface alert`: two meetings at once, a
    // 70-character title, a room, cached (stale) calendar data and the snooze choices open. The
    // alert must keep every control reachable in its own 900 x 720 window with all of it shown.
    ("alert-stress", |s| {
        for event in &mut s.events {
            if event.id.starts_with("standup") || event.id.starts_with("design-review") {
                // The minute-aligned demo can leave too little time for the 1m preset.
                let duration = event.end - event.start;
                event.start = s.now + chrono::Duration::minutes(2);
                event.end = event.start + duration;
                event.room = Some("Room 4 · Third floor".to_string());
                event.from_cache = true;
            }
        }
        if let Some(event) = s
            .events
            .iter_mut()
            .find(|event| event.id.starts_with("standup"))
        {
            event.title = "Quarterly cross-functional roadmap review with the platform team, sync"
                .to_string();
        }
        s.refresh();
        // The engine orders the alert's meetings itself; select the long-titled one wherever it
        // landed so the stress scene always shows the title it was built around.
        if let Some(index) = s
            .alert
            .reminders
            .iter()
            .position(|reminder| reminder.event.title.starts_with("Quarterly"))
        {
            s.alert.selected = index;
        }
        s.alert.show_snoozes = true;
        s.surface = Surface::Alert;
        s.effects.clear();
    }),
    ("compact", |s| {
        s.surface = Surface::Alert;
        s.dispatch(meeting_shield::state::Action::ToggleCompact);
    }),
    ("fallback", |s| {
        s.fallbacks.clear();
        for strip in demo::fallbacks() {
            s.show_fallback(strip);
        }
        s.surface = Surface::Fallback;
    }),
    ("settings", |s| {
        s.surface = Surface::Settings;
        s.pane = meeting_shield::state::SettingsPane::Calendars;
    }),
    ("settings-multiclient", |s| *s = demo::multiclient()),
    ("settings-alerts", |s| {
        s.surface = Surface::Settings;
        s.pane = meeting_shield::state::SettingsPane::Alerts;
    }),
    ("settings-menu-bar", |s| {
        s.surface = Surface::Settings;
        s.pane = meeting_shield::state::SettingsPane::MenuBar;
    }),
    ("settings-general", |s| {
        s.surface = Surface::Settings;
        s.pane = meeting_shield::state::SettingsPane::General;
    }),
    ("migration", |s| {
        let mut scene = demo::migration_preview();
        scene.surface = Surface::Migration;
        *s = scene;
    }),
    ("month", |s| {
        s.surface = Surface::Agenda;
        s.month.expanded = true;
    }),
    ("health", |s| {
        s.surface = Surface::Agenda;
        s.health_expanded = true;
    }),
    ("light", |s| s.dark = false),
    ("empty-agenda", |s| {
        s.surface = Surface::Agenda;
        s.events.clear();
        s.refresh();
    }),
];

fn main() {
    host::launch(host::Mode::from_args(std::env::args().skip(1)), SCENES);
}

#[test]
fn agenda_scenes_route_to_distinct_synthetic_coverage_states() {
    use meeting_shield::state::AgendaCoverage;
    for (name, coverage, cached) in [
        ("agenda-normal", AgendaCoverage::Complete, false),
        ("agenda-stale", AgendaCoverage::Partial, true),
    ] {
        let mode = host::Mode::from_args(["--scene".to_owned(), name.to_owned()]);
        assert!(mode.is_demo());
        let (_, scene) = SCENES
            .iter()
            .find(|(key, _)| *key == name)
            .expect("agenda scene");
        let mut state = demo::multiclient();
        scene(&mut state);
        assert_eq!(state.surface, Surface::Agenda);
        assert_eq!(state.agenda_coverage(), coverage);
        assert_eq!(state.alert.count(), 2);
        assert!(state.events.iter().all(|event| event.from_cache == cached));
        assert!(state.effects.is_empty());
    }
}

#[test]
fn settings_multiclient_scene_routes_to_synthetic_calendar_settings() {
    let mode = host::Mode::from_args(
        ["--surface", "settings", "--scene", "settings-multiclient"]
            .into_iter()
            .map(String::from),
    );
    assert!(mode.is_demo());
    assert_eq!(mode.surface(), Surface::Settings);
    let mut state = demo::state();
    let (_, scene) = SCENES
        .iter()
        .find(|(name, _)| *name == "settings-multiclient")
        .expect("registered multi-client Settings scene");
    scene(&mut state);
    assert_eq!(state.surface, Surface::Settings);
    assert_eq!(state.pane, meeting_shield::state::SettingsPane::Calendars);
    assert_eq!(state.google_clients().len(), 2);
    assert_eq!(state.accounts.len(), 4);
    assert!(state.effects.is_empty());
}

/// The surface the tests launch on.
///
/// The process-global the isolation tests set; one test changes it, so callers serialize.
#[cfg(test)]
static LAUNCH: OnceLock<Surface> = OnceLock::new();

/// The demo state the isolation tests start from.
///
/// Production launches never call this: they start from the production runtime.
#[cfg(test)]
fn initial() -> State {
    host::demo_initial(LAUNCH.get().copied().unwrap_or(Surface::Agenda))
}

/// The demo clock the isolation tests drive.
///
/// It takes the concrete `DemoServices` through `shell::poll_demo`, so this entrypoint has no path
/// to a live adapter: a queued join, login-item change or sound is recorded and dropped, and a
/// preview drops even that.
#[cfg(test)]
fn poll(state: &mut State, _seconds: f64, _tx: &mut rune::Tx) -> bool {
    host::demo_poll(state, chrono::Local::now())
}
