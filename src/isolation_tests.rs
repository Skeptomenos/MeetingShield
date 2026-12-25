//! Isolation checks for the executable and the synthetic surfaces.
//!
//! Owner: isolation worker. Scope: this file only. The Host worker owns `src/main.rs` and
//! `src/host.rs`; the Production worker owns `src/production.rs` and `src/shell.rs`.
//!
//! These tests drive the real binary modules (`super::initial`, `super::SCENES`, `super::poll`)
//! today and the published production path through injected capabilities. Every outside effect
//! goes to an injected fake ([`Spy`], [`NullBrowser`], [`NullRunner`], [`NullLogin`],
//! [`DeniedPoster`], [`NullStore`]) or to [`shell::DemoServices`]; no test constructs a live
//! adapter, browser environment, login item, notification backend, store or tray handle.
//!
//! Run [`the_synthetic_surfaces_name_no_live_capability`] before any behavioral test: it is the
//! fail-closed regression that stops the demo state and the pure surfaces from reaching macOS.
//! [`a_denied_permission_refuses_a_notification_post`] is the denied-permission contract on both
//! capability sets; it passed once Production added the permission gate and stays as protection.
//!
//! # Phase 2: default production, explicit demo
//!
//! The production phase splits the executable. The default launch must be a disconnected
//! production runtime; only `--demo`, `--scene`, `--snap` and `--screenshot` may show sample
//! state. The library publishes the injected production path
//! ([`meeting_shield::production::Session`] over [`meeting_shield::production::Services`]); the
//! binary publishes launch policy in `src/host.rs`.
//!
//! The binary launches through `host::Mode`: no flag is production, `--demo` and the tooling
//! flags are demo, and `main.rs` keeps a test-only `initial`/`poll` shim over the demo path. The
//! host wires the production runtime directly (`host::production_initial`/`poll_once` call
//! `production::initial`/`poll`), so this file never calls those host entrypoints: in the binary
//! test build the library's `cfg(not(test))` live entrypoints are compiled and would read the
//! host's storage. Production is exercised only through
//! [`meeting_shield::production::Session::with_services`] and the inert fakes below.
//!
//! The host's live objects (`launch`, tray, overlays, power) are never called here. A test
//! process installs no tray, app handle or overlay, so a production launch must be native-inert;
//! the host-entrypoint test below pins the launch policy and the default `State` shape. It does
//! not call `poll_once(Production, ..)`, because that path also touches the host's overlay
//! policy; the injected session's `poll` is the runtime check.
//!
//! # Interface gaps found (reported to the parent)
//!
//! 1. `production::initial/poll` and `Services::system` are `cfg(not(test))` in the library, but
//!    the binary's test target compiles the library as a dependency, where `cfg(test)` is off.
//!    `host::production_initial` and `host::poll_once(Production, ..)` therefore reach the live
//!    runtime from `isolation_tests`, even though no test calls them. The synthetic path is
//!    [`meeting_shield::production::Session::with_services`]; a `live` Cargo feature, not a test
//!    cfg, would make the executable's live wiring unnameable from here.
//! 2. Confirmed fixed by Production: both `notify` implementations now gate on
//!    `notification_permission().is_allowed()` and return `Refused` without touching the backend.
//!    [`a_denied_permission_refuses_a_notification_post`] stays as the regression that keeps the
//!    gate on both capability sets and would catch a third one that skips it.
//! 3. `Effect::CopyToClipboard` has no capability: it is always `Refused`, so "Copy summary"
//!    does nothing in the running app.
//! 4. `Effect::Schedule`, `Cancel` and `Mute` report `Outcome::Done` but call no capability, so
//!    the shell reports success for work it did not do. Reminder scheduling lives in the engine
//!    adapter, not at the shell boundary.
//! 5. No reducer action produces a notification effect; delivery is driven by
//!    `shell::sync_notifications` from the production poll, not by the effect alphabet.
//! 6. `src/main.rs` now routes through `host::Mode`, but the binary isolation tests below still
//!    use its test-only `initial`/`poll` shims. Host must keep those shims, or the tests move to
//!    `crate::host::{demo_initial, demo_poll}`.
//! 7. `shell::poll_demo` returns only `bool`; the preview drop is proven by the absence of a new
//!    fallback strip, which is the observable consequence.
//! 8. `src/shell.rs` documents a live `SystemCapabilities` that does not exist; live adapters are
//!    plain public types in the same build.
//! 9. `src/host.rs` now calls `production::initial` directly, so the production start performs
//!    a live storage read and cannot be exercised here. The isolation test pins the launch
//!    policy and the pre-restore `State::default()` shape instead; the injected session below
//!    pins the runtime's disconnected start.
//! 10. Native notification delivery is `Unavailable` until `rune-notify` is wired at the pin, so
//!     production delivery fails closed with a visible reason rather than posting.
//!
//! Sibling search: no module reachable from the synthetic path (`ui`, `agenda`, `alerts`,
//! `settings`, `state`, `engine_adapter`, `migration`) names a live adapter.
//! `settings/general.rs` mentions Keychain only in settings copy; it makes no call.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::Duration;
use meeting_shield::native::browser::{self, Browser, JoinPresentation, LaunchError, Selection};
use meeting_shield::native::exec::{self, Output};
use meeting_shield::native::login::{self, State as LoginState};
use meeting_shield::native::notifications::{
    MeetingNotification, Notifications, Permission, PermissionCallback, Poster,
};
use meeting_shield::production::{self, Persistence};
use meeting_shield::shell::{self, Capabilities, DemoServices, Notify, Outcome, Persisted};
use meeting_shield::state::{
    Action, BrowserKind, Busy, DisplayMode, Effect, EventType, HealthAction, HealthLevel,
    LaunchIntent, LinkKind, Preview, Rsvp, SnoozeChoice, State, Surface,
};
use meeting_shield::{demo, ui};
use rune::{Env, Runtime};

const STANDUP: &str = "standup-2026-09-14";
const ONE_ON_ONE: &str = "one-on-one-2026-09-14";
const MEET: &str = "https://meet.google.com/abc-defg-hij";

// ---------------------------------------------------------------------------------------------
// 1. Fail-closed regression: the synthetic surfaces cannot name a host capability
// ---------------------------------------------------------------------------------------------

/// The synthetic state, the pure views and the entrypoint may only reach the preview services.
///
/// `main.rs` is included for the adapter tokens only. In phase 2 the Host worker wires the live
/// runtime there through `host`/`production`; what it must never do is name an adapter or start
/// a process directly. `demo.rs` and every pure surface carry no exception.
#[test]
fn the_synthetic_surfaces_name_no_live_capability() {
    for &(file, source) in SYNTHETIC_SOURCES {
        let hits = forbidden_tokens(source);
        assert!(
            hits.is_empty(),
            "{file} names {hits:?}; the synthetic path must stay behind shell::Capabilities"
        );
    }

    // The gate rejects a bad fixture, so a green run is evidence and not an empty check.
    assert_eq!(
        forbidden_tokens("let runner = SystemRunner::live();"),
        ["SystemRunner"]
    );
    assert_eq!(
        forbidden_tokens("Command::new(\"/usr/bin/open\")"),
        ["Command::new"]
    );
    assert!(forbidden_tokens("run(spec)").is_empty());
}

/// The files whose only possible outside effects are the injected capability boundary.
const SYNTHETIC_SOURCES: &[(&str, &str)] = &[
    ("src/main.rs", include_str!("main.rs")),
    ("src/demo.rs", include_str!("demo.rs")),
    ("src/state.rs", include_str!("state.rs")),
    ("src/ui.rs", include_str!("ui.rs")),
    ("src/agenda.rs", include_str!("agenda.rs")),
    ("src/alerts.rs", include_str!("alerts.rs")),
    ("src/settings.rs", include_str!("settings.rs")),
    ("src/engine_adapter.rs", include_str!("engine_adapter.rs")),
    ("src/migration.rs", include_str!("migration.rs")),
    ("src/settings/alerts.rs", include_str!("settings/alerts.rs")),
    (
        "src/settings/calendars.rs",
        include_str!("settings/calendars.rs"),
    ),
    (
        "src/settings/controls.rs",
        include_str!("settings/controls.rs"),
    ),
    (
        "src/settings/general.rs",
        include_str!("settings/general.rs"),
    ),
    (
        "src/settings/menu_bar.rs",
        include_str!("settings/menu_bar.rs"),
    ),
];

/// Host capabilities the synthetic path must never name.
///
/// Deliberately code-level: `Keychain` in settings copy is not a call, and `SystemCapabilities`
/// appears only in a `shell.rs` doc comment (which is itself a gap). The adapters and process
/// spawning are the leak this list prevents.
const FORBIDDEN: &[&str] = &[
    "SystemRunner",
    "browser::Mac",
    "login::Mac",
    "tray::install",
    "tray::Handle",
    "Services::system",
    "Session::system",
    "Notifications::system",
    "std::process",
    "Command::new",
    "keyring",
    "SMAppService",
    "osascript",
    "afplay",
];

fn forbidden_tokens(source: &str) -> Vec<&'static str> {
    FORBIDDEN
        .iter()
        .copied()
        .filter(|token| source.contains(token))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// 2. The actual binary: initial state and every scene
//
// Host contract: main.rs already launches through host::launch. These tests use its test-only
// initial/poll shims, which delegate to host::{demo_initial, demo_poll}; the scene table is the
// one main.rs registers.
// ---------------------------------------------------------------------------------------------

/// Serializes every test that reads the process-global launch surface.
///
/// `super::initial` reads `LAUNCH: OnceLock<Surface>`. One test sets it, so every caller takes
/// this lock; the other tests set the surface they render explicitly and are unaffected.
static INIT_LOCK: Mutex<()> = Mutex::new(());

fn lock_initial() -> std::sync::MutexGuard<'static, ()> {
    INIT_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

/// `super::initial` is the state the process starts with: synthetic data, agenda surface, and
/// no effect left over from the demo's alert priming. The fallback launch fills the strip stack
/// and also starts with nothing queued.
#[test]
fn the_binary_initial_is_inert_on_every_launch_surface() {
    let _guard = lock_initial();

    let agenda = super::initial();
    assert_eq!(agenda.surface, Surface::Agenda);
    assert!(agenda.effects.is_empty(), "queued: {:?}", agenda.effects);
    assert!(agenda.fallbacks.is_empty());
    assert_eq!(agenda.preview, Preview::Off);
    // The current default is still demo-backed (gap 6). Isolation only pins that the launch
    // starts inert; the injected production session below pins the disconnected start.

    // The launch surface is a process-global; this is the one place the fallback branch runs.
    let _ = super::LAUNCH.set(Surface::Fallback);
    let fallback = super::initial();

    assert_eq!(fallback.surface, Surface::Fallback);
    assert_eq!(
        fallback.fallbacks.len(),
        demo::fallbacks().len(),
        "the fallback launch shows every demo strip"
    );
    assert!(
        fallback.effects.is_empty(),
        "the launch surface left effects queued: {:?}",
        fallback.effects
    );
}

/// The default host launch is production and disconnected; `--demo` is the only sample switch.
///
/// Host's own tests cover the parsing policy. This is the isolation check that the default
/// launch carries no sample data and no queued effect. It never calls `production_initial` or
/// `production::initial`: both read the host's storage and would be a live service call from a
/// test. `State::default()` is the shape the runtime hands Rune before the first restore.
#[test]
fn the_default_host_launch_is_production_and_disconnected() {
    use crate::host::Mode;

    assert_eq!(
        Mode::from_args(Vec::new()),
        Mode::Production {
            surface: Surface::Agenda
        }
    );
    assert_eq!(
        Mode::from_args(vec!["--demo".to_string()]),
        Mode::Demo {
            surface: Surface::Agenda
        }
    );
    // A tooling flag also forces demo: a scene mutates the state it is given.
    assert_eq!(
        Mode::from_args(vec!["--scene".to_string(), "alert".to_string()]),
        Mode::Demo {
            surface: Surface::Agenda
        }
    );

    let state = State::default();
    assert!(state.accounts.is_empty(), "no invented account");
    assert!(state.calendars.is_empty(), "no invented calendar");
    assert!(state.events.is_empty(), "no invented meeting");
    assert!(state.alert.is_empty(), "nothing is due");
    assert!(state.fallbacks.is_empty());
    assert!(state.effects.is_empty(), "queued: {:?}", state.effects);
    assert!(state.next_event().is_none());
    assert_eq!(state.surface, Surface::Agenda);
    assert_eq!(state.preview, Preview::Off);
}

#[test]
fn stress_scene_keeps_both_snooze_presets_even_late_in_the_minute() {
    let scene = super::SCENES
        .iter()
        .find(|(name, _)| *name == "alert-stress")
        .unwrap()
        .1;
    for millis in [0, 53_500, 59_999] {
        let mut state = meeting_shield::demo::state();
        state.now += chrono::Duration::milliseconds(millis);
        scene(&mut state);
        assert_eq!(state.alert.count(), 2);
        for reminder in &state.alert.reminders {
            let choices: Vec<_> = reminder
                .snoozes
                .iter()
                .map(|choice| choice.seconds)
                .collect();
            assert!(
                choices.contains(&30) && choices.contains(&60),
                "{millis}: {choices:?}"
            );
            assert_eq!(
                reminder.event.start - state.now,
                chrono::Duration::minutes(2)
            );
        }
    }
}

/// Every `--scene` entry paints, and every effect a scene queues is carried by the boundary.
#[test]
fn every_scene_paints_and_carries_its_effects_through_a_fake() {
    let _guard = lock_initial();
    for &(name, scene) in super::SCENES {
        let mut state = super::initial();
        scene(&mut state);

        let effects = state.take_effects();
        let spy = Spy::granting();
        let report = shell::run(&spy, &state, effects.clone());

        assert_eq!(
            report.carried.len(),
            effects.len(),
            "scene {name} dropped an effect at the boundary"
        );
        assert!(
            report
                .carried
                .iter()
                .all(|carried| !carried.outcome.refused()
                    || matches!(carried.effect, Effect::CopyToClipboard(_))),
            "scene {name} had a refusal that should be visible: {:?}",
            report.carried
        );

        let surface = state.surface;
        let mut rt = Runtime::new(state, ui::app_view, viewport(surface), Env::new(true, 2.0));
        rt.frame(0.0);

        let elements = rt.elements();
        assert!(!elements.is_empty(), "scene {name} laid out no elements");
        assert!(
            elements.iter().any(|element| element.text.is_some()),
            "scene {name} painted no text"
        );
    }
}

/// Scene names are unique and the table reaches every surface.
#[test]
fn the_scene_table_covers_every_surface() {
    let _guard = lock_initial();
    let mut surfaces = vec![false; Surface::ALL.len()];
    let mut names: Vec<&str> = Vec::new();

    for &(name, scene) in super::SCENES {
        assert!(!names.contains(&name), "duplicate scene name {name}");
        names.push(name);

        let mut state = super::initial();
        scene(&mut state);
        let index = Surface::ALL
            .iter()
            .position(|surface| *surface == state.surface)
            .expect("a scene sets a known surface");
        surfaces[index] = true;
    }

    for (index, surface) in Surface::ALL.iter().enumerate() {
        assert!(surfaces[index], "no scene renders {surface:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// 3. The reducer's whole effect alphabet, through an injected capability
// ---------------------------------------------------------------------------------------------

/// Every effect the real reducer can produce is offered to the injected boundary, and the
/// capability categories the brief lists are all reached.
#[test]
fn every_reduced_effect_reaches_only_the_injected_boundary() {
    let effects = reducer_effects();
    let spy = Spy::granting();
    let state = demo::state();
    let report = shell::run(&spy, &state, effects.clone());

    assert_eq!(report.carried.len(), effects.len());

    let calls = spy.calls();
    for category in [
        "open-meeting",
        "open-url",
        "login-item",
        "alert-sound",
        "persist",
        "network-check",
    ] {
        assert!(
            calls.iter().any(|call| call.starts_with(category)),
            "the boundary never saw {category}; calls: {calls:?}"
        );
    }

    assert!(
        report.carried.iter().any(
            |carried| matches!(carried.effect, Effect::CopyToClipboard(_))
                && carried.outcome.refused()
        ),
        "clipboard has no capability and must refuse"
    );
    assert!(
        report
            .carried
            .iter()
            .any(|carried| matches!(carried.effect, Effect::Schedule { .. })
                && carried.outcome == Outcome::Done),
        "scheduling is reported done by the shell"
    );
    assert!(
        !calls.iter().any(|call| call.starts_with("schedule")),
        "scheduling must not silently reach a capability that does not exist"
    );

    for call in &calls {
        for host in ["/usr/bin/open", "SMAppService", "osascript", "keyring"] {
            assert!(!call.contains(host), "a host call leaked: {call}");
        }
    }
}

/// A refusing capability fails closed: the effect is refused, and a refused join is a visible
/// strip rather than a silent drop.
#[test]
fn a_refusing_capability_fails_closed_and_stays_visible() {
    let effects = reducer_effects();
    let spy = Spy::refusing();
    let state = demo::state();
    let report = shell::run(&spy, &state, effects.clone());

    assert_eq!(report.carried.len(), effects.len());

    for carried in &report.carried {
        match &carried.effect {
            // A join is represented by its strip, which carries the refusal.
            Effect::OpenMeeting { .. } => {}
            Effect::OpenUrl { .. }
            | Effect::SetLaunchAtLogin(_)
            | Effect::PlayAlertSound { .. }
            | Effect::SaveSettings
            | Effect::SaveReminders
            | Effect::Refresh
            | Effect::ImportDesktopJson
            | Effect::Reconnect
            | Effect::CopyToClipboard(_) => assert!(
                carried.outcome.refused(),
                "{:?} ran despite a refusing capability",
                carried.effect
            ),
            // These have no host capability at all; they are bookkeeping.
            _ => assert_eq!(
                carried.outcome,
                Outcome::Done,
                "{:?} changed meaning under refusal",
                carried.effect
            ),
        }
    }

    let joins: Vec<_> = report
        .carried
        .iter()
        .filter(|carried| matches!(carried.effect, Effect::OpenMeeting { .. }))
        .collect();
    assert!(!joins.is_empty(), "the reducer queued no join to refuse");
    for strip in &report.strips {
        assert!(
            strip.error.is_some(),
            "a refused join must show why, not vanish: {strip:?}"
        );
        assert!(strip.opened_in.is_empty());
        assert!(strip.event_id.is_some(), "the strip keeps its meeting");
    }
}

/// The demo's own capabilities record instead of acting, and they refuse local writes.
#[test]
fn the_demo_capabilities_record_instead_of_acting() {
    let services = DemoServices::new();
    let state = demo::state();
    let report = shell::run(
        &services,
        &state,
        vec![
            Effect::OpenMeeting {
                event_id: STANDUP.to_string(),
                url: Some(MEET.to_string()),
                browser: BrowserKind::Chrome,
                profile: Some("profile-work".to_string()),
                urgent: true,
                intent: LaunchIntent::Join(Box::new(state.event(STANDUP).unwrap().clone())),
            },
            Effect::SetLaunchAtLogin(true),
            Effect::PlayAlertSound { urgent: false },
            Effect::SaveSettings,
        ],
    );

    assert_eq!(report.strips.len(), 1);
    assert_eq!(report.strips[0].event_id.as_deref(), Some(STANDUP));
    assert!(
        report.carried[3].outcome.refused(),
        "the demo must not write local state"
    );

    let recorded = services.recorded();
    assert!(
        recorded.iter().any(|line| line.contains(MEET)),
        "the launch was recorded: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|line| line.contains("afplay")),
        "the sound was recorded: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|line| line.contains("login item")),
        "the login change was recorded: {recorded:?}"
    );

    for line in &recorded {
        for host in ["/usr/bin/open", "SMAppService", "osascript"] {
            assert!(!line.contains(host), "a real host call leaked: {line}");
        }
    }
}

/// Regression: a denied notification permission must refuse a post in every capability set.
///
/// Confirmed fixed by Production: `DemoServices::notify` and `production::Services::notify` now
/// read `notification_permission().is_allowed()` first and return `Refused` without touching the
/// backend. This test keeps that gate on both sets and catches a third capability set that
/// skips it. The allowed case is a positive control, so a blanket refusal cannot pass it.
#[test]
fn a_denied_permission_refuses_a_notification_post() {
    let reminder = || MeetingNotification::new("reminder-denied", "Designrunde");

    // Positive control: an allowed system delivers, so a later refusal is about permission and
    // not a blanket refusal.
    let allowed = DemoServices::with_permission(Permission::Allowed);
    assert_eq!(allowed.notification_permission(), Permission::Allowed);
    assert_eq!(
        shell::post_reminder(&allowed, reminder()),
        Outcome::Done,
        "an allowed post must still be carried"
    );

    // The concrete failing path: a denied system must not post. The preview poster accepts
    // everything except `Unavailable`, so without a permission gate `notify` returns `Done`.
    let demo = DemoServices::with_permission(Permission::Denied);
    assert_eq!(
        demo.notification_permission(),
        Permission::Denied,
        "the demo models a denied system; this regression only bites while it stays denied"
    );
    let outcome = shell::post_reminder(&demo, reminder());
    assert!(
        outcome.refused(),
        "the demo must fail closed on a denied permission, got {outcome:?}"
    );
    assert!(
        !demo.recorded().iter().any(|line| line.starts_with("post ")),
        "the denied notification reached the demo poster: {:?}",
        demo.recorded()
    );

    // The class-wide case: the production capability set has the same contract.
    let posted = Arc::new(Mutex::new(0_usize));
    let services = production::Services::with_parts(
        Box::new(NullBrowser),
        Box::new(NullRunner),
        Box::new(NullLogin),
        Notifications::with_poster(DeniedPoster {
            posted: posted.clone(),
        }),
        Box::new(NullStore),
    );
    assert_eq!(
        services.notification_permission(),
        Permission::Denied,
        "the fake backend denies; the production path must see that"
    );
    let outcome = shell::post_reminder(&services, reminder());
    assert!(
        outcome.refused(),
        "production must fail closed on a denied permission, got {outcome:?}"
    );
    assert_eq!(
        *posted.lock().unwrap_or_else(|error| error.into_inner()),
        0,
        "a denied notification reached the production backend"
    );
}

/// The injected production session starts disconnected: no account, calendar, meeting or queued
/// effect, and its first poll invents none. Only the fakes in this file are reachable.
#[test]
fn the_injected_production_session_starts_disconnected() {
    let services = production::Services::with_parts(
        Box::new(NullBrowser),
        Box::new(NullRunner),
        Box::new(NullLogin),
        Notifications::with_poster(DeniedPoster {
            posted: Arc::new(Mutex::new(0)),
        }),
        Box::new(NullStore),
    );
    let mut session = production::Session::with_services(services);
    let mut state = session.initial();

    assert!(state.accounts.is_empty(), "no invented account");
    assert!(state.calendars.is_empty(), "no invented calendar");
    assert!(state.events.is_empty(), "no invented meeting");
    assert!(state.alert.is_empty(), "nothing is due");
    assert!(state.fallbacks.is_empty());
    assert!(state.effects.is_empty(), "queued: {:?}", state.effects);
    assert!(state.next_event().is_none());
    assert_eq!(state.surface, Surface::Agenda);
    assert_eq!(state.preview, Preview::Off);
    assert_eq!(state.health.level, HealthLevel::Unavailable);

    // One turn of the injected clock invents nothing and leaves no strip or effect behind.
    let next = state.now + Duration::seconds(1);
    let _ = session.poll(&mut state, next);
    assert!(state.events.is_empty());
    assert!(state.fallbacks.is_empty());
    assert!(state.effects.is_empty(), "poll queued: {:?}", state.effects);
}

/// Notifications cross the boundary when asked, but no reducer action asks today.
#[test]
fn notification_delivery_is_behind_the_boundary() {
    let spy = Spy::granting();
    assert_eq!(shell::permission(&spy), Permission::Allowed);

    let reminder =
        MeetingNotification::new("reminder-standup", "Designrunde").body("Beginnt in 2 Minuten");
    assert_eq!(shell::post_reminder(&spy, reminder), Outcome::Done);
    assert!(
        spy.calls().iter().any(|call| call.starts_with("notify")),
        "the post did not cross the boundary: {:?}",
        spy.calls()
    );

    let refusing = Spy::refusing();
    assert_eq!(shell::permission(&refusing), Permission::Denied);
    let reminder = MeetingNotification::new("reminder-standup", "Designrunde");
    assert!(
        shell::post_reminder(&refusing, reminder).refused(),
        "a denied permission refuses delivery"
    );
}

// ---------------------------------------------------------------------------------------------
// 4. Preview isolation
// ---------------------------------------------------------------------------------------------

/// Opening a preview queues only display effects, and every reminder action is inert while it
/// is open.
#[test]
fn a_preview_guards_every_reminder_action() {
    let mut state = demo::state();
    let opening = state.dispatch(Action::PreviewAlert);

    assert_eq!(state.preview, Preview::Alert);
    assert!(
        opening
            .iter()
            .all(|effect| matches!(effect, Effect::Show(_) | Effect::Log(_))),
        "opening a preview queued work: {opening:?}"
    );

    let before: Vec<String> = state
        .alert
        .reminders
        .iter()
        .map(|reminder| reminder.event.id.clone())
        .collect();
    assert!(!before.is_empty(), "the demo has due reminders to protect");

    for action in [
        Action::Join,
        Action::Snooze(Some(SnoozeChoice {
            label: "30s".to_string(),
            seconds: 30,
        })),
        Action::SnoozeAll,
        Action::RequestDismiss,
        Action::ConfirmDismiss,
        Action::Mute,
        Action::SelectAlert(1),
        Action::ToggleSnoozes,
        Action::AlertAgain(ONE_ON_ONE.to_string()),
        Action::OpenEvent(STANDUP.to_string()),
        Action::FallbackOpenAgain,
        Action::FallbackDismiss,
        Action::FallbackClose,
    ] {
        let effects = state.dispatch(action.clone());
        assert!(
            effects.is_empty(),
            "{action:?} acted while the preview was open: {effects:?}"
        );
    }

    let after: Vec<String> = state
        .alert
        .reminders
        .iter()
        .map(|reminder| reminder.event.id.clone())
        .collect();
    assert_eq!(before, after, "the preview changed the reminder pipeline");
}

/// The demo poll drops effects queued before the preview opened: the strip never appears.
#[test]
fn the_preview_blocks_effects_queued_before_it_opened() {
    let mut state = demo::state();
    let queued = state.dispatch(Action::Join);
    assert!(
        queued
            .iter()
            .any(|effect| matches!(effect, Effect::OpenMeeting { .. })),
        "the join queued a launch: {queued:?}"
    );

    state.preview = Preview::Alert;
    state.surface = Surface::Alert;

    let next = state.now + Duration::seconds(1);
    let _ = shell::poll_demo(&mut state, next);

    assert!(state.effects.is_empty(), "the demo poll drained the queue");
    assert!(
        state.fallbacks.is_empty(),
        "a queued join ran while the preview was open"
    );
    assert_eq!(state.surface, Surface::Alert);
}

// ---------------------------------------------------------------------------------------------
// 5. The actual binary poll
// ---------------------------------------------------------------------------------------------

/// The entrypoint's current poll (the demo clock) runs queued effects through the demo services
/// only: an alert join leaves a visible strip, and nothing that could reach a live capability
/// stays queued. A preview keeps even that from running. This is the demo path only; the
/// production path is exercised through the injected session above.
#[test]
fn the_binary_poll_carries_effects_only_through_the_demo_services() {
    let _guard = lock_initial();
    let mut state = super::initial();
    // Another test may have set the process-global launch surface to Fallback; start clean.
    state.surface = Surface::Alert;
    state.fallbacks.clear();
    state.effects.clear();

    // An alert join is urgent and the demo browser falls back to the system default, so the
    // result is a visible strip. An agenda open with the same demo browser only reports a
    // status; it is not the strip path this test pins.
    let queued = state.dispatch(Action::Join);
    assert!(
        queued
            .iter()
            .any(|effect| matches!(effect, Effect::OpenMeeting { .. })),
        "the reducer queued a launch: {queued:?}"
    );

    let mut tx = rune::Tx::default();
    let _ = super::poll(&mut state, 0.0, &mut tx);

    // The join ran against the preview services, so its strip is the only result.
    assert_eq!(state.fallbacks.len(), 1);
    assert_eq!(state.fallbacks[0].state.event_id.as_deref(), Some(STANDUP));
    assert!(
        state
            .effects
            .iter()
            .all(|effect| matches!(effect, Effect::Show(_) | Effect::Close(_) | Effect::Log(_))),
        "a capability-bearing effect stayed queued: {:?}",
        state.effects
    );

    // A preview drops the queued display effect and adds no strip.
    state.preview = Preview::Alert;
    state.surface = Surface::Alert;
    let strips_before = state.fallbacks.len();
    let _ = super::poll(&mut state, 0.0, &mut tx);

    assert_eq!(state.surface, Surface::Alert);
    assert_eq!(state.fallbacks.len(), strips_before);
    assert!(state.effects.is_empty(), "effects: {:?}", state.effects);
}

// ---------------------------------------------------------------------------------------------
// 6. The synthetic fixture: the German two-account design
// ---------------------------------------------------------------------------------------------

/// The demo state is the German two-account fixture every surface renders.
///
/// Studio (studio@example.com) has Team and Projekte; Persönlich (privat@example.com) has Team
/// and Familie, the calendar that is switched off. The ids every other layer joins on survive
/// the German names, and the two meetings that start together keep their titles and their order:
/// that pair is what the alert and the agenda present first. A surface that renders English
/// sample data renders a different product than the design.
#[test]
fn the_synthetic_fixture_is_the_german_two_account_design() {
    fn event<'a>(state: &'a State, id: &str) -> &'a meeting_shield::state::Event {
        state
            .event(id)
            .unwrap_or_else(|| panic!("{id} is in the fixture"))
    }

    let state = demo::state();

    let accounts: Vec<(&str, &str, &str)> = state
        .accounts
        .iter()
        .map(|account| {
            (
                account.id.as_str(),
                account.display_name.as_str(),
                account.email.as_str(),
            )
        })
        .collect();
    assert_eq!(
        accounts,
        [
            (demo::WORK_ACCOUNT, "Studio", "studio@example.com"),
            (demo::PERSONAL_ACCOUNT, "Persönlich", "privat@example.com"),
        ],
        "the account order is the order the calendars pane groups them in"
    );

    let calendars = |account: &str| -> Vec<(&str, DisplayMode)> {
        state
            .calendars
            .iter()
            .filter(|calendar| calendar.account_id == account)
            .map(|calendar| (calendar.display_name.as_str(), calendar.display_mode()))
            .collect()
    };
    assert_eq!(
        calendars(demo::WORK_ACCOUNT),
        [
            ("Team", DisplayMode::AlertsAndAgenda),
            ("Projekte", DisplayMode::AgendaOnly),
        ]
    );
    assert_eq!(
        calendars(demo::PERSONAL_ACCOUNT),
        [
            ("Team", DisplayMode::AlertsAndAgenda),
            ("Familie", DisplayMode::Off),
        ],
        "Familie is the calendar that is switched off"
    );

    // The German names are presentation only: the ids the rest of the code joins on still hold.
    for id in [
        demo::WORK_CALENDAR,
        demo::FOCUS_CALENDAR,
        demo::PERSONAL_CALENDAR,
        demo::FAMILY_CALENDAR,
    ] {
        assert!(state.calendar(id).is_some(), "calendar {id} resolves");
    }

    // The two alerts that start together, Designrunde first: this is the order a person reads.
    let due: Vec<&str> = state
        .alert
        .reminders
        .iter()
        .map(|reminder| reminder.event.title.as_str())
        .collect();
    assert_eq!(due, ["Designrunde", "Projektstart"]);
    assert_eq!(
        state.alert.reminders[0].event.start, state.alert.reminders[1].event.start,
        "the two alerts start together"
    );

    // Every meeting keeps the capability it demonstrates: a Meet link, a Zoom link with a room,
    // no link at all, a cached copy, and a focus-time block.
    let designrunde = event(&state, "standup-2026-09-14");
    assert_eq!(designrunde.title, "Designrunde");
    assert_eq!(designrunde.calendar_id, demo::WORK_CALENDAR);
    assert!(
        designrunde
            .links
            .iter()
            .any(|link| link.kind == LinkKind::GoogleMeet)
    );
    assert_eq!(designrunde.rsvp, Rsvp::Accepted);

    let projektstart = event(&state, "design-review-2026-09-14");
    assert_eq!(projektstart.title, "Projektstart");
    assert!(
        projektstart
            .links
            .iter()
            .any(|link| link.kind == LinkKind::Zoom)
    );
    assert_eq!(projektstart.room.as_deref(), Some("Raum 4 · Dritter Stock"));
    assert_eq!(projektstart.rsvp, Rsvp::Accepted);

    let einzelgespraech = event(&state, "one-on-one-2026-09-14");
    assert_eq!(einzelgespraech.title, "Einzelgespräch mit Alex");
    assert!(
        einzelgespraech.links.is_empty(),
        "a meeting without a link stays linkless"
    );
    assert!(
        einzelgespraech.from_cache,
        "the cached meeting stays cached"
    );
    assert_eq!(einzelgespraech.rsvp, Rsvp::Tentative);

    let fokuszeit = event(&state, "deep-work-2026-09-14");
    assert_eq!(fokuszeit.title, "Fokuszeit");
    assert_eq!(fokuszeit.kind, EventType::FocusTime);
    assert_eq!(fokuszeit.busy, Busy::Free);

    let zahnarzt = event(&state, "dentist-2026-09-14");
    assert_eq!(zahnarzt.title, "Zahnarzt");
    assert_eq!(zahnarzt.account_id, demo::PERSONAL_ACCOUNT);
    assert_eq!(zahnarzt.calendar_id, demo::PERSONAL_CALENDAR);
    assert!(zahnarzt.links.is_empty());

    // The health summary and the join failure read German too.
    assert_eq!(state.health.title, "Schutz ist aktiv");
    assert_eq!(
        state.health.coverage,
        "Studio und Persönlich · 4 Meetings im heutigen Fenster"
    );
    let strips = demo::fallbacks();
    assert_eq!(
        strips[1].error.as_deref(),
        Some("Zoom ist nicht installiert oder wurde nicht gefunden."),
        "the join failure a person reads is German"
    );
    assert!(
        strips[0]
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("Studio")),
        "the profile fallback names the Studio profile: {:?}",
        strips[0].warning
    );
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// A fake capability boundary: it records every call and optionally refuses all of them.
///
/// It starts no process, opens no browser, writes nothing and posts nothing. It is the only
/// capability any test constructs.
struct Spy {
    refuse: bool,
    network: bool,
    permission: Permission,
    calls: Mutex<Vec<String>>,
}

impl Spy {
    fn granting() -> Self {
        Self {
            refuse: false,
            network: true,
            permission: Permission::Allowed,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn refusing() -> Self {
        Self {
            refuse: true,
            network: false,
            permission: Permission::Denied,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default()
    }

    fn record(&self, line: impl Into<String>) {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(line.into());
        }
    }

    fn outcome(&self) -> Outcome {
        if self.refuse {
            Outcome::Refused("synthetic refusal")
        } else {
            Outcome::Done
        }
    }
}

impl Capabilities for Spy {
    fn open_meeting(&self, url: &str, selection: &Selection, urgent: bool) -> JoinPresentation {
        self.record(format!(
            "open-meeting {url} browser={:?} profile={:?} urgent={urgent}",
            selection.browser, selection.profile_id
        ));
        if self.refuse {
            JoinPresentation {
                opened_in: String::new(),
                warning: None,
                error: Some("synthetic refusal: browser unavailable".to_string()),
            }
        } else {
            JoinPresentation {
                opened_in: "Synthetic Chrome".to_string(),
                warning: None,
                error: None,
            }
        }
    }

    fn open_url(&self, url: &str) -> Outcome {
        self.record(format!("open-url {url}"));
        self.outcome()
    }

    fn set_login_item(&self, enabled: bool) -> Outcome {
        self.record(format!("login-item {enabled}"));
        self.outcome()
    }

    fn play_alert(&self) -> Outcome {
        self.record("alert-sound");
        self.outcome()
    }

    fn persist(&self, what: Persisted) -> Outcome {
        self.record(format!("persist {what:?}"));
        self.outcome()
    }

    fn notify(&self, request: Notify) -> Outcome {
        self.record(format!("notify {request:?}"));
        self.outcome()
    }

    fn network_available(&self) -> bool {
        self.record("network-check");
        self.network
    }

    fn notification_permission(&self) -> Permission {
        self.record("permission-check");
        self.permission
    }
}

/// The production capability set's parts: inert fakes that answer, never act.
///
/// `production::Services::with_parts` is the injected seam. Every part below either returns a
/// fixed value or records into memory; none reads a user file, starts a process, opens a browser,
/// plays a sound or posts a notification.
struct NullBrowser;

impl browser::Environment for NullBrowser {
    fn home(&self) -> PathBuf {
        PathBuf::from("/synthetic/home")
    }

    fn list(&self, _directory: &Path) -> io::Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn read(&self, _path: &Path) -> io::Result<String> {
        Err(io::Error::new(io::ErrorKind::NotFound, "synthetic"))
    }

    fn executable(&self, _browser: Browser) -> Option<PathBuf> {
        None
    }

    fn open_url(&self, _url: &str) -> Result<(), LaunchError> {
        Ok(())
    }

    fn open_url_with(&self, _bundle_id: &str, _url: &str) -> Result<(), LaunchError> {
        Ok(())
    }

    fn spawn(&self, _executable: &Path, _args: &[String]) -> Result<(), LaunchError> {
        Ok(())
    }
}

struct NullRunner;

impl exec::Runner for NullRunner {
    fn run(&self, _program: &str, _args: &[String]) -> io::Result<Output> {
        Ok(Output {
            success: true,
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn spawn_detached(&self, _program: &str, _args: &[String]) -> io::Result<()> {
        Ok(())
    }
}

struct NullLogin;

impl login::Service for NullLogin {
    fn state(&self) -> LoginState {
        LoginState::Disabled
    }

    fn set_enabled(&self, _enabled: bool) -> Result<LoginState, login::Error> {
        Ok(LoginState::Disabled)
    }

    fn open_settings(&self) -> Result<(), login::Error> {
        Ok(())
    }
}

/// The disconnected store: it restores nothing and writes into nothing.
struct NullStore;

impl Persistence for NullStore {
    fn load(&self, _state: &mut State) -> Result<(), String> {
        Ok(())
    }

    fn save(&self, _state: &State) -> Result<(), String> {
        Ok(())
    }
}

/// A backend that denies permission but accepts a post, so a fail-open caller is visible.
struct DeniedPoster {
    posted: Arc<Mutex<usize>>,
}

impl Poster for DeniedPoster {
    fn permission(&self, callback: PermissionCallback) {
        callback(Permission::Denied);
    }

    fn request_permission(&self, _sound: bool, callback: PermissionCallback) {
        callback(Permission::Denied);
    }

    fn post(&self, _notification: &MeetingNotification) -> bool {
        *self
            .posted
            .lock()
            .unwrap_or_else(|error| error.into_inner()) += 1;
        true
    }

    fn remove(&self, _ids: &[String]) {}
}

/// Every effect the real reducer produces for one representative action per capability.
///
/// Each action gets a fresh demo state because [`State::dispatch`] clears the queue.
fn reducer_effects() -> Vec<Effect> {
    let actions = [
        Action::OpenEvent(STANDUP.to_string()),
        Action::OpenNewEvent,
        Action::SetLaunchAtLogin(true),
        Action::SetLead(300),
        Action::PerformHealth(HealthAction::Refresh),
        Action::PerformHealth(HealthAction::Reconnect),
        Action::CopyHealthSummary,
        Action::Snooze(Some(SnoozeChoice {
            label: "30s".to_string(),
            seconds: 30,
        })),
        Action::Mute,
        Action::ConfirmDismiss,
        Action::PreviewAlert,
        Action::ClosePreview,
    ];

    let mut effects = Vec::new();
    for action in actions {
        let mut state = demo::state();
        if action == Action::ConfirmDismiss {
            state.dispatch(Action::RequestDismiss);
        }
        effects.extend(state.dispatch(action));
    }

    // `AlertAgain` re-arms only an acknowledged occurrence: the acknowledgement is what a
    // successful join records, so take that step directly instead of faking a browser.
    let mut state = demo::state();
    let event = state
        .event(STANDUP)
        .cloned()
        .expect("the demo has the standup meeting");
    assert!(
        state.accept_launch(&LaunchIntent::Join(Box::new(event))),
        "the synthetic join acknowledgement must hold"
    );
    let rearmed = state.dispatch(Action::AlertAgain(STANDUP.to_string()));
    assert!(
        rearmed
            .iter()
            .any(|effect| matches!(effect, Effect::PlayAlertSound { .. })),
        "alerting again on an acknowledged meeting must sound: {rearmed:?}"
    );
    effects.extend(rearmed);
    effects
}

/// The running app sizes each surface; the stacked fallback test needs room for two strips.
fn viewport(surface: Surface) -> (f32, f32) {
    match surface {
        Surface::Fallback => (548.0, 240.0),
        other => other.size(),
    }
}
