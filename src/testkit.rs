//! Test-only helpers shared by every module's tests.
//!
//! A control below the fold of a scroll viewport is laid out but not clickable: a raw
//! `pointer_down(find(key))` lands outside the window and silently does nothing. That made a
//! whole class of control tests pass without exercising the control.
//!
//! [`press`] closes that class: it asks Rune whether the control is actually reachable, scrolls
//! its viewport until it is, and only then clicks. A control that cannot be reached panics with
//! Rune's own [`rune::ClickError`], which names the cause and the rectangles involved.

use rune::Runtime;

use crate::state::State;

/// One synthetic frame at 60 Hz.
pub const FRAME: f64 = 1.0 / 60.0;

/// Clicks a control by key, scrolling until it can be reached, then runs one frame.
pub fn press(rt: &mut Runtime<State>, key: &str) {
    reveal(rt, key);
    rt.click(key);
    rt.frame(FRAME);
}

/// Clicks a control by role and accessible label, the same way [`press`] does by key.
pub fn press_role(rt: &mut Runtime<State>, role: &str, name: &str) {
    let key = rt
        .find_all_by_role(role, name)
        .first()
        .and_then(|element| element.key.clone())
        .unwrap_or_else(|| panic!("no {role} labelled {name:?}"));
    press(rt, &key);
}

/// Scrolls the control's viewport until it is inside the window.
///
/// Bounded, so a control that never becomes reachable fails instead of hanging. The click that
/// follows goes through [`Runtime::click`], which reports a control that is still clipped.
pub fn reveal(rt: &mut Runtime<State>, key: &str) {
    let (width, height) = rt.viewport();
    // Negative first: the usual case is a control below the fold.
    let mut direction = -80.0_f32;
    let mut last_y = f32::NAN;

    for _ in 0..40 {
        let Some(rect) = rect_of(rt, key) else {
            panic!("no control {key:?} is laid out");
        };
        let inside = rect[0] >= 0.0
            && rect[1] >= 0.0
            && rect[0] + rect[2] <= width
            && rect[1] + rect[3] <= height;
        if inside {
            return;
        }
        let above = rect[1] < 0.0;
        if last_y.is_finite() {
            // If the last scroll moved the control the wrong way, flip the wheel direction.
            let moved_up = rect[1] < last_y;
            if moved_up == above {
                direction = -direction;
            }
        } else if above {
            direction = -direction;
        }
        last_y = rect[1];
        rt.wheel(width * 0.5, height * 0.5, direction);
        rt.frame(FRAME);
    }

    let rect = rect_of(rt, key);
    panic!("control {key:?} stayed outside the {width}x{height} viewport; last rect {rect:?}");
}

fn rect_of(rt: &Runtime<State>, key: &str) -> Option<[f32; 4]> {
    rt.elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some(key))
        .map(|element| element.rect)
}

#[test]
fn reaches_both_ends_of_a_short_settings_viewport() {
    use crate::state::{SettingsPane, Surface};
    let mut state = crate::demo::state();
    state.surface = Surface::Settings;
    state.pane = SettingsPane::General;
    let mut rt = Runtime::new(
        state,
        crate::ui::app_view,
        (Surface::Settings.size().0, 360.0),
        rune::Env::new(false, 1.0),
    );
    rt.frame(0.0);
    for key in ["restore-defaults", "launch-switch"] {
        reveal(&mut rt, key);
        let [_, y, _, h] = rect_of(&rt, key).unwrap();
        assert!(y >= 0.0 && y + h <= rt.viewport().1);
    }
}
