//! Parity scenarios against the Swift runtime oracle.
//!
//! Oracle: `Sources/Diagnostics/RuntimeFallbackCheck.swift` (timeout, close, reopen, dismiss,
//! overlap, and "a later reminder still arrives"), `Sources/Views/Settings/AlertDesignPreview.swift`
//! (an alert preview is a sheet in Settings), `Sources/Views/JoinFallbackView.swift` (strip copy)
//! and `Sources/Services/MeetingLauncher.swift` (urgent against calm launches).
//!
//! These tests drive the real Rune runtime: `ui::app_view` (or the settings view), `testkit::press`,
//! and [`Runtime::update`] for the synthetic clock, exactly as another thread delivers data. The
//! only launch path they reach is [`shell::DemoServices`], which records instead of opening.
//! Module tests own control wiring; this file owns the scenario across layers and the class-wide
//! properties:
//!
//! - every strip closes on its own ten-second clock, never dismissing a meeting;
//! - every timeout span expires at its own deadline, not at the shipped 10 s alone;
//! - a preview applies nothing but its own exit, and queues no work for after it closes;
//! - a launch that falls back, or fails while calm, reaches a visible strip.
//!
//! A test named `gap_*` reproduces a defect owned by another module and fails until it is fixed;
//! it is the failing-first evidence reported to the parent, so it must not be deleted early. No
//! `gap_*` test is currently red: the five reproductions this file carried (join acknowledgement,
//! "Open again" launching, a strip dismissal returning to the alert, the minute-granular wake,
//! and a preview stealing the settings window) were fixed and now run as ordinary parity tests.
//!
//! Contract notes, verified against the code rather than assumed:
//!
//! - Strips come from [`State::fallbacks`], in join order. The view mounts every strip, so the
//!   scenarios address a strip by its index and fall back to the unindexed key the one-strip
//!   window uses. A strip's own clock is [`FallbackAlert`], independent of the index.
//! - A deliberate close or dismissal returns to the full-screen alert when a meeting is still
//!   due; a timeout only puts the strip away and never re-alerts (Swift: the alert behind the
//!   strip never moves, and a timeout is not an alarm).
//! - The agenda's next meeting carries the surface's one action: a linked meeting offers an
//!   accessible Join that dispatches the reducer's calm open; an unlinked meeting offers nothing.
//! - Reported, not encoded: Swift pauses a strip's timer while the dismissal confirmation is open,
//!   which the strip's immediate Dismiss does not do.

use crate::demo;
use crate::state::{
    Action, BrowserKind, Effect, FALLBACK_TIMEOUT_SECONDS, FallbackAlert, FallbackState, Preview,
    SettingsPane, SnoozeChoice, State, Surface,
};
use crate::testkit::{FRAME, press, press_role};
use crate::{settings, shell, ui};
use chrono::{DateTime, Duration, Local, TimeZone};
use rune::{Env, Runtime};

/// The Swift strip window, `JoinFallbackView` at 548×86.
const STRIP: (f32, f32) = (548.0, 86.0);
/// Two strips at once, so both are mounted and addressable.
const STACKED_STRIPS: (f32, f32) = (548.0, 240.0);

const STANDUP: &str = "standup-2026-09-14";
const DESIGN_REVIEW: &str = "design-review-2026-09-14";
const MEET: &str = "https://meet.google.com/abc-defg-hij";

// ---------------------------------------------------------------------------------------------
// Harness: the app's clock plus the real runtime
// ---------------------------------------------------------------------------------------------

/// The synthetic clock every scenario starts from. Noon keeps a 30 s step inside one minute.
fn noon() -> DateTime<Local> {
    Local
        .with_ymd_and_hms(2026, 9, 14, 12, 0, 0)
        .single()
        .expect("2026-09-14 12:00 exists in the local zone")
}

/// The demo at a fixed clock: events keep their offsets from "now", the clock does not move.
///
/// The demo is built from `Local::now()`; shifting every event by the difference makes the
/// same two meetings due at the pinned time, so every expectation can name exact seconds.
fn state_at(now: DateTime<Local>) -> State {
    let mut state = demo::state();
    let shift = now - state.now;
    for event in &mut state.events {
        event.start += shift;
        event.end += shift;
    }
    state.now = now;
    state.month.today = now.date_naive();
    state.refresh();
    state.surface = Surface::Alert;
    state.effects.clear();
    state
}

/// The two overlapping demo meetings are due at the pinned clock.
fn assert_two_due(state: &State) {
    let due: Vec<&str> = state.due().iter().map(|event| event.id.as_str()).collect();
    assert!(
        due.contains(&STANDUP) && due.contains(&DESIGN_REVIEW),
        "the demo raises two overlapping reminders, due: {due:?}"
    );
    assert_eq!(state.alert.count(), 2, "both are on the alert surface");
}

/// A runtime the size of a surface, driven the way the app's `poll` drives it.
struct Harness {
    rt: Runtime<State>,
}

impl Harness {
    fn new(state: State, size: (f32, f32)) -> Self {
        Self {
            rt: Runtime::new(state, ui::app_view, size, Env::new(true, 2.0)),
        }
    }

    /// The settings window renders itself, whatever the app's surfaced state says.
    fn settings(state: State) -> Self {
        Self {
            rt: Runtime::new(
                state,
                |state: &State, _: &mut rune::Cx<State>| settings::view(state),
                Surface::Settings.size(),
                Env::new(true, 2.0),
            ),
        }
    }

    /// What the shell's `poll` does with the wall clock before the next frame.
    ///
    /// A mutation outside a handler must go through [`Runtime::update`]; assigning to
    /// [`Runtime::state`] directly leaves the last frame on screen, so a view assertion would
    /// read a stale tree.
    fn advance(&mut self, seconds: i64) {
        self.rt.update(|state, _| {
            let now = state.now + Duration::seconds(seconds);
            state.advance(now);
        });
        self.rt.frame(FRAME);
    }

    /// Applies one intent outside a handler, then paints it.
    fn dispatch(&mut self, action: Action) {
        self.rt.update(|state, _| {
            state.dispatch(action);
        });
        self.rt.frame(FRAME);
    }

    fn apply(&mut self, report: &shell::OutcomeReport) {
        self.rt.update(|state, _| {
            shell::apply_launch_results(state, report);
        });
        self.rt.frame(FRAME);
    }

    /// The shared control harness: reachability-checked click plus a frame.
    fn press(&mut self, key: &str) {
        press(&mut self.rt, key);
    }

    /// Presses a strip control for the strip at `index`, whether the view indexes strips or
    /// mounts one. The state assertions that follow prove it was the intended strip.
    fn press_strip(&mut self, control: &str, index: usize) {
        let key = self.strip_key(control, index);
        self.press(&key);
    }

    fn state(&self) -> &State {
        &self.rt.state
    }

    /// The meeting a strip is about, by join order.
    fn strip_event(&self, index: usize) -> Option<String> {
        self.state()
            .fallbacks
            .get(index)
            .and_then(|strip| strip.state.event_id.clone())
    }

    /// Whether any strip is mounted, in either strip layout.
    fn strip_mounted(&self) -> bool {
        self.shows("fallback-stack") || self.shows("fallback-strip")
    }

    fn strip_key(&self, control: &str, index: usize) -> String {
        let indexed = format!("fallback-{control}-{index}");
        if self.shows(&indexed) {
            indexed
        } else {
            format!("fallback-{control}")
        }
    }

    /// What a text in a strip shows, by control name and strip index.
    fn strip_text(&self, control: &str, index: usize) -> Option<String> {
        let indexed = format!("fallback-{control}-{index}");
        let key = if self.shows(&indexed) {
            indexed
        } else {
            format!("fallback-{control}")
        };
        self.text(&key)
    }

    /// What a text element with `key` shows on the last frame.
    fn text(&self, key: &str) -> Option<String> {
        self.rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .and_then(|element| element.text)
    }

    fn shows(&self, key: &str) -> bool {
        self.rt.find(key).is_some()
    }
}

fn strip_for(event_id: &str) -> FallbackState {
    FallbackState {
        event_id: Some(event_id.to_string()),
        opened_in: "Google Chrome".to_string(),
        warning: None,
        error: None,
    }
}

/// Selects the reminder for `event_id`, so a scenario never depends on the engine's order.
fn select(state: &mut State, event_id: &str) {
    let index = state
        .alert
        .reminders
        .iter()
        .position(|reminder| reminder.event.id == event_id)
        .unwrap_or_else(|| panic!("{event_id} is not on alert"));
    state.dispatch(Action::SelectAlert(index));
}

// ---------------------------------------------------------------------------------------------
// The five Swift fallback scenarios
// ---------------------------------------------------------------------------------------------

#[test]
fn the_strip_closes_itself_after_ten_seconds() {
    let mut state = state_at(noon());
    assert_two_due(&state);
    state.show_fallback(strip_for(STANDUP));
    assert_eq!(state.fallbacks[0].timeout, FALLBACK_TIMEOUT_SECONDS);

    let mut h = Harness::new(state, STRIP);
    h.rt.frame(FRAME);
    assert!(h.strip_mounted(), "the strip is on screen");
    assert_eq!(h.strip_text("timer", 0).as_deref(), Some("10s"));

    h.advance(9);
    assert!(h.strip_mounted(), "nine seconds is inside the window");
    assert_eq!(h.strip_text("timer", 0).as_deref(), Some("1s"));

    h.rt.state.effects.clear();
    h.advance(1);
    assert!(!h.strip_mounted(), "the strip closed itself at ten seconds");
    assert!(
        h.state()
            .effects
            .contains(&Effect::Close(Surface::Fallback)),
        "the surface was closed: {:?}",
        h.state().effects
    );
    assert!(
        !h.state().effects.iter().any(|effect| matches!(
            effect,
            Effect::PlayAlertSound { .. } | Effect::Cancel { .. } | Effect::SaveReminders
        )),
        "a timeout neither sounds, dismisses nor writes reminder state: {:?}",
        h.state().effects
    );
    assert_eq!(
        h.state().alert.count(),
        2,
        "a timeout never dismisses a meeting"
    );
}

#[test]
fn closing_a_strip_stops_only_its_own_clock() {
    let mut state = state_at(noon());
    state.show_fallback(strip_for(STANDUP));
    state.show_fallback(strip_for(DESIGN_REVIEW));

    let mut h = Harness::new(state, STACKED_STRIPS);
    h.rt.frame(FRAME);
    assert_eq!(h.strip_event(0).as_deref(), Some(STANDUP));
    assert_eq!(h.strip_event(1).as_deref(), Some(DESIGN_REVIEW));
    h.advance(3);
    h.press_strip("close", 0);

    assert_eq!(h.state().fallbacks.len(), 1, "the later strip survives");
    assert_eq!(
        h.strip_event(0).as_deref(),
        Some(DESIGN_REVIEW),
        "the later strip is the one left"
    );
    assert_eq!(
        h.strip_text("timer", 0).as_deref(),
        Some("7s"),
        "the later strip keeps its own deadline"
    );
    assert_eq!(
        h.state().alert.count(),
        2,
        "closing never dismisses a meeting"
    );
    assert!(
        !h.state()
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Cancel { .. })),
        "closing never cancels a reminder: {:?}",
        h.state().effects
    );

    h.advance(7);
    assert!(
        h.state().fallbacks.is_empty(),
        "the later strip expires on its own clock"
    );
    assert!(!h.strip_mounted(), "the closed strip does not come back");
}

#[test]
fn reopening_restarts_the_ten_seconds() {
    let mut state = state_at(noon());
    state.show_fallback(strip_for(STANDUP));

    let mut h = Harness::new(state, STRIP);
    h.rt.frame(FRAME);
    h.advance(9);
    h.press_strip("open-again", 0);
    assert_eq!(
        h.strip_text("timer", 0).as_deref(),
        Some("10s"),
        "reopening restarts the countdown"
    );

    h.advance(1);
    assert!(
        h.strip_mounted(),
        "the original deadline no longer closes it"
    );
    h.advance(8);
    assert!(h.strip_mounted(), "eight seconds after the reopen");
    h.advance(1);
    assert!(!h.strip_mounted(), "ten seconds after the reopen");
}

#[test]
fn dismissing_a_strip_dismisses_only_its_meeting_and_keeps_the_alert_on_screen() {
    let mut state = state_at(noon());
    state.show_fallback(strip_for(STANDUP));

    let mut h = Harness::new(state, STRIP);
    h.rt.frame(FRAME);
    h.press_strip("dismiss", 0);

    assert!(h.state().fallbacks.is_empty(), "the strip is gone");
    assert!(
        !h.state().due().iter().any(|event| event.id == STANDUP),
        "the joined meeting is dismissed"
    );
    assert!(
        h.state()
            .due()
            .iter()
            .any(|event| event.id == DESIGN_REVIEW),
        "the overlapping meeting is still due"
    );
    assert_eq!(
        h.state().surface,
        Surface::Alert,
        "the meeting that is still due keeps its full-screen alert"
    );
    assert_eq!(
        h.text("alert-title").as_deref(),
        Some("Projektstart"),
        "the remaining meeting is on screen"
    );
}

#[test]
fn each_overlapping_strip_keeps_its_own_deadline() {
    let mut state = state_at(noon());
    state.show_fallback(strip_for(STANDUP));
    state.show_fallback(strip_for(DESIGN_REVIEW));

    let mut h = Harness::new(state, STACKED_STRIPS);
    h.rt.frame(FRAME);
    // The Swift overlap scenario reopens repeatedly, and every reopen is a fresh ten seconds.
    h.advance(2);
    h.press_strip("open-again", 1);
    h.advance(2);
    h.press_strip("open-again", 1);
    assert_eq!(
        h.strip_text("timer", 1).as_deref(),
        Some("10s"),
        "the last reopen restarted the countdown"
    );

    h.advance(6); // t+10: the untouched strip's deadline.
    assert_eq!(
        h.state().fallbacks.len(),
        1,
        "the untouched strip closed at its own deadline: {:?}",
        h.state()
            .fallbacks
            .iter()
            .map(|strip| strip.state.event_id.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        h.strip_event(0).as_deref(),
        Some(DESIGN_REVIEW),
        "the reopened strip is still up"
    );
    assert_eq!(
        h.strip_text("timer", 0).as_deref(),
        Some("4s"),
        "its own clock, not the other strip's"
    );
    assert_eq!(h.state().alert.count(), 2, "no alert was dismissed");

    h.advance(4); // t+14: ten seconds after the last reopen.
    assert!(h.state().fallbacks.is_empty(), "the reopened strip expired");
}

#[test]
fn expiry_closes_every_due_strip_without_touching_alerts() {
    let mut state = state_at(noon());
    state.show_fallback(strip_for(STANDUP));
    state.show_fallback(strip_for(DESIGN_REVIEW));
    let due_before: Vec<String> = state.due().iter().map(|event| event.id.clone()).collect();

    let mut h = Harness::new(state, STACKED_STRIPS);
    h.rt.frame(FRAME);
    h.rt.state.effects.clear();
    h.advance(FALLBACK_TIMEOUT_SECONDS);

    assert!(h.state().fallbacks.is_empty(), "both strips expired");
    let closes = h
        .state()
        .effects
        .iter()
        .filter(|effect| **effect == Effect::Close(Surface::Fallback))
        .count();
    assert_eq!(
        closes,
        1,
        "one close, not one per strip: {:?}",
        h.state().effects
    );
    let due_after: Vec<String> = h
        .state()
        .due()
        .iter()
        .map(|event| event.id.clone())
        .collect();
    assert_eq!(due_after, due_before, "the reminder pipeline is untouched");
}

/// Class-wide: the deadline belongs to the strip's own span, not to the literal ten seconds.
#[test]
fn every_timeout_span_expires_at_its_own_deadline() {
    let now = noon();
    for span in [1_i64, 5, 10, 30, 300] {
        let mut strip = FallbackAlert::new(strip_for(STANDUP), now);
        strip.timeout = span;
        strip.shown_at = now;

        assert_eq!(strip.expires_at(), now + Duration::seconds(span));
        assert!(
            !strip.expired(strip.expires_at() - Duration::seconds(1)),
            "one second before the deadline, span {span}"
        );
        assert!(
            strip.expired(strip.expires_at()),
            "at the deadline, span {span}"
        );
        assert_eq!(strip.seconds_left(strip.expires_at()), 0, "floored at zero");
        assert_eq!(
            strip.seconds_left(strip.expires_at() + Duration::minutes(5)),
            0,
            "never negative, span {span}"
        );

        strip.reopen(now + Duration::seconds(span / 2 + 1));
        assert_eq!(
            strip.expires_at(),
            now + Duration::seconds(span / 2 + 1 + span),
            "reopening restarts the full span, {span}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Preview isolation, class-wide
// ---------------------------------------------------------------------------------------------

/// Everything an action must leave alone while a preview is open.
#[derive(Clone, Debug, PartialEq)]
struct Snapshot {
    surface: Surface,
    pane: SettingsPane,
    preview: Preview,
    presentation_mode: bool,
    default_lead: i64,
    sound_enabled: bool,
    due: Vec<String>,
    reminders: Vec<String>,
    fallbacks: usize,
    events: usize,
    confirming_dismiss: bool,
    show_snoozes: bool,
}

impl Snapshot {
    fn of(state: &State) -> Self {
        Self {
            surface: state.surface,
            pane: state.pane,
            preview: state.preview,
            presentation_mode: state.presentation_mode,
            default_lead: state.settings.default_lead,
            sound_enabled: state.settings.sound_enabled,
            due: state.derived.due.clone(),
            reminders: state
                .alert
                .reminders
                .iter()
                .map(|reminder| reminder.event.id.clone())
                .collect(),
            fallbacks: state.fallbacks.len(),
            events: state.events.len(),
            confirming_dismiss: state.alert.confirming_dismiss,
            show_snoozes: state.alert.show_snoozes,
        }
    }
}

/// Every action that touches the reminder pipeline, an alert, the agenda or the settings.
///
/// The preview contract is "only [`Action::ClosePreview`] applies", so the whole list is inert;
/// the reminder half is the part that could hurt someone if it leaked.
fn gated_actions(state: &State) -> Vec<Action> {
    let event = |id: &str| {
        state
            .event(id)
            .map(|event| event.id.clone())
            .unwrap_or_else(|| id.to_string())
    };
    let calendar = state
        .calendars
        .first()
        .map(|calendar| calendar.id.clone())
        .unwrap_or_default();
    vec![
        // The reminder pipeline.
        Action::Join,
        Action::Snooze(None),
        Action::Snooze(Some(SnoozeChoice {
            label: "30s".to_string(),
            seconds: 30,
        })),
        Action::RequestDismiss,
        Action::ConfirmDismiss,
        Action::CancelDismiss,
        Action::Mute,
        Action::SnoozeAll,
        Action::SelectAlert(1),
        Action::ToggleSnoozes,
        Action::AlertAgain(event(STANDUP)),
        Action::OpenEvent(event(DESIGN_REVIEW)),
        Action::FallbackOpenAgain,
        Action::FallbackDismiss,
        Action::FallbackClose,
        Action::FallbackOpenAgainAt(0),
        Action::FallbackDismissAt(0),
        Action::FallbackCloseAt(0),
        // The agenda and the settings, which a preview must not disturb either.
        Action::OpenSettings,
        Action::CloseSettings,
        Action::OpenNewEvent,
        Action::ToggleMonth,
        Action::ToggleHealth,
        Action::PerformHealth(crate::state::HealthAction::Refresh),
        Action::TogglePresentation(true),
        Action::SelectPane(SettingsPane::Alerts),
        Action::SetLead(300),
        Action::SetSnooze(300),
        Action::SetSound(true),
        Action::SetBrowser(BrowserKind::Safari),
        Action::SetCalendarSelected {
            calendar,
            selected: false,
        },
        Action::PreviewMenu,
        Action::RetryPersistence,
        // Re-opening a preview is not its exit either.
        Action::PreviewAlert,
    ]
}

/// Class-wide: [`State::dispatch`] applies nothing but [`Action::ClosePreview`] while a preview
/// is open, so no action can act on a real meeting or leave work queued for after it closes.
#[test]
fn a_preview_accepts_only_its_own_exit() {
    let mut state = state_at(noon());
    assert_two_due(&state);
    state.preview = Preview::Alert;

    let mut h = Harness::new(state, Surface::Alert.size());
    h.rt.frame(FRAME);
    let before = Snapshot::of(h.state());

    for action in gated_actions(h.state()) {
        h.rt.state.effects.clear();
        let label = format!("{action:?}");
        let returned = h.rt.state.dispatch(action);
        h.rt.frame(FRAME);

        assert_eq!(
            Snapshot::of(h.state()),
            before,
            "{label} must change nothing while a preview is open"
        );
        assert!(
            returned.is_empty(),
            "{label} must report no effect while a preview is open: {returned:?}"
        );
        assert!(
            h.state().effects.is_empty(),
            "{label} must queue no work while a preview is open: {:?}",
            h.state().effects
        );
    }
    assert_eq!(
        h.state().alert.count(),
        2,
        "both live meetings keep their alert"
    );
}

#[test]
fn a_preview_never_replaces_a_live_alert() {
    let mut state = state_at(noon());
    assert_two_due(&state);
    state.dispatch(Action::PreviewAlert);

    let mut h = Harness::new(state, Surface::Alert.size());
    h.rt.frame(FRAME);
    assert!(
        h.rt.find("alert-preview").is_none(),
        "a preview may not hide a meeting that needs attention"
    );
    assert!(h.rt.find("alert-title").is_some(), "the live alert stays");
    assert_eq!(h.state().alert.count(), 2);
}

#[test]
fn a_preview_stays_in_the_settings_window() {
    let mut state = state_at(noon());
    state.surface = Surface::Settings;
    state.pane = SettingsPane::Alerts;

    let mut h = Harness::settings(state);
    h.rt.frame(FRAME);
    h.press("preview-alert");

    assert_eq!(h.state().preview, Preview::Alert);
    assert_eq!(
        h.state().surface,
        Surface::Settings,
        "the Swift preview is a sheet in Settings; the window must not be replaced"
    );
    assert!(
        h.rt.find("close-preview").is_some(),
        "the Done control must stay reachable to leave the preview"
    );
    assert_eq!(h.state().alert.count(), 2, "the live alert is untouched");
}

#[test]
fn closing_a_preview_ends_it() {
    let mut state = state_at(noon());
    state.surface = Surface::Settings;
    state.preview = Preview::Alert;

    let mut h = Harness::settings(state);
    h.rt.frame(FRAME);
    assert!(h.rt.find("close-preview").is_some(), "Done is mounted");

    h.press("close-preview");
    assert_eq!(h.state().preview, Preview::Off);
}

// ---------------------------------------------------------------------------------------------
// Launch outcomes: urgent falls back, calm failures stay visible
// ---------------------------------------------------------------------------------------------

#[test]
fn an_urgent_join_falls_back_to_the_default_profile_and_says_so() {
    let mut state = state_at(noon());
    assert_two_due(&state);
    assert_eq!(state.settings.browser.browser, BrowserKind::Chrome);
    assert_eq!(
        state.settings.browser.profile.as_deref(),
        Some("profile-work"),
        "the demo joins through a profile the demo host does not have"
    );
    select(&mut state, STANDUP);

    let mut h = Harness::new(state, Surface::Alert.size());
    h.rt.frame(FRAME);
    h.rt.state.effects.clear();
    h.press("alert-join");

    // The alert's Join carries the urgency; the shell decides what the launch did.
    let services = shell::DemoServices::new();
    let report = shell::run(&services, h.state(), h.state().effects.clone());
    assert!(
        report
            .carried
            .iter()
            .any(|carried| matches!(&carried.effect, Effect::OpenMeeting { urgent: true, .. })),
        "the alert's join reached the shell as urgent: {:?}",
        report.carried
    );
    assert_eq!(report.strips.len(), 1, "one join, one strip");
    let strip = report.strips.first().expect("the strip").clone();
    assert_eq!(
        strip.event_id.as_deref(),
        Some(STANDUP),
        "the strip names the meeting it is about"
    );
    assert!(
        strip.error.is_none(),
        "an urgent profile fallback opened the meeting: {strip:?}"
    );
    let warning = strip
        .warning
        .clone()
        .unwrap_or_else(|| panic!("the fallback is announced: {strip:?}"));
    assert!(
        warning.contains("profile-work"),
        "the profile is named: {warning}"
    );
    assert!(
        warning.contains("default"),
        "the fallback is named: {warning}"
    );
    assert_eq!(strip.opened_in, "Google Chrome");
    let recorded = services.recorded();
    assert!(
        recorded
            .iter()
            .any(|event| event.starts_with("open -b com.google.Chrome")),
        "the meeting opened through the browser bundle: {recorded:?}"
    );
    assert!(
        !recorded
            .iter()
            .any(|event| event.contains("--profile-directory")),
        "the vanished profile was not used: {recorded:?}"
    );
    assert!(
        recorded.iter().all(|event| {
            event.starts_with("open ")
                || event.starts_with("run ")
                || event.starts_with("spawn ")
                || event.starts_with("login item ")
                || event.starts_with("post ")
        }),
        "a demo run only records: {recorded:?}"
    );

    // The strip the shell pushes keeps that warning above its own actions.
    h.apply(&report);
    assert_eq!(
        h.strip_text("headline", 0).as_deref(),
        Some("Geöffnet in Google Chrome")
    );
    assert_eq!(h.strip_text("detail", 0).as_deref(), Some(warning.as_str()));
    assert_eq!(
        h.state().alert.count(),
        1,
        "joining stops the joined meeting's alert, and the strip hides nothing else"
    );
    assert!(
        h.state()
            .alert
            .reminders
            .iter()
            .any(|reminder| reminder.event.id == DESIGN_REVIEW),
        "the overlapping meeting keeps its alert behind the strip"
    );
}

#[test]
fn a_calm_join_that_fails_stays_visible() {
    let mut state = state_at(noon());
    state.surface = Surface::Agenda;
    assert_two_due(&state);

    let mut h = Harness::new(state, Surface::Agenda.size());
    h.rt.frame(FRAME);
    h.rt.state.effects.clear();
    // The journey starts at the agenda's own control, found by its accessible role and name.
    press_role(&mut h.rt, "button", "Beitreten");
    h.rt.frame(FRAME);
    assert_eq!(
        h.state().last_action(),
        Some(&Action::OpenEvent(STANDUP.to_string())),
        "the agenda's Join dispatches the calm open"
    );

    let services = shell::DemoServices::new();
    let report = shell::run(&services, h.state(), h.state().effects.clone());
    assert!(
        report
            .carried
            .iter()
            .any(|carried| matches!(&carried.effect, Effect::OpenMeeting { urgent: false, .. })),
        "a join from the agenda reaches the shell as calm: {:?}",
        report.carried
    );
    assert_eq!(report.strips.len(), 1, "one calm join, one strip");
    let strip = report.strips.first().expect("the strip").clone();
    assert_eq!(strip.event_id.as_deref(), Some(STANDUP));
    assert!(
        strip.warning.is_none(),
        "a calm join does not silently switch profiles: {strip:?}"
    );
    let detail = strip
        .error
        .clone()
        .unwrap_or_else(|| panic!("a failure carries its reason: {strip:?}"));

    h.apply(&report);
    assert!(h.state().fallbacks.is_empty());
    assert_eq!(h.state().warnings.status.as_deref(), Some(detail.as_str()));
    assert_eq!(
        h.state().alert.count(),
        2,
        "a failed calm join hides nothing"
    );
}

// ---------------------------------------------------------------------------------------------
// Reopen and join intents
// ---------------------------------------------------------------------------------------------

#[test]
fn reopening_a_strip_opens_the_meeting_again() {
    let mut state = state_at(noon());
    state.show_fallback(strip_for(STANDUP));
    let mut h = Harness::new(state, STRIP);
    h.rt.frame(FRAME);

    h.rt.state.effects.clear();
    h.press_strip("open-again", 0);

    assert!(
        h.state().effects.iter().any(|effect| matches!(
            effect,
            Effect::OpenMeeting {
                url: Some(url),
                urgent: true,
                ..
            } if url == MEET
        )),
        "\"Open again\" must open the meeting link urgently; it produced {:?}",
        h.state().effects
    );
}

#[test]
fn joining_a_meeting_stops_its_alert_and_keeps_the_others() {
    let mut state = state_at(noon());
    assert_two_due(&state);
    select(&mut state, DESIGN_REVIEW);

    let mut h = Harness::new(state, Surface::Alert.size());
    h.rt.frame(FRAME);
    h.press("alert-join");

    assert_two_due(h.state());
    let now = h.state().now;
    shell::poll_demo(&mut h.rt.state, now);
    assert_eq!(h.state().fallbacks.len(), 1);
    assert!(h.state().fallbacks[0].state.error.is_none());
    h.dispatch(Action::FallbackClose);
    assert!(
        !h.state()
            .alert
            .reminders
            .iter()
            .any(|reminder| reminder.event.id == DESIGN_REVIEW),
        "the joined meeting stops alerting; reminders: {:?}",
        h.state()
            .alert
            .reminders
            .iter()
            .map(|reminder| reminder.event.id.clone())
            .collect::<Vec<_>>()
    );
    assert!(
        h.state()
            .alert
            .reminders
            .iter()
            .any(|reminder| reminder.event.id == STANDUP),
        "the overlapping meeting keeps its alert"
    );
    assert_eq!(h.state().surface, Surface::Alert);
}

// ---------------------------------------------------------------------------------------------
// The alert pipeline follows the scheduler's wake
// ---------------------------------------------------------------------------------------------

#[test]
fn a_snooze_returns_on_the_scheduler_clock_not_the_minute() {
    let mut state = state_at(noon());
    assert_two_due(&state);
    select(&mut state, STANDUP);
    state.dispatch(Action::Snooze(Some(SnoozeChoice {
        label: "30s".to_string(),
        seconds: 30,
    })));
    assert!(
        !state.due().iter().any(|event| event.id == STANDUP),
        "the meeting is snoozed"
    );

    // The scheduler's wake is 12:00:30; the app's clock reaches it well inside the minute.
    state.advance(noon() + Duration::seconds(31));

    assert!(
        state.due().iter().any(|event| event.id == STANDUP),
        "a 30 s snooze returns at 12:00:30, not at the next minute boundary"
    );
}
