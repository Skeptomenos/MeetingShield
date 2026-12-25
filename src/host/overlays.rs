//! The alert surfaces: one window per display, one shared state.
//!
//! Ownership: the Host worker. A full-screen alert is one window per connected display, so a
//! meeting cannot appear on the monitor the person is not looking at; the join strip is one small
//! window above them. The settings window is never reused for either.
//!
//! # Why every surface shares the app's state
//!
//! Each alert window is a [`rune::SharedWindowSpec`] over the app's own [`State`]: Rune gives
//! them one reducer, so a click on any display acts on the same reminders, and every window is
//! marked dirty by that change. That is what makes the three failure modes impossible rather
//! than unlikely:
//!
//! - two identical intents in a row are two dispatches on one state, so both act (a retried join
//!   after a failed one is not swallowed);
//! - no display can act on a copy that has drifted, because no copy exists, so a stale surface
//!   cannot dismiss or snooze a different meeting;
//! - a dismissal on one display removes the reminder in the one state, so the other displays
//!   re-render the remaining meeting instead of acknowledging it a second time.
//!
//! An overlay with its own state was the alternative, and it cannot be made correct here: Rune
//! routes an element's handler into the window's own state type, so a mirrored surface needs a
//! forwarding rule, and no forwarding rule can tell a repeated intent from a stale one without a
//! per-dispatch identity the state does not publish.
//!
//! # Isolation
//!
//! Every function that opens a window returns immediately when no app handle exists, which is the
//! case in a test and in the demo launch. The pure decisions are tested: which displays get a
//! window, where the strip sits, and which key does what.

use std::cell::{Cell, RefCell};

use meeting_shield::alerts;
use meeting_shield::native::fallback;
use meeting_shield::state::{Action, State, Surface, size};
use meeting_shield::ui;
use rune::{Cx, Display, El, Key, KeyEvent, SharedWindowSpec, Tx, WindowHandle, WindowOptions};

/// Window-key prefix for the per-display alert windows.
const ALERT_KEY: &str = "meeting-shield-alert";
/// Window key for the join strip.
const STRIP_KEY: &str = "meeting-shield-join";

thread_local! {
    /// The alert windows that are up, one per display.
    static WINDOWS: RefCell<Vec<WindowHandle>> = const { RefCell::new(Vec::new()) };
    /// The join strip, when one is up.
    static STRIP: RefCell<Option<WindowHandle>> = const { RefCell::new(None) };
    /// Whether any alert window is up, so a display change rebuilds them.
    static ALERT_UP: Cell<bool> = const { Cell::new(false) };
}

// ---------------------------------------------------------------------------------------------
// Pure decisions
// ---------------------------------------------------------------------------------------------

/// The displays an alert covers, in the order the system reported them.
///
/// A display is skipped only when the same display was already listed, so a duplicated monitor
/// entry never puts two alerts over one screen. A display without an identity is kept: it can
/// still carry a window, it just cannot be targeted by id.
pub fn alert_displays(displays: &[Display]) -> Vec<&Display> {
    let mut seen: Vec<rune::DisplayId> = Vec::new();
    let mut kept = Vec::new();
    for display in displays {
        if let Some(id) = display.id.clone() {
            if seen.contains(&id) {
                continue;
            }
            seen.push(id);
        }
        kept.push(display);
    }
    kept
}

/// The display the join strip opens on: the primary one, else the first.
///
/// The person joined from wherever they are looking, and the strip is a note about what just
/// happened, so the primary display is the quiet default; a pointer-targeted strip would jump
/// between screens on a multi-monitor desk.
pub fn strip_display(displays: &[Display]) -> Option<&Display> {
    displays
        .iter()
        .find(|display| display.primary)
        .or_else(|| displays.first())
}

/// Where the strip sits on its display, in physical desktop pixels.
///
/// Top-centre, `MARGIN` points below the menu bar, at the display's own scale. A display that
/// reports no usable scale is treated as 1× rather than guessing.
pub fn strip_rect(display: &Display) -> ((i32, i32), (u32, u32)) {
    let scale = if display.scale.is_finite() && display.scale > 0.0 {
        display.scale
    } else {
        1.0
    };
    let width = (f64::from(fallback::SIZE.0) * scale).round().max(1.0) as u32;
    let height = (f64::from(fallback::SIZE.1) * scale).round().max(1.0) as u32;
    let margin = (f64::from(fallback::MARGIN) * scale).round().max(0.0) as i32;
    let x = display.position.0 + (display.size.0.saturating_sub(width) / 2) as i32;
    let y = display.position.1 + margin;
    ((x, y), (width, height))
}

/// What Escape means on an alert window.
///
/// Escape always does something and never dismisses a meeting outright: it opens the dismissal
/// confirmation, and closes that confirmation while it is open. Return and Space stay with the
/// focused control, whose default is the safe choice (cancel), so no key press can dismiss a
/// meeting without a second, deliberate one.
pub fn alert_key_intent(confirming: bool, key: &Key) -> Option<Action> {
    match key {
        Key::Escape if confirming => Some(Action::CancelDismiss),
        Key::Escape => Some(Action::RequestDismiss),
        _ => None,
    }
}

/// What Escape means on the join strip: put the strip away, never touch the meeting behind it.
pub fn strip_key_intent(key: &Key) -> Option<Action> {
    match key {
        Key::Escape => Some(Action::FallbackClose),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------------

fn alert_view(state: &State, _cx: &mut Cx<State>) -> El {
    ui::browser_recovery(state, false).unwrap_or_else(|| alerts::fullscreen(state))
}

fn strip_view(state: &State, _cx: &mut Cx<State>) -> El {
    ui::browser_recovery(state, true).unwrap_or_else(|| alerts::fallback(state))
}

pub(super) fn alert_key(state: &mut State, event: &KeyEvent, _tx: &mut Tx) -> bool {
    if state.browser_failure().is_some() {
        // The mounted modal captures the failure ID for Escape.
        return false;
    }
    let Some(action) = alert_key_intent(state.alert.confirming_dismiss, &event.key) else {
        return false;
    };
    let _ = state.dispatch(action);
    true
}

fn strip_key(state: &mut State, event: &KeyEvent, _tx: &mut Tx) -> bool {
    if state.browser_failure().is_some() {
        return false;
    }
    if state.notification.alternate.is_some() {
        return false;
    }
    let Some(action) = strip_key_intent(&event.key) else {
        return false;
    };
    let _ = state.dispatch(action);
    true
}

/// Only a user request opens confirmation. Programmatic closes during compact mode
/// and display changes bypass this hook and leave the selected reminder alone.
fn request_alert_close(state: &mut State, tx: &mut Tx) -> rune::CloseResponse {
    if !ui::cancel_browser_recovery(state) {
        state.dispatch(Action::RequestDismiss);
    }
    tx.request_poll();
    rune::CloseResponse::Defer
}

// NSWindow.CollectionBehavior: canJoinAllSpaces, stationary, fullScreenAuxiliary.
const SHARED_SPACES: usize = 1 | 16 | 256;
const IGNORES_CYCLE: usize = 64;

pub(super) fn alert_options(display: &Display) -> WindowOptions {
    WindowOptions::overlay(display)
        .click_through(false)
        .macos(|mac| {
            mac.level(fallback::LEVEL_ALERT)
                .collection_behavior(SHARED_SPACES | IGNORES_CYCLE)
        })
}

pub(super) fn alert_spec(
    index: usize,
    display: &Display,
    compact: bool,
) -> SharedWindowSpec<State> {
    let mut options = alert_options(display);
    if compact {
        let scale = display.scale.max(1.);
        let width = ((f64::from(size::COMPACT.0) * scale).round() as u32).min(display.size.0);
        let height = ((f64::from(size::COMPACT.1) * scale).round() as u32).min(display.size.1);
        let x = display.position.0 + ((display.size.0 - width) / 2) as i32;
        let y = display.position.1 + ((display.size.1 - height) / 2) as i32;
        options = options.position((x, y)).physical_size((width, height));
    }
    SharedWindowSpec::new(
        format!("{ALERT_KEY}-{index}"),
        super::window_title(Surface::Alert),
        if compact { size::COMPACT } else { size::ALERT },
        alert_view,
    )
    .options(options)
    .on_key(alert_key)
    .on_close_request(request_alert_close)
}

/// Shows the alert on every display, replacing whatever was up.
pub fn present(compact: bool) {
    close();
    let Some(app) = super::handle() else {
        ALERT_UP.with(|up| up.set(true));
        return;
    };
    let displays = rune::displays();
    let screens = alert_displays(&displays);
    if screens.is_empty() {
        // No usable display list: the main window still carries the alert rather than losing it.
        app.open();
        ALERT_UP.with(|up| up.set(true));
        return;
    }
    for (index, display) in screens.iter().enumerate() {
        let window = app.open_shared_window(alert_spec(index, display, compact));
        WINDOWS.with(|windows| windows.borrow_mut().push(window));
    }
    ALERT_UP.with(|up| up.set(true));
}

/// Closes every alert window.
pub fn close() {
    WINDOWS.with(|windows| {
        for window in windows.borrow_mut().drain(..) {
            window.close();
        }
    });
    ALERT_UP.with(|up| up.set(false));
}

/// Rebuilds the alert windows on the new display list.
pub fn displays_changed(_event: &rune::DisplayEvent, _displays: &[Display]) {
    if !ALERT_UP.with(Cell::get) {
        return;
    }
    close();
    // The next turn presents the alert again on whatever displays are connected now.
    super::forget_alert_presentation();
    if let Some(app) = super::handle() {
        app.wake();
    }
}

/// Shows the join strip above the alerts.
pub fn present_strip() {
    let Some(app) = super::handle() else {
        return;
    };
    let displays = rune::displays();
    let Some(display) = strip_display(&displays) else {
        return;
    };
    let window = app.open_shared_window(strip_spec(display));
    STRIP.with(|slot| *slot.borrow_mut() = Some(window));
}

pub(super) fn strip_spec(display: &Display) -> SharedWindowSpec<State> {
    let (position, size) = strip_rect(display);
    let spec = SharedWindowSpec::new(
        STRIP_KEY,
        super::window_title(Surface::Fallback),
        fallback::SIZE,
        strip_view,
    )
    .on_key(strip_key)
    .on_close_request(|state, _| {
        if ui::cancel_browser_recovery(state) {
            rune::CloseResponse::Defer
        } else {
            rune::CloseResponse::Close
        }
    });
    // The shared host reads macos_window directly. The setter transfers the
    // level there so focus changes cannot reorder two always-on-top windows.
    spec.options(
        WindowOptions::overlay(display)
            .click_through(false)
            .position(position)
            .physical_size(size)
            .macos(|mac| {
                mac.level(fallback::LEVEL_ABOVE_ALERTS)
                    .collection_behavior(SHARED_SPACES)
            }),
    )
}

/// Closes the join strip.
pub fn close_strip() {
    STRIP.with(|slot| {
        if let Some(window) = slot.borrow_mut().take() {
            window.close();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Display, DisplayId};

    #[test]
    fn replacing_an_overlay_never_requests_dismissal() {
        for compact in [false, true] {
            let spec = alert_spec(0, &display(Some(1), true), compact);
            let mut state = meeting_shield::demo::state();
            let due = state.derived.due.clone();
            let mut tx = Tx::default();
            if let Some(closed) = spec.on_close {
                closed(&mut state, &mut tx);
            }
            assert!(!state.alert.confirming_dismiss);
            let request = spec.on_close_request.expect("user close must be guarded");
            assert!(matches!(
                request(&mut state, &mut tx),
                rune::CloseResponse::Defer
            ));
            assert!(state.alert.confirming_dismiss);
            assert_eq!(state.derived.due, due);
        }
    }

    fn display(id: Option<u64>, primary: bool) -> Display {
        Display {
            id: id.map(DisplayId::from_raw),
            name: None,
            position: (0, 0),
            size: (1440, 900),
            scale: 2.0,
            primary,
        }
    }

    #[test]
    fn shields_and_strip_keep_their_native_order_across_spaces() {
        let screen = display(Some(1), true);
        for compact in [false, true] {
            let spec = alert_spec(0, &screen, compact);
            assert_eq!(spec.macos_window.level, Some(1000));
            assert_eq!(
                spec.macos_window.collection_behavior,
                Some(1 | 16 | 64 | 256)
            );
            assert!(!spec.options.click_through);
        }
        let strip = strip_spec(&screen);
        assert_eq!(strip.macos_window.level, Some(1001));
        assert_eq!(strip.macos_window.collection_behavior, Some(1 | 16 | 256));
    }

    #[test]
    fn shared_strip_installs_the_native_level_above_alerts() {
        let spec = strip_spec(&display(Some(1), true));
        assert_eq!(spec.macos_window.level, Some(fallback::LEVEL_ABOVE_ALERTS));
    }

    #[test]
    fn every_connected_display_gets_one_alert() {
        let all = [display(Some(1), true), display(Some(2), false)];
        let screens = alert_displays(&all);
        assert_eq!(screens.len(), 2);
        assert_eq!(screens[0].id, Some(DisplayId::from_raw(1)));
        assert_eq!(screens[1].id, Some(DisplayId::from_raw(2)));
    }

    #[test]
    fn a_display_reported_twice_is_one_alert() {
        let all = [display(Some(7), true), display(Some(7), true)];
        let screens = alert_displays(&all);
        assert_eq!(screens.len(), 1);
    }

    #[test]
    fn a_display_without_an_identity_still_gets_an_alert() {
        // The window is placed by position, not by id, so an unidentified monitor is still covered.
        let all = [display(None, true), display(None, false)];
        let screens = alert_displays(&all);
        assert_eq!(screens.len(), 2);
        assert!(alert_displays(&[]).is_empty());
    }

    #[test]
    fn the_strip_opens_on_the_primary_display() {
        let second = Display {
            primary: false,
            position: (1440, 0),
            ..display(Some(2), false)
        };
        let primary = display(Some(1), true);
        assert_eq!(
            strip_display(&[second.clone(), primary]).map(|d| d.position),
            Some((0, 0))
        );
        assert_eq!(
            strip_display(&[second]).map(|d| d.position),
            Some((1440, 0)),
            "without a primary the first display carries it"
        );
        assert!(strip_display(&[]).is_none());
    }

    #[test]
    fn the_strip_is_centred_below_the_menu_bar_at_the_display_scale() {
        let ((x, y), (width, height)) = strip_rect(&display(Some(1), true));

        assert_eq!((width, height), (1096, 172), "548×86 points at 2×");
        assert_eq!(x, 172, "centred on a 1440-pixel display");
        assert_eq!(y, 48, "24 points below the top edge at 2×");
    }

    #[test]
    fn the_strip_keeps_a_second_and_a_negative_origin_display_inside_their_bounds() {
        let right = Display {
            position: (1440, 0),
            scale: 1.0,
            ..display(Some(2), false)
        };
        assert_eq!(strip_rect(&right), ((1440 + 446, 24), (548, 86)));

        let left = Display {
            position: (-1920, 0),
            size: (1920, 1080),
            scale: 1.0,
            ..display(Some(3), false)
        };
        assert_eq!(strip_rect(&left), ((-1234, 24), (548, 86)));
    }

    #[test]
    fn a_display_with_no_usable_scale_is_treated_as_one_times() {
        let odd = Display {
            scale: 0.0,
            ..display(Some(1), true)
        };
        assert_eq!(strip_rect(&odd).1, (548, 86));
    }

    #[test]
    fn escape_asks_to_dismiss_and_never_dismisses() {
        assert_eq!(
            alert_key_intent(false, &Key::Escape),
            Some(Action::RequestDismiss)
        );
        assert_eq!(
            alert_key_intent(true, &Key::Escape),
            Some(Action::CancelDismiss),
            "a second Escape closes the confirmation, the safe direction"
        );
    }

    #[test]
    fn return_and_space_stay_with_the_focused_control() {
        for key in [Key::Enter, Key::Text(" ".to_string())] {
            assert_eq!(alert_key_intent(false, &key), None, "{key:?}");
            assert_eq!(alert_key_intent(true, &key), None, "{key:?}");
        }
    }

    #[test]
    fn escape_on_the_strip_closes_the_strip_and_nothing_else() {
        assert_eq!(strip_key_intent(&Key::Escape), Some(Action::FallbackClose));
        assert_eq!(strip_key_intent(&Key::Enter), None);
    }

    #[test]
    fn the_alert_path_keeps_no_state_mirror() {
        // The defect this replaces: a per-display copy of the state plus a forwarding rule. A
        // copy cannot tell a repeated intent from a stale one, so the class is ruled out here.
        let source = include_str!("overlays.rs");
        // Built from parts, so this guard's own text can never satisfy it.
        let mirrors = [
            format!("{} {}", "struct", "Panel"),
            format!("{} {}_forward", "fn", "take"),
            format!("{}.{}", "panel", "state"),
            format!("{}.{}()", "state", "clone"),
        ];
        for needle in &mirrors {
            assert!(
                !source.contains(needle.as_str()),
                "the alert path grew a state mirror again: {needle}"
            );
        }
        let opener = format!("{}_window", "open_shared");
        assert_eq!(
            source.matches(opener.as_str()).count(),
            2,
            "one shared-state alert window and one shared-state strip"
        );
    }
}
