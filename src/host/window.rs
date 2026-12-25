//! Which window and which overlays a state asks for.
//!
//! Ownership: the Host worker. This is pure policy: it reads a state and a belief about what is
//! on screen, and returns the operations that close the gap. It starts nothing, opens nothing and
//! touches no platform API, so every rule below is tested without a window.
//!
//! The menu-bar app owns three surfaces, and each one is a different native object:
//!
//! - the **window** carries Settings and the read-only migration report;
//! - the **alert overlays** carry a due meeting across every display, so a full-screen alert
//!   cannot land on a monitor the person is not looking at;
//! - the **join strip** is one small overlay above the alerts.
//!
//! The window is not a fallback for a missing overlay: closing the strip or the alert never
//! closes the window, and the window never dismisses a meeting.

use std::time::Duration;

use chrono::Local;
use meeting_shield::state::{Action, State, Surface};

/// What the host believes is on screen right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    /// The agenda, settings or migration window.
    pub window: bool,
    /// The full-screen alert overlays, one per display.
    pub alert: bool,
    pub compact: bool,
    /// The join strip.
    pub strip: bool,
}

impl Shown {
    /// The startup belief: nothing has been shown yet.
    pub fn nothing() -> Self {
        Self {
            window: false,
            alert: false,
            compact: false,
            strip: false,
        }
    }
}

// Native navigation bypasses the sheet's own close button. Leave preview
// through the reducer before routing, or it will reject every other action.
fn close_preview(state: &mut State) {
    if state.preview.is_alert() {
        state.dispatch(Action::ClosePreview);
    }
}

pub(super) fn show_agenda(state: &mut State) {
    close_preview(state);
    state.surface = Surface::Agenda;
}

pub(super) fn close_primary(state: &mut State) {
    close_preview(state);
    if matches!(state.surface, Surface::Settings | Surface::Migration) {
        state.surface = Surface::Agenda;
    }
}

/// Coalesce requests while the shield, join strip or browser recovery owns
/// attention. A second reopen still needs focus when Settings is already up.
#[derive(Default)]
pub(super) struct SettingsRequest(bool);

impl SettingsRequest {
    pub fn startup(&mut self, tray_available: bool) {
        self.0 |= !tray_available;
    }

    pub fn request(&mut self) {
        self.0 = true;
    }

    pub fn apply(&mut self, state: &mut State, shown: Shown) -> bool {
        if !self.0 || shown.alert || shown.strip || state.browser_failure().is_some() {
            return false;
        }
        self.0 = false;
        close_preview(state);
        state.surface = Surface::Settings;
        true
    }
}

/// What has to be on screen for `state`.
///
/// `alert_shown` is what is on screen now. Once an alert is up, a wake (and its grace window)
/// does not retract it: grace holds a *new* alert back, it never takes away one the person is
/// already looking at.
pub fn desired(state: &State, grace_active: bool, alert_shown: bool) -> Shown {
    desired_with_recovery(
        state,
        grace_active,
        alert_shown,
        state.browser_failure().is_some(),
    )
}

fn desired_with_recovery(
    state: &State,
    grace_active: bool,
    alert_shown: bool,
    recovery: bool,
) -> Shown {
    let alert_due = !state.alert.is_empty();
    let window = matches!(state.surface, Surface::Settings | Surface::Migration);
    let alert = alert_due
        && (state.notification.selected.is_some()
            || (!state.presentation_mode && (!grace_active || alert_shown)));
    Shown {
        window,
        compact: meeting_shield::alerts::shows_compact(state),
        alert,
        // A menu join can lose focus before the browser reports failure. Keep
        // a native surface alive even after the underlying join strip expires.
        strip: if recovery {
            !alert && !window
        } else {
            state.notification.alternate.is_some()
                || (state.surface == Surface::Fallback && !state.fallbacks.is_empty())
        },
    }
}

/// One change the host must carry out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    OpenWindow,
    HideWindow,
    PresentAlert,
    CloseAlert,
    PresentFallback,
    CloseFallback,
}

/// The operations that turn `previous` into `next`, in the order they are applied.
pub fn plan(previous: Option<Shown>, next: Shown) -> Vec<Op> {
    let previous = previous.unwrap_or_else(Shown::nothing);
    let mut ops = Vec::new();
    // Alerts first: the strip is raised above them afterwards.
    match (previous.alert, next.alert) {
        (false, true) => ops.push(Op::PresentAlert),
        (true, true) if previous.compact != next.compact => ops.push(Op::PresentAlert),
        (true, false) => ops.push(Op::CloseAlert),
        _ => {}
    }
    match (previous.strip, next.strip) {
        (false, true) => ops.push(Op::PresentFallback),
        (true, false) => ops.push(Op::CloseFallback),
        _ => {}
    }
    match (previous.window, next.window) {
        (false, true) => ops.push(Op::OpenWindow),
        (true, false) => ops.push(Op::HideWindow),
        _ => {}
    }
    ops
}

// ---------------------------------------------------------------------------------------------
// Strip timeouts
// ---------------------------------------------------------------------------------------------
//
// A join strip lives ten seconds from the instant it opened, and each strip owns that clock:
// opening a second strip does not restart the first, and closing one never touches another. The
// app rests between turns, so the host has to ask for the turn that ends the strip — an idle app
// that waits for the next pointer event would leave a strip on screen past its time.

/// One deadline a turn must arm, in the form the runtime takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// Wake at this wall-clock instant, in Unix milliseconds.
    AtUnixMillis(i64),
    /// Wake after this long, on the monotonic clock.
    After(Duration),
    /// Nothing left to wait for: disarm the key.
    Cancel,
}

/// The earliest strip expiry, the one that closes next.
fn earliest_expiry(state: &State) -> Option<chrono::DateTime<Local>> {
    state.fallbacks.iter().map(|strip| strip.expires_at()).min()
}

/// The wake that ends the next strip.
///
/// The deadline is the strip's own instant, rounded up to the millisecond, so the wake never
/// arrives before the strip is due to close. Whichever strips are up, only the earliest matters:
/// when it closes, the next turn arms the following one.
pub fn strip_expiry_wake(state: &State) -> Wake {
    let Some(deadline) = earliest_expiry(state) else {
        return Wake::Cancel;
    };
    let beyond_millis = deadline.timestamp_subsec_nanos() % 1_000_000 != 0;
    Wake::AtUnixMillis(deadline.timestamp_millis() + i64::from(beyond_millis))
}

/// The wake that repaints the countdown on its next whole second.
///
/// The strip shows the seconds it has left, so the view has to be rebuilt as each one ends, even
/// with no input. A strip whose deadline has already passed asks for an immediate turn instead,
/// which is the turn that closes it.
pub fn strip_tick_wake(state: &State, now: chrono::DateTime<Local>) -> Wake {
    state
        .fallbacks
        .iter()
        .map(|strip| {
            let remaining = strip.expires_at() - now;
            if remaining <= chrono::Duration::zero() {
                return Duration::from_millis(1);
            }
            match remaining.subsec_nanos() {
                0 => Duration::from_secs(1),
                nanos => Duration::from_nanos(nanos as u64),
            }
        })
        .min()
        .map_or(Wake::Cancel, Wake::After)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_shield::{demo, state::Settings};

    fn alert_state() -> State {
        demo::state()
    }

    fn quiet_state() -> State {
        let mut state = demo::state();
        state.events.clear();
        state.refresh();
        state
    }

    #[test]
    fn leaving_preview_via_native_close_tray_or_reopen_restores_actions() {
        for route in ["close", "tray", "reopen"] {
            let mut state = quiet_state();
            state.surface = Surface::Settings;
            state.dispatch(Action::PreviewAlert);
            state.take_effects();
            assert!(state.preview.is_alert());
            let mut request = SettingsRequest::default();
            if route != "reopen" {
                if route == "close" {
                    close_primary(&mut state);
                } else {
                    show_agenda(&mut state);
                }
                assert_eq!(state.surface, Surface::Agenda);
                assert_eq!(state.last_action(), Some(&Action::ClosePreview), "{route}");
                let expanded = state.month.expanded;
                state.dispatch(Action::ToggleMonth);
                assert_ne!(state.month.expanded, expanded);
            }
            request.request();
            let shown = desired(&state, false, false);
            assert!(request.apply(&mut state, shown));
            assert_eq!(state.surface, Surface::Settings);
            assert!(!state.preview.is_alert(), "{route}");
            assert!(state.take_effects().is_empty());
            state.dispatch(Action::CloseSettings);
            assert_eq!(state.surface, Surface::Agenda);
        }
    }

    #[test]
    fn closing_primary_during_a_real_alert_keeps_its_selection_and_effects() {
        let mut state = alert_state();
        state.surface = Surface::Alert;
        let due = state.derived.due.clone();
        let selected = state.alert.selected;
        let effects = state.effects.clone();
        close_primary(&mut state);
        assert_eq!(state.surface, Surface::Alert);
        assert_eq!(state.derived.due, due);
        assert_eq!(state.alert.selected, selected);
        assert_eq!(state.effects, effects);
        assert!(desired(&state, false, true).alert);
    }

    #[test]
    fn login_is_quiet_but_tray_failure_and_each_reopen_request_focus() {
        let mut state = quiet_state();
        let mut request = SettingsRequest::default();
        request.startup(true);
        assert!(!request.apply(&mut state, Shown::nothing()));
        assert_eq!(state.surface, Surface::Agenda);
        request.startup(false);
        assert!(request.apply(&mut state, Shown::nothing()));
        assert_eq!(state.surface, Surface::Settings);
        let shown = desired(&state, false, false);
        assert!(!request.apply(&mut state, shown));
        request.request();
        assert!(request.apply(&mut state, shown));
        assert!(!request.apply(&mut state, shown));
        state.surface = Surface::Agenda;
        request.request();
        assert!(request.apply(&mut state, Shown::nothing()));
        assert_eq!(state.surface, Surface::Settings);
    }

    #[test]
    fn reopen_waits_for_shield_and_strip_without_dismissing_either() {
        let mut state = alert_state();
        state.surface = Surface::Alert;
        let due = state.derived.due.clone();
        let mut request = SettingsRequest::default();
        request.request();
        let shown = desired(&state, false, true);
        assert!(!request.apply(&mut state, shown));
        assert_eq!(state.surface, Surface::Alert);
        assert_eq!(state.derived.due, due);
        let mut state = quiet_state();
        state.show_fallback(demo::fallback());
        let shown = desired(&state, false, false);
        assert!(shown.strip);
        assert!(!request.apply(&mut state, shown));
        assert_eq!(state.fallbacks.len(), 1);
        assert!(request.apply(&mut quiet_state(), Shown::nothing()));
    }

    #[test]
    fn a_menu_bar_start_shows_nothing() {
        let state = quiet_state();
        let next = desired(&state, false, false);

        assert_eq!(plan(None, next), Vec::<Op>::new());
        assert_eq!(next, Shown::nothing());
    }

    #[test]
    fn recovery_survives_menu_blur_and_strip_expiry_without_covering_a_shield() {
        let mut state = quiet_state();
        state.surface = Surface::Agenda;
        let recovery = desired_with_recovery(&state, false, false, true);
        assert_eq!(plan(None, recovery), [Op::PresentFallback]);
        assert_eq!(
            plan(Some(recovery), desired(&state, false, false)),
            [Op::CloseFallback]
        );
        state.surface = Surface::Settings;
        assert_eq!(
            plan(None, desired_with_recovery(&state, false, false, true)),
            [Op::OpenWindow]
        );
        let mut shield = alert_state();
        shield.show_fallback(demo::fallback());
        let live = desired_with_recovery(&shield, false, false, true);
        assert!(live.alert && !live.strip);
        shield.presentation_mode = true;
        let quiet = desired_with_recovery(&shield, false, false, true);
        assert!(quiet.strip && !quiet.alert);
    }

    #[test]
    fn opening_settings_opens_the_window_and_leaving_it_closes_it() {
        let mut state = quiet_state();
        state.surface = Surface::Settings;
        let opened = desired(&state, false, false);
        assert_eq!(plan(None, opened), vec![Op::OpenWindow]);

        state.surface = Surface::Agenda;
        let closed = desired(&state, false, opened.alert);
        assert_eq!(plan(Some(opened), closed), vec![Op::HideWindow]);
    }

    #[test]
    fn the_migration_report_opens_the_same_window() {
        let mut state = quiet_state();
        state.surface = Surface::Migration;
        assert_eq!(
            plan(None, desired(&state, false, false)),
            vec![Op::OpenWindow]
        );
    }

    #[test]
    fn compact_resizes_existing_alert_then_restores_it_without_dismissal() {
        let mut state = alert_state();
        let full = desired(&state, false, false);
        state.dispatch(meeting_shield::state::Action::ToggleCompact);
        let compact = desired(&state, false, true);
        assert_eq!(plan(Some(full), compact), [Op::PresentAlert]);
        assert!(plan(Some(compact), compact).is_empty());
        state.advance(state.now + chrono::Duration::seconds(90));
        assert_eq!(
            plan(Some(compact), desired(&state, false, true)),
            [Op::PresentAlert]
        );
    }

    #[test]
    fn an_alert_presents_once_and_closes_once() {
        let state = alert_state();
        let up = desired(&state, false, false);
        assert!(up.alert, "the demo has a due meeting");
        assert_eq!(plan(None, up), vec![Op::PresentAlert]);

        assert_eq!(
            plan(Some(up), desired(&state, false, up.alert)),
            Vec::<Op>::new(),
            "a second turn presents nothing twice"
        );

        let quiet = quiet_state();
        assert_eq!(
            plan(Some(up), desired(&quiet, false, up.alert)),
            vec![Op::CloseAlert]
        );
    }

    #[test]
    fn an_alert_rides_through_the_surface_that_raised_it() {
        let mut state = alert_state();
        // The reducer moves the surface to Alert when the first reminder is due.
        state.surface = Surface::Alert;
        let up = desired(&state, false, false);
        assert!(up.alert);
        assert!(
            !up.window,
            "the alert is an overlay, not the settings window"
        );
    }

    #[test]
    fn presentation_mode_hides_existing_and_new_overlays_without_losing_due_meetings() {
        let mut state = alert_state();
        let up = desired(&state, false, false);
        let before = state.derived.due.clone();
        state.presentation_mode = true;
        for grace in [false, true] {
            let hidden = desired(&state, grace, true);
            assert_eq!(plan(Some(up), hidden), vec![Op::CloseAlert]);
            assert!(!desired(&state, grace, false).alert);
        }
        state.presentation_mode = false;
        assert!(desired(&state, false, false).alert);
        assert_eq!(before, state.derived.due);
    }

    #[test]
    fn quiet_reminder_is_private_until_the_person_asks_to_see_it() {
        let mut state = alert_state();
        state.presentation_mode = true;
        state.notification.alternate = state.derived.due.first().cloned();
        let private = desired(&state, true, false);
        assert!(private.strip && !private.alert);
        state.notification.selected = state.notification.alternate.take();
        let requested = desired(&state, true, false);
        assert!(requested.alert && !requested.strip);
    }

    #[test]
    fn wake_grace_holds_a_new_alert_back() {
        let state = alert_state();
        let held = desired(&state, true, false);
        assert!(!held.alert, "grace suppresses the new alert");
        assert_eq!(plan(None, held), Vec::<Op>::new());

        let after = desired(&state, false, held.alert);
        assert_eq!(
            plan(Some(held), after),
            vec![Op::PresentAlert],
            "the alert appears when grace ends"
        );
    }

    #[test]
    fn wake_grace_never_retracts_an_alert_already_on_screen() {
        let state = alert_state();
        let up = desired(&state, false, false);
        let woken = desired(&state, true, up.alert);

        assert!(woken.alert);
        assert_eq!(plan(Some(up), woken), Vec::<Op>::new());
    }

    #[test]
    fn a_join_strip_opens_and_closes_without_touching_the_alert() {
        let mut state = alert_state();
        state.surface = Surface::Alert;
        let up = desired(&state, false, false);
        assert!(up.alert);

        state.show_fallback(demo::fallback());
        state.effects.clear();
        let strip = desired(&state, false, up.alert);
        assert!(strip.strip, "the strip is up");
        assert!(strip.alert, "the alert behind it stays up");
        assert_eq!(plan(Some(up), strip), vec![Op::PresentFallback]);

        // A timeout puts the strip away; the meeting's alert is untouched.
        state.now += chrono::Duration::seconds(11);
        assert_eq!(state.expire_fallbacks(), 1, "the ten seconds elapsed");
        state.effects.clear();
        let after = desired(&state, false, strip.alert);
        assert!(!after.strip);
        assert!(after.alert);
        assert_eq!(plan(Some(strip), after), vec![Op::CloseFallback]);
    }

    #[test]
    fn every_transition_is_reached_by_a_state() {
        // The plan is a total diff: each op has a state that produces it.
        let quiet = quiet_state();
        let mut settings = quiet.clone();
        settings.surface = Surface::Settings;
        let alert = alert_state();
        let mut strip = alert.clone();
        strip.show_fallback(demo::fallback());
        strip.effects.clear();

        let reached: Vec<Op> = [
            (None, desired(&settings, false, false)),
            (None, desired(&alert, false, false)),
            (None, desired(&strip, false, true)),
            (
                Some(desired(&settings, false, false)),
                desired(&quiet, false, false),
            ),
            (
                Some(desired(&alert, false, false)),
                desired(&quiet, false, true),
            ),
            (
                Some(desired(&strip, false, true)),
                desired(&alert, false, true),
            ),
        ]
        .into_iter()
        .flat_map(|(previous, next)| plan(previous, next))
        .collect();

        for op in [
            Op::OpenWindow,
            Op::HideWindow,
            Op::PresentAlert,
            Op::CloseAlert,
            Op::PresentFallback,
            Op::CloseFallback,
        ] {
            assert!(reached.contains(&op), "{op:?} is unreachable");
        }
    }

    #[test]
    fn a_state_with_no_settings_change_carries_nothing() {
        let mut state = quiet_state();
        state.settings = Settings::default();
        assert_eq!(plan(None, desired(&state, false, false)), Vec::<Op>::new());
    }
}

/// The strip's own clock: exact expiry, a live countdown, and one strip at a time.
///
/// Every case below is injected: the state carries the instant the strip opened, and no test
/// reads the wall clock or starts a window.
#[cfg(test)]
mod timeout_tests {
    use super::*;
    use chrono::{DateTime, Duration as ChronoDuration, TimeZone};
    use meeting_shield::demo;
    use meeting_shield::state::FallbackState;

    /// A local instant from a Unix second and a nanosecond offset.
    fn instant(seconds: i64, nanos: u32) -> DateTime<Local> {
        DateTime::from_timestamp(seconds, nanos)
            .expect("a valid instant")
            .with_timezone(&Local)
    }

    /// A state whose strips opened at the given instants, oldest first.
    fn strips_at(openings: &[DateTime<Local>]) -> State {
        let mut state = demo::state();
        state.effects.clear();
        for opening in openings {
            state.now = *opening;
            state.show_fallback(demo::fallback());
        }
        state.effects.clear();
        state
    }

    #[test]
    fn a_strip_closes_inside_its_second_and_not_at_the_next_one() {
        // Opened half a second into the clock, so its ten seconds end half a second in too.
        let launch = instant(1_000_000, 500_000_000);
        let mut state = strips_at(&[launch]);
        let deadline = state.fallbacks[0].expires_at();
        assert_eq!(deadline, launch + ChronoDuration::seconds(10));

        // The turn one millisecond early is in the same wall-clock second as the deadline.
        state.advance(deadline - ChronoDuration::milliseconds(1));
        assert_eq!(state.fallbacks.len(), 1, "not due yet");
        assert_eq!(state.fallbacks[0].seconds_left(state.now), 1);
        assert_eq!(
            deadline.timestamp(),
            (deadline - ChronoDuration::milliseconds(1)).timestamp(),
            "both turns fall in one second, which is what made the strip late"
        );

        assert!(state.advance(deadline), "the deadline turn repaints");
        assert!(
            state.fallbacks.is_empty(),
            "the strip outlived its ten seconds"
        );
    }

    #[test]
    fn the_clock_moves_on_a_sub_second_step() {
        let launch = instant(1_000_000, 0);
        let mut state = strips_at(&[launch]);
        let later = launch + ChronoDuration::milliseconds(250);

        state.advance(later);

        assert_eq!(state.now, later, "the clock must move inside a second");
    }

    #[test]
    fn a_strip_is_closed_by_the_turn_at_its_deadline_after_an_early_turn() {
        // The sequence a real app sees: a wake 200 ms before the deadline, then the deadline.
        let launch = instant(1_000_000, 200_000_000);
        let mut state = strips_at(&[launch]);
        let deadline = state.fallbacks[0].expires_at();

        state.advance(deadline - ChronoDuration::milliseconds(200));
        assert_eq!(state.fallbacks.len(), 1);

        state.advance(deadline);
        assert!(state.fallbacks.is_empty());
    }

    #[test]
    fn a_newer_strip_can_tick_before_the_earliest_expiry_ticks() {
        let first = instant(1_000_000, 0);
        let second = first + ChronoDuration::milliseconds(400);
        let state = strips_at(&[first, second]);
        assert_eq!(
            strip_tick_wake(&state, first + ChronoDuration::milliseconds(1100)),
            Wake::After(Duration::from_millis(300))
        );
    }

    #[test]
    fn staggered_strips_expire_one_at_a_time_and_rearm_to_the_next() {
        let first = instant(1_000_000, 0);
        let second = first + ChronoDuration::seconds(3);
        let mut state = strips_at(&[first, second]);
        assert_eq!(state.fallbacks.len(), 2);
        let first_deadline = state.fallbacks[0].expires_at();
        let second_deadline = state.fallbacks[1].expires_at();

        assert_eq!(
            strip_expiry_wake(&state),
            Wake::AtUnixMillis(first_deadline.timestamp_millis()),
            "the next wake is the first strip's own deadline"
        );

        state.advance(first_deadline);
        assert_eq!(state.fallbacks.len(), 1, "only the first strip closed");
        assert_eq!(
            state.fallbacks[0].expires_at(),
            second_deadline,
            "closing one strip never restarts another"
        );
        assert_eq!(
            strip_expiry_wake(&state),
            Wake::AtUnixMillis(second_deadline.timestamp_millis())
        );

        state.advance(second_deadline);
        assert!(state.fallbacks.is_empty());
        assert_eq!(strip_expiry_wake(&state), Wake::Cancel);
        assert_eq!(strip_tick_wake(&state, state.now), Wake::Cancel);
    }

    #[test]
    fn the_expiry_wake_rounds_up_to_the_millisecond() {
        // 123.456789 s: the wake must not arrive before the strip's own instant.
        let launch = instant(1_000_000, 123_456_789);
        let state = strips_at(&[launch]);
        let deadline = state.fallbacks[0].expires_at();

        assert_eq!(deadline.timestamp_millis(), 1_000_010_123);
        assert_eq!(
            strip_expiry_wake(&state),
            Wake::AtUnixMillis(1_000_010_124),
            "rounded up, never earlier than the deadline"
        );
    }

    #[test]
    fn the_countdown_wake_lands_on_the_next_whole_second() {
        let launch = instant(1_000_000, 500_000_000);
        let state = strips_at(&[launch]);
        let deadline = launch + ChronoDuration::seconds(10);

        assert_eq!(
            strip_tick_wake(&state, launch),
            Wake::After(Duration::from_millis(1000)),
            "the countdown's next whole second is a full one away"
        );
        assert_eq!(
            strip_tick_wake(&state, launch + ChronoDuration::milliseconds(400)),
            Wake::After(Duration::from_millis(600)),
            "the tick waits only for the rest of the second"
        );
        assert_eq!(
            strip_tick_wake(&state, deadline - ChronoDuration::seconds(2)),
            Wake::After(Duration::from_millis(1000)),
            "exactly on a boundary waits a whole second, never zero"
        );
        assert_eq!(
            strip_tick_wake(&state, deadline),
            Wake::After(Duration::from_millis(1)),
            "at the deadline the turn that closes it is the next one"
        );
    }

    #[test]
    fn no_strip_has_nothing_to_wait_for() {
        let state = State::default();
        assert_eq!(strip_expiry_wake(&state), Wake::Cancel);
        assert_eq!(strip_tick_wake(&state, Local::now()), Wake::Cancel);
    }

    #[test]
    fn the_wakes_come_from_the_strips_not_from_the_launch() {
        // A demo launch and a production-shaped start arm the same way: the strip owns the clock.
        let demo_state = strips_at(&[instant(1_000_000, 0)]);

        let mut production = State::default();
        production.now = instant(1_000_000, 0);
        production.show_fallback(FallbackState::default());
        production.effects.clear();

        for state in [demo_state, production] {
            assert!(
                matches!(strip_expiry_wake(&state), Wake::AtUnixMillis(_)),
                "every strip arms its expiry"
            );
            assert!(
                matches!(strip_tick_wake(&state, state.now), Wake::After(_)),
                "and its countdown"
            );
        }
    }

    #[test]
    fn the_plan_is_the_same_on_a_turn_where_nothing_else_changed() {
        // Arming is not conditional on a repaint: an idle turn asks for the same deadline.
        let launch = instant(1_000_000, 0);
        let state = strips_at(&[launch]);

        assert_eq!(strip_expiry_wake(&state), strip_expiry_wake(&state));
        assert_eq!(
            strip_tick_wake(&state, launch + ChronoDuration::milliseconds(500)),
            strip_tick_wake(&state, launch + ChronoDuration::milliseconds(500))
        );
    }

    #[test]
    fn a_time_zone_boundary_does_not_shorten_a_strip() {
        // Arithmetic stays absolute across a DST change: ten seconds is ten seconds.
        let launch = Local
            .with_ymd_and_hms(2026, 3, 29, 1, 59, 55)
            .single()
            .expect("a local instant");
        let state = strips_at(&[launch]);
        let deadline = state.fallbacks[0].expires_at();

        assert_eq!(deadline, launch + ChronoDuration::seconds(10));
        assert_eq!(
            (deadline - launch).num_seconds(),
            10,
            "a clock change inside the strip's lifetime cannot stretch it"
        );
    }
}
