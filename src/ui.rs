//! Published view contract: theme tokens, the shared control kit, and the surface router.
//!
//! Integration owns this file. A view module provides:
//!
//! - `crate::agenda::view(&State) -> El` — menu bar popover.
//! - `crate::alerts::fullscreen(&State) -> El` — full-screen alert.
//! - `crate::alerts::fallback(&State) -> El` — join fallback strip.
//! - `crate::settings::view(&State) -> El` — settings window.
//!
//! and builds controls with the kit here, taking colours from `theme(state)`:
//!
//! ```ignore
//! let t = ui::theme(state);
//! ui::button(&t, "open-settings", "Settings", ButtonKind::Neutral, Action::OpenSettings)
//! ```
//!
//! Every control carries a stable `.key(..)` and a semantic `.role(..)`/`.label(..)`, so a
//! headless test drives it by key and a screen reader hears it. Actions come from
//! [`crate::state::Action`]; nothing here mutates state directly.

use chrono::{DateTime, Datelike, Local};
use rune::tok::{self, motion, type_};
use rune::{Color, Cx, El, col, el, row, text};

use crate::state::{Action, State, Surface};

/// App colours and type, derived from the appearance and Rune's tokens.
#[derive(Clone, Copy, Debug)]
pub struct Tok {
    pub dark: bool,
    pub bg: Color,
    pub panel: Color,
    /// Alias of [`Tok::panel`], the card fill the settings panes read.
    pub card: Color,
    pub sidebar: Color,
    pub border: Color,
    /// Alias of [`Tok::border`], the card hairline the settings panes read.
    pub card_border: Color,
    pub separator: Color,
    pub text: Color,
    pub text2: Color,
    pub accent: Color,
    pub on_accent: Color,
    pub warning: Color,
    /// The app's confirmed/success green, for a strip that opened cleanly.
    pub success: Color,
    pub danger: Color,
    pub control_off: Color,
    pub track: Color,
}

/// The theme for this state.
pub fn theme(state: &State) -> Tok {
    let dark = state.dark;
    let base = tok::theme(dark);
    // Ink surfaces, parchment text and a warm primary action.
    let (bg, panel, sidebar) = if dark {
        (
            hex("#11141e", base.bg),
            hex("#202431", base.card),
            hex("#191d29", base.card),
        )
    } else {
        (
            hex("#faf9f7", base.bg),
            hex("#ffffff", base.card),
            hex("#efefed", base.bg),
        )
    };
    let line = if dark {
        hex("#303442", base.card_border)
    } else {
        base.card_border
    };
    Tok {
        dark,
        bg,
        panel,
        card: panel,
        sidebar,
        border: line,
        card_border: line,
        separator: if dark { line } else { base.separator },
        text: if dark {
            hex("#fff8f1", base.text)
        } else {
            base.text
        },
        text2: if dark {
            hex("#b2b7c8", base.text_secondary)
        } else {
            base.text_secondary
        },
        accent: hex(if dark { "#ffbb89" } else { "#914620" }, base.text),
        on_accent: if dark {
            hex("#28180f", base.bg)
        } else {
            Color::WHITE
        },
        warning: hex(if dark { "#ff9f0a" } else { "#914620" }, base.text),
        success: hex(if dark { "#85dace" } else { "#14685f" }, base.text),
        danger: hex(if dark { "#ff6961" } else { "#c0392b" }, base.text),
        control_off: base.control_off,
        track: base.control_track,
    }
}

fn hex(value: &str, fallback: Color) -> Color {
    rune::hex(value).unwrap_or(fallback)
}

/// The one view function: routes to the surface this state renders.
pub fn view(state: &State) -> El {
    if let Some(recovery) = browser_recovery(state, state.surface == Surface::Fallback) {
        return recovery.key("surface");
    }
    let body = match state.surface {
        Surface::Agenda => crate::agenda::view(state),
        Surface::Settings => crate::settings::view(state),
        Surface::Alert => crate::alerts::fullscreen(state),
        Surface::Fallback => crate::alerts::fallback(state),
        Surface::Migration => crate::migration::view(state),
    };
    let t = theme(state);
    let root = body.key("surface");
    if state.surface == Surface::Agenda && t.dark {
        root.gradient(hex("#2c303c", t.sidebar), hex("#191e29", t.bg))
    } else if matches!(state.surface, Surface::Alert | Surface::Settings) {
        // Settings owns the ivory fill; the shield owns its full-bleed background.
        root
    } else {
        root.fill(t.bg)
    }
}

/// Rune's `AppSpec` view shape; the shell never needs the `Cx`.
pub fn app_view(state: &State, _cx: &mut Cx<State>) -> El {
    view(state)
}

/// A dispatch closure for a control's handler.
pub fn on(action: Action) -> impl Fn(&mut State) + 'static {
    move |state: &mut State| {
        state.dispatch(action.clone());
    }
}

/// Button roles, in the app's one visual language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Neutral,
    Destructive,
    Quiet,
}

/// A labelled button that dispatches `action`.
pub fn button(t: &Tok, key: &str, title: &str, kind: ButtonKind, action: Action) -> El {
    let (fill, ink) = match kind {
        ButtonKind::Primary => (t.accent, t.on_accent),
        ButtonKind::Neutral => (t.panel, t.text),
        ButtonKind::Destructive => (t.panel, t.danger),
        ButtonKind::Quiet => (Color::TRANSPARENT, t.text2),
    };
    let control = el()
        .key(key)
        .role("button")
        .label(title)
        .focusable(true)
        .h(28.0)
        .max_w_full()
        .px(11.0)
        .radius(10.0)
        .center()
        .fill(fill)
        .border(
            1.0,
            if matches!(kind, ButtonKind::Primary | ButtonKind::Quiet) {
                Color::TRANSPARENT
            } else {
                t.border
            },
        )
        .motion(motion::SNAPPY)
        .on_press(on(action))
        .child(text(title).font(type_::LABEL).color(ink).truncate());
    if kind == ButtonKind::Primary {
        primary_light(control, t)
    } else {
        control
    }
}

pub(crate) fn primary_light(control: El, t: &Tok) -> El {
    let top = if t.dark {
        t.accent.mix(Color::WHITE, 0.25)
    } else {
        t.accent
    };
    control
        .gradient(top, t.accent)
        .shadow(4., 18., t.accent.alpha(0.18))
}

/// A quiet icon-only button; `label` is what a screen reader and the tooltip say.
pub fn quiet_label_button(t: &Tok, key: &str, label: &str, action: Action) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .h(24.0)
        .px(8.0)
        .center()
        .radius(6.0)
        .fill(Color::TRANSPARENT)
        .motion(motion::SNAPPY)
        .on_press(on(action))
        .child(text(label).font(type_::LABEL).color(t.text2))
}

/// A switch with a visible label, as in the settings cards.
pub fn switch(t: &Tok, key: &str, label: &str, on_now: bool, action: Action) -> El {
    let knob = el()
        .key(format!("{key}-knob"))
        .size(14.0, 14.0)
        .radius(7.0)
        .fill(t.panel)
        .absolute(if on_now { 20.0 } else { 3.0 }, 3.0);
    let control = el()
        .key(key)
        .role("switch")
        .label(label)
        .checked(on_now)
        .focusable(true)
        .size(38.0, 20.0)
        .radius(10.0)
        .fill(if on_now { t.accent } else { t.control_off })
        .motion(motion::SNAPPY)
        .on_press(on(action))
        .child(knob);
    row()
        .w_full()
        .h(32.0)
        .items_center()
        .gap(12.0)
        .child(text(label).font(type_::BODY).color(t.text).grow(1.0))
        .child(control)
}

/// A checkbox row, for lists of options.
pub fn checkbox(t: &Tok, key: &str, label: &str, on_now: bool, action: Action) -> El {
    let mark = if on_now { "x" } else { "" };
    let box_el = el()
        .size(16.0, 16.0)
        .radius(4.0)
        .center()
        .fill(if on_now { t.accent } else { Color::TRANSPARENT })
        .border(1.0, if on_now { t.accent } else { t.border })
        .child(text(mark).font(type_::LABEL).color(t.on_accent));
    el().key(key)
        .role("checkbox")
        .label(label)
        .checked(on_now)
        .focusable(true)
        .h(26.0)
        .w_full()
        .items_center()
        .gap(8.0)
        .on_press(on(action))
        .child(box_el)
        .child(text(label).font(type_::BODY).color(t.text).truncate())
}

/// A segmented choice. Each option is `(key, title, selected, action)`.
pub fn segmented(t: &Tok, key: &str, options: Vec<(String, String, bool, Action)>) -> El {
    let mut strip = row()
        .key(key)
        .w_full()
        .max_w_full()
        .min_w(0.0)
        .gap(4.0)
        .padding(3.0)
        .radius(8.0)
        .fill(t.track);
    for (index, (option_key, title, selected, action)) in options.into_iter().enumerate() {
        strip = strip.child(
            el().key(format!("{key}-{index}"))
                .role("radio")
                .label(&title)
                .checked(selected)
                .focusable(true)
                .h(24.0)
                .px(10.0)
                .radius(6.0)
                .center()
                .grow(1.0)
                .min_w(0.0)
                .shrink()
                .fill(if selected {
                    t.panel
                } else {
                    Color::TRANSPARENT
                })
                .motion(motion::SNAPPY)
                .on_press(on(action))
                .child(
                    text(&title)
                        .font(type_::LABEL)
                        .color(if selected { t.text } else { t.text2 })
                        .truncate(),
                ),
        );
        let _ = option_key;
    }
    strip
}

/// A titled section: a small caption heading above `body`.
pub fn section(t: &Tok, title: &str, body: Vec<El>) -> El {
    let mut block = col().w_full().gap(8.0).child(
        text(title)
            .font(type_::SECTION)
            .color(t.text2)
            .key(format!("section-{title}")),
    );
    for child in body {
        block = block.child(child);
    }
    block
}

/// A rounded card that groups rows.
pub fn card(t: &Tok, key: &str, body: Vec<El>) -> El {
    let mut content = col().w_full().gap(2.0).padding(12.0);
    for child in body {
        content = content.child(child);
    }
    el().key(key)
        .w_full()
        .radius(10.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .child(content)
}

/// A one-point separator line.
pub fn divider(t: &Tok) -> El {
    el().w_full().h(1.0).fill(t.separator)
}

/// A row of a card: title, optional subtitle, and one trailing control.
pub fn row_item(t: &Tok, title: &str, subtitle: Option<&str>, trailing: El) -> El {
    let mut label = col()
        .gap(2.0)
        .grow(1.0)
        .child(text(title).font(type_::BODY).color(t.text));
    if let Some(subtitle) = subtitle {
        label = label.child(text(subtitle).font(type_::LABEL).color(t.text2).wrap());
    }
    row()
        .w_full()
        .items_center()
        .gap(12.0)
        .py(6.0)
        .child(label)
        .child(trailing)
}

/// Body text.
pub fn body(t: &Tok, value: &str) -> El {
    text(value).font(type_::BODY).color(t.text).wrap()
}

/// Secondary caption text.
pub fn caption(t: &Tok, value: &str) -> El {
    text(value).font(type_::LABEL).color(t.text2).wrap()
}

/// A card or section heading.
pub fn heading(t: &Tok, value: &str) -> El {
    text(value).font(type_::TITLE).color(t.text)
}

/// A warning line, in the app's warning colour.
pub fn warning(t: &Tok, value: &str) -> El {
    text(value).font(type_::LABEL).color(t.warning).wrap()
}

/// "09:30".
pub fn clock_time(value: DateTime<Local>) -> String {
    value.format("%H:%M").to_string()
}

/// German weekday and local date.
pub fn day_label(value: DateTime<Local>) -> String {
    let day =
        ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"][value.weekday().num_days_from_monday() as usize];
    format!("{day}., {}", value.format("%-d.%-m."))
}

/// "in 2 min", "jetzt", "vor 3 min".
pub fn relative(start: DateTime<Local>, now: DateTime<Local>) -> String {
    let delta = start.signed_duration_since(now).num_seconds();
    if delta.abs() < 30 {
        return "jetzt".to_string();
    }
    if delta > 0 {
        ahead(delta)
    } else {
        behind(-delta)
    }
}

fn ahead(seconds: i64) -> String {
    let (value, unit) = span(seconds);
    format!("in {value} {unit}")
}

fn behind(seconds: i64) -> String {
    let (value, unit) = span(seconds);
    format!("vor {value} {unit}")
}

fn span(seconds: i64) -> (i64, &'static str) {
    if seconds < 3600 {
        (((seconds + 30) / 60).max(1), "min")
    } else if seconds < 86_400 {
        ((seconds + 1800) / 3600, "h")
    } else {
        ((seconds + 43_200) / 86_400, "d")
    }
}

/// Whole remaining minutes; never imply that the meeting has started early.
pub fn countdown(start: DateTime<Local>, now: DateTime<Local>) -> String {
    let delta = start - now;
    if delta <= chrono::Duration::zero() {
        return "Jetzt".to_string();
    }
    meeting_duration(delta)
}

fn meeting_duration(delta: chrono::Duration) -> String {
    let minutes = delta.num_minutes();
    match (minutes / 60, minutes % 60) {
        (0, 0) => "<1 Min.".into(),
        (0, m) => format!("{m} Min."),
        (h, 0) => format!("{h} Std."),
        (h, m) => format!("{h} Std. {m} Min."),
    }
}

fn clock_digits(seconds: i64) -> String {
    let face = format!("{:02}:{:02}", seconds / 60 % 60, seconds % 60);
    if seconds >= 3600 {
        format!("{}:{face}", seconds / 3600)
    } else {
        face
    }
}

mod orbit;
pub use orbit::{orbit, orbit_times};
mod compact;
pub use compact::compact;
mod browser_failure;
pub use browser_failure::{browser_recovery, cancel_browser_recovery};

/// A duration in whole minutes as "15 min" / "1 h 30 min".
pub fn duration_minutes(minutes: i64) -> String {
    if minutes < 60 {
        format!("{minutes} min")
    } else if minutes % 60 == 0 {
        format!("{} h", minutes / 60)
    } else {
        format!("{} h {} min", minutes / 60, minutes % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn state() -> State {
        crate::demo::state()
    }

    #[test]
    fn every_surface_renders_headlessly() {
        for surface in Surface::ALL {
            let mut s = state();
            s.surface = surface;
            if surface == Surface::Fallback {
                s.show_fallback(crate::demo::fallback());
            }
            let mut rt = Runtime::new(s, app_view, surface.size(), Env::new(true, 2.0));
            rt.frame(0.0);
            assert!(
                rt.presented("surface").is_some(),
                "{surface:?} rendered its root"
            );
            assert!(!rt.elements().is_empty(), "{surface:?} produced elements");
        }
    }

    #[test]
    fn orbit_never_announces_a_meeting_before_its_start() {
        let now = state().now;
        assert_eq!(
            countdown(now + chrono::Duration::milliseconds(1), now),
            "<1 Min."
        );
        assert_eq!(
            countdown(now + chrono::Duration::seconds(3672), now),
            "1 Std. 1 Min."
        );
        for (seconds, expected) in [
            (59, "<1 Min."),
            (60, "1 Min."),
            (119, "1 Min."),
            (3600, "1 Std."),
            (6300, "1 Std. 45 Min."),
        ] {
            assert_eq!(
                countdown(now + chrono::Duration::seconds(seconds), now),
                expected
            );
        }
        assert_eq!(countdown(now, now), "Jetzt");
    }

    #[test]
    fn long_meeting_labels_fit_inside_the_ticks_before_and_after_start() {
        for diameter in [112., 152., 264., 480.] {
            for minutes in [-105, 105] {
                let mut rt = Runtime::new(
                    (state(), minutes, diameter),
                    |(s, minutes, diameter), _| {
                        let start = s.now + chrono::Duration::minutes(*minutes);
                        orbit_times(
                            s,
                            start,
                            start + chrono::Duration::hours(2),
                            *diameter,
                            "alert-countdown",
                        )
                    },
                    (diameter, diameter),
                    Env::new(true, 1.),
                );
                rt.frame(0.);
                let [x, y, w, h] = rt.presented("alert-countdown").unwrap().0;
                assert!((x + w / 2. - diameter / 2.).abs() < 1.);
                assert!(
                    w < diameter * 0.73 && y > 0. && y + h < diameter,
                    "{diameter}: {x},{y} {w}x{h}"
                );
                let label = rt
                    .elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some("alert-countdown"))
                    .unwrap()
                    .text
                    .unwrap();
                assert_eq!(label.replace('\n', " "), "1 Std. 45 Min.");
            }
        }
    }

    #[test]
    fn agenda_dial_repaints_each_second() {
        let mut s = state();
        s.surface = Surface::Agenda;
        assert!(s.next_event().is_some());
        assert!(s.advance(s.now + chrono::Duration::seconds(1)));
    }

    #[test]
    fn a_fallback_press_never_joins_the_new_shield_selection() {
        use crate::state::{Effect, FallbackState};
        for changed in [false, true] {
            let mut s = state();
            s.dispatch(Action::SelectAlert(0));
            let original = s.alert.reminders[0].event.id.clone();
            let other = s.alert.reminders[1].event.id.clone();
            s.show_fallback(FallbackState {
                event_id: Some(original.clone()),
                ..Default::default()
            });
            s.effects.clear();
            let mut rt = Runtime::new(s, app_view, Surface::Fallback.size(), Env::new(true, 2.));
            rt.frame(0.);
            let (x, y) = rt.find(&keys::fallback_open_again(0)).unwrap();
            rt.pointer_down(x, y);
            let target = original.clone();
            rt.update(move |s, _| {
                s.dispatch(Action::SelectAlert(1));
                if changed {
                    let event = s.events.iter_mut().find(|e| e.id == target).unwrap();
                    event.room = Some("Geänderter Raum".into());
                    s.refresh();
                }
            });
            rt.frame(1. / 60.);
            rt.pointer_up(x, y);
            rt.frame(1. / 60.);
            let joins: Vec<_> = rt
                .state
                .effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::OpenMeeting { event_id, .. } => Some(event_id),
                    _ => None,
                })
                .collect();
            assert_eq!(rt.state.alert.selected_reminder().unwrap().event.id, other);
            if changed {
                assert!(
                    joins.is_empty(),
                    "a changed occurrence invalidates its strip"
                );
            } else {
                assert_eq!(joins, [&original]);
            }
        }
    }

    #[test]
    fn relative_time_reads_as_people_say_it() {
        let now = crate::demo::now();
        assert_eq!(relative(now, now), "jetzt");
        assert_eq!(
            relative(now + chrono::Duration::minutes(2), now),
            "in 2 min"
        );
        assert_eq!(
            relative(now - chrono::Duration::minutes(5), now),
            "vor 5 min"
        );
        assert_eq!(countdown(now + chrono::Duration::minutes(2), now), "2 Min.");
        assert_eq!(duration_minutes(90), "1 h 30 min");
    }

    #[test]
    fn settings_use_ivory_without_changing_the_agenda() {
        let mut s = state();
        s.dark = true;
        s.surface = Surface::Settings;
        let expected = crate::settings::view(&s).vis.fill;
        assert_ne!(expected, theme(&s).bg);
        assert_eq!(view(&s).vis.fill, expected);
        s.surface = Surface::Agenda;
        assert!(theme(&s).dark);
    }

    #[test]
    fn six_week_month_and_footer_fit_the_tray_even_above_a_dock() {
        let mut s = state();
        s.surface = Surface::Agenda;
        s.month.expanded = false;
        s.agenda_day = chrono::NaiveDate::from_ymd_opt(2026, 8, 31);
        let (width, full_height) = Surface::Agenda.size();
        for height in [full_height, 424.] {
            let mut rt = Runtime::new(s.clone(), app_view, (width, height), Env::new(true, 2.));
            rt.frame(0.);
            assert!(rt.find("month-week-5").is_some());
            for control in rt
                .elements()
                .into_iter()
                .filter(|e| e.focusable && !e.inert && !e.disabled)
            {
                let [x, y, w, h] = control.rect;
                assert!(
                    x >= 0. && y >= 0. && x + w <= width + 0.1 && y + h <= height + 0.1,
                    "{:?} outside {width}x{height}: {:?}",
                    control.key,
                    control.rect
                );
            }
            crate::testkit::press(&mut rt, "month-day-30");
            assert_eq!(
                rt.state.agenda_day,
                chrono::NaiveDate::from_ymd_opt(2026, 8, 30)
            );
            crate::testkit::press(&mut rt, "open-settings");
            assert_eq!(rt.state.surface, Surface::Settings);
        }
    }

    #[test]
    fn a_short_tray_can_scroll_to_the_last_join_and_still_open_settings() {
        let mut s = state();
        s.surface = Surface::Agenda;
        let next = s.next_event().expect("synthetic upcoming event").clone();
        let mut last = next.clone();
        last.id = "tray-scroll-target".into();
        // Stay on the same local day even for a run just before midnight.
        last.start = next.start + chrono::Duration::seconds(1);
        last.end = last.start + chrono::Duration::minutes(20);
        s.agenda_day = Some(last.start.date_naive());
        s.events.push(last);
        s.refresh();
        let width = Surface::Agenda.size().0;
        let mut rt = Runtime::new(s, app_view, (width, 360.), Env::new(true, 2.));
        rt.frame(0.);
        let key = "agenda-tray-scroll-target";
        assert!(rt.try_click(key).is_err());
        for _ in 0..12 {
            rt.wheel(width / 2., 280., -80.);
            rt.frame(crate::testkit::FRAME);
            if rt.try_click(key).is_ok() {
                break;
            }
        }
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::OpenEvent("tray-scroll-target".into()))
        );
        crate::testkit::press(&mut rt, "open-settings");
        assert_eq!(rt.state.surface, Surface::Settings);
    }
}

/// Element keys that more than one module reads.
///
/// The view and its test build the same string, so a test can never drift from the control it
/// drives. One strip per stack entry, oldest first.
pub mod keys {
    /// Stack heading, shown when more than one join is on screen.
    pub const FALLBACK_COUNT: &str = "fallback-count";
    /// The scrolling column that holds every strip.
    pub const FALLBACK_STACK: &str = "fallback-stack";

    /// One strip's row.
    pub fn fallback_row(index: usize) -> String {
        format!("fallback-{index}")
    }

    /// One strip's headline.
    pub fn fallback_headline(index: usize) -> String {
        format!("fallback-headline-{index}")
    }

    /// One strip's detail line.
    pub fn fallback_detail(index: usize) -> String {
        format!("fallback-detail-{index}")
    }

    /// One strip's countdown.
    pub fn fallback_timer(index: usize) -> String {
        format!("fallback-timer-{index}")
    }

    /// One strip's "Open again".
    pub fn fallback_open_again(index: usize) -> String {
        format!("fallback-open-again-{index}")
    }

    /// One strip's "Dismiss".
    pub fn fallback_dismiss(index: usize) -> String {
        format!("fallback-dismiss-{index}")
    }

    /// One strip's close cross.
    pub fn fallback_close(index: usize) -> String {
        format!("fallback-close-{index}")
    }
}
