//! Full-screen alert and the join fallback strip.
//!
//! Port of `Sources/Views/MeetingAlertView.swift`, `Sources/Views/JoinFallbackView.swift` and the
//! dismissal sheet in `DismissConfirmationWindowController`. Window placement, screen activation
//! and key monitors belong to the native layer; this module owns what the user sees and every
//! control they drive.
//!
//! # The Orbit layout
//!
//! The full-screen alert leads with the dial from the Orbit reference (`crate::ui::orbit`): the
//! countdown, its ticks and its glow are one element, and the meeting's own time range is drawn
//! inside it. Under the dial run the title, where the meeting opens, and the actions. When more
//! than one meeting needs attention, the day panel selects active reminders. A compact
//! navigation row takes over when the panel cannot reach every reminder.
//!
//! This module owns the layout and every control; the dial's drawing and palette belong to
//! `crate::ui` and `crate::ui::theme`.
//!
//! Behaviour the Swift oracle guarantees, kept here:
//!
//! - Overlapping meetings stay reachable (`SelectAlert`), and dismissing one leaves the others
//!   mounted: the reducer rebuilds `state.alert` from the engine's still-due meetings.
//! - Snooze is direct. Additional choices never displace the primary controls.
//! - Dismiss requires a three-second pointer hold or explicit keyboard/accessibility confirmation.
//! - A join result never hides a failure: `FallbackState.error` is shown in the warning colour,
//!   and an urgent profile fallback keeps its warning visible above "Open again".
//! - Closing the fallback strip never closes the full-screen alert.

use std::time::Duration;

use rune::tok::{motion, type_};
use rune::{
    Align, Color, Curve, Easing, El, Icon, ScrollSpec, TextStyle, col, el, icon, row, text,
};

use crate::state::{Action, Reminder, State};
use crate::ui::{self, ButtonKind};

mod day;

const DAY_WIDTH: f32 = 340.;
pub const DISMISS_HOLD: Duration = Duration::from_secs(3);
const ACTION_WIDTH: f32 = 180.;
const ACTION_GAP: f32 = 12.;
const ROW_WIDTH: f32 = ACTION_WIDTH * 2. + ACTION_GAP;

/// Content column cap from `MeetingAlertView`'s `.frame(maxWidth: 760)`.
///
/// Kept as the Swift parity reference. The Orbit alert fits its column to the dial instead; see
/// [`ALERT_CONTENT_WIDTH`].
pub const CONTENT_MAX_WIDTH: f32 = 760.0;

/// The full-screen alert's content column.
///
/// The dial keeps the reference's [`ORBIT_DIAMETER`]; the column around it uses the width the
/// 900 pt alert window has instead of the dial's own measure. A 70-character meeting title then
/// wraps to two lines rather than four, so the alert fits its window with a room, a stale warning
/// and the open snooze choices.
pub const ALERT_CONTENT_WIDTH: f32 = 760.0;

/// Reserve room for the overlap switcher, additional actions and metadata.
pub const ORBIT_DIAMETER: f32 = 264.0;

const CAMERA: Icon = Icon {
    name: "shield-camera",
    view: 24.,
    body: r#"<path d="M3 5h11q1 0 1 1v12q0 1-1 1H3q-1 0-1-1V6q0-1 1-1Z M15 10l7-4v12l-7-4" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round"/>"#,
};
const ARROW: Icon = Icon {
    name: "shield-open",
    view: 24.,
    body: r#"<path d="M5 19 19 5M6 5h13v13" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" stroke-linecap="round"/>"#,
};

/// The switcher strip's cap, from the reference's `.switch { max-width: 440px }`.
pub const SWITCHER_MAX_WIDTH: f32 = 440.0;

const WARNING: Icon = Icon {
    name: "warning",
    view: 24.0,
    body: r#"<path d="M12 4.5 21 20H3Z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/><path d="M12 9.8v4.6" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><circle cx="12" cy="17" r="0.9" fill="currentColor"/>"#,
};
const PIN: Icon = Icon {
    name: "pin",
    view: 24.0,
    body: r#"<path d="M12 21s6-5.3 6-10a6 6 0 1 0-12 0c0 4.7 6 10 6 10Z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/><circle cx="12" cy="11" r="2.2" fill="none" stroke="currentColor" stroke-width="1.6"/>"#,
};
const CHEVRON_DOWN: Icon = Icon {
    name: "chevron-down",
    view: 24.0,
    body: r#"<path d="m7 10 5 5 5-5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
const CHEVRON_RIGHT: Icon = Icon {
    name: "chevron-right",
    view: 24.0,
    body: r#"<path d="m10 7 5 5-5 5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
const CHECK: Icon = Icon {
    name: "check",
    view: 24.0,
    body: r#"<path d="m5 12.5 4.5 4.5L19 7.5" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
const XMARK: Icon = Icon {
    name: "xmark",
    view: 24.0,
    body: r#"<path d="m6 6 12 12M18 6 6 18" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

// ---------------------------------------------------------------------------------------------
// Shared controls (the Swift `ShieldButtonStyle` sizes the alert's primary actions).
// ---------------------------------------------------------------------------------------------

/// One action at the alert's own size and weight, in the app's button language.
///
/// A struct rather than eight positional arguments: the call sites read as the control they
/// build, and a missing or swapped field is a compile error.
struct ActionButton<'a> {
    tok: ui::Tok,
    key: &'a str,
    caption: &'a str,
    kind: ButtonKind,
    width: f32,
    height: f32,
    font: f32,
    action: Action,
}

impl ActionButton<'_> {
    fn build(self) -> El {
        let (fill, ink) = match self.kind {
            ButtonKind::Primary => (self.tok.accent, self.tok.on_accent),
            ButtonKind::Neutral => (self.tok.panel, self.tok.text),
            ButtonKind::Destructive => (self.tok.panel, self.tok.danger),
            ButtonKind::Quiet => (Color::TRANSPARENT, self.tok.text2),
        };
        let control = el()
            .key(self.key.to_string())
            .role("button")
            .label(self.caption.to_string())
            .focusable(true)
            .size(self.width, self.height)
            .center()
            .radius(12.0)
            .fill(fill)
            .border(
                1.0,
                if self.kind == ButtonKind::Primary {
                    Color::TRANSPARENT
                } else {
                    self.tok.border
                },
            )
            .motion(motion::SNAPPY)
            .on_press(ui::on(self.action))
            .child(
                text(self.caption.to_string())
                    .font(TextStyle::new(self.font, 500.0))
                    .color(ink),
            );
        if self.kind == ButtonKind::Primary {
            ui::primary_light(control, &self.tok)
        } else {
            control
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Full-screen alert
// ---------------------------------------------------------------------------------------------

/// True when the alert is presented as the compact card instead of the full-screen layout.
///
/// The card is the user's own choice ([`Action::ToggleCompact`]); it gives way to every state
/// that asks for a decision or hides the meeting set, and to a sample that must never stand in
/// for a live alert.
pub fn shows_compact(state: &State) -> bool {
    state.alert.compact
        && !state.alert.confirming_dismiss
        && !state.alert.show_snoozes
        && !state.preview.is_alert()
        && !state.alert.is_empty()
}

/// The full-screen alert.
pub fn fullscreen(state: &State) -> El {
    let t = ui::theme(state);

    // A preview may never hide a meeting that needs attention.
    if state.preview.is_alert() && state.alert.is_empty() {
        return preview(&Preview::sample(state));
    }

    // The confirmation replaces the alert's content, as the Swift sheet blocks its parent.
    if state.alert.confirming_dismiss
        && let Some(reminder) = state.alert.selected_reminder()
    {
        return confirmation(state, reminder);
    }

    // Compact presentation: the same alert as a small card. The confirmation above, the open
    // snooze choices and a preview all keep the full-screen layout, so a deliberate decision is
    // never shown in a card the user did not ask for.
    if shows_compact(state) {
        return crate::ui::compact(state);
    }

    let Some(reminder) = state.alert.selected_reminder() else {
        return col()
            .key("alert-empty")
            .w_full()
            .h_full()
            .center()
            .fill(t.bg)
            .child(
                text("Keine offenen Erinnerungen")
                    .font(type_::BODY)
                    .color(t.text2),
            );
    };

    // Orbit's reading order: the simultaneous meetings, then the dial, then the meeting and its
    // controls. Nothing else competes with the dial for the eye.
    //
    // The key covers the whole column, so a selection that remounts the alert remounts every
    // control: a press that was aimed at one meeting cannot land on another meeting's button.
    let overlap = state.alert.count() > 1;
    let (width, height) = rune::memo::window_size().unwrap_or((1100., 800.));
    // Reserve equal space on both sides of the clock. On smaller displays
    // move the agenda outward first, then narrow it to keep the controls clear.
    let desktop = width >= 1100.;
    let day_width = DAY_WIDTH.min((width - 468.) / 2. - 12.);
    let side = if desktop {
        (width * 0.19 + day_width / 2.)
            .min((width - 550.) / 2.)
            .max(day_width + 12.)
    } else {
        0.
    };
    let main_width = width - 2. * side;
    let covered = desktop && overlap && {
        let today = state.now.date_naive();
        let events = state.day_events(today);
        state.alert.reminders.iter().all(|r| {
            r.event.start.date_naive() == today && events.iter().any(|e| e.same_version(&r.event))
        })
    };
    let diameter = if state.alert.show_snoozes {
        if desktop && main_width < 680. {
            152.
        } else {
            196.
        }
    } else if overlap {
        if covered {
            (height - 390.)
                .clamp(ORBIT_DIAMETER, 480.)
                .min(main_width - 48.)
        } else {
            ORBIT_DIAMETER
        }
    } else {
        let available = if desktop {
            main_width - 48.
        } else {
            width * 0.8
        };
        (height * 0.52).min(available).clamp(160., 480.)
    };
    let mut stack = col()
        // A replaced occurrence or privacy change must not leave the old title fading out.
        .transition(rune::Transition::none())
        .key(format!(
            "alert-actions-{}-{}",
            state.alert.interaction_revision, state.settings.show_event_titles
        ))
        .w_full()
        .items_center()
        .gap(0.0)
        .py(12.0)
        .px(24.0)
        .max_w(ALERT_CONTENT_WIDTH);

    if overlap && !covered {
        stack = stack.child(shield_navigation(state).pb(12.0));
    }
    // The alert is an overlay: it is painted while the agenda or the settings window still owns
    // `state.surface`, so its countdown key is named here rather than derived from the surface.
    stack = stack
        .child(ui::orbit_times(
            state,
            reminder.event.start,
            reminder.event.end,
            diameter,
            "alert-countdown",
        ))
        .child(el().key("shield-gap").h(if overlap { 12. } else { 24. }))
        .child(alert_meeting(state, reminder).key("shield-meeting"))
        .child(alert_actions(state, reminder).key("shield-controls"));

    let background = if t.dark {
        rune::hex("#0d1019").unwrap_or(t.bg)
    } else {
        t.bg
    };
    let main = col()
        .key("shield-main")
        .w(main_width)
        .h_full()
        .scroll(ScrollSpec::default())
        .child(
            el().key("shield-content")
                .w_full()
                // A minimum, not a fixed height: the column centres in a roomy window and grows
                // past it when the meeting needs more lines, so the viewport scrolls every
                // control into reach instead of clipping the overflow on both edges.
                .min_h_frac(1.0)
                .items_center()
                .justify_center()
                .child(stack),
        );
    let layout = row()
        .w_full()
        .h_full()
        .fill(background)
        .child(el().key("shield-margin").w(side))
        .child(main);
    if !desktop {
        return layout;
    }
    let day_height = (height - 64.).clamp(0., 640.);
    layout.child(
        col()
            .key("shield-agenda")
            .w(day_width)
            .h_full()
            .center()
            .transition(rune::Transition::none())
            .child(
                col()
                    .key("shield-day-frame")
                    .size(day_width, day_height)
                    .child(day::day(state)),
            ),
    )
}

fn shield_navigation(state: &State) -> El {
    let t = ui::theme(state);
    let count = state.alert.count();
    let current = state.alert.selected.min(count - 1);
    let revision = state.alert.interaction_revision;
    let arrow = |key: &'static str, direction: &str, glyph: &'static str, index: usize| {
        let target = &state.alert.reminders[index].event;
        let title = if state.settings.show_event_titles {
            target.title.clone()
        } else {
            format!("Termin {}", index + 1)
        };
        let label = format!("{direction} Termin: {title}");
        let destination = target.clone();
        el().key(key)
            .role("button")
            .label(label.clone())
            .help(label)
            .focusable(true)
            .tab_always(true)
            .press_on_return()
            .size(44., 40.)
            .center()
            .radius(10.)
            .press_fill(t.track)
            .on_press(move |s: &mut State, tx: &mut rune::Tx| {
                if s.alert.interaction_revision == revision
                    && s.alert
                        .reminders
                        .get(index)
                        .is_some_and(|r| r.event.same_version(&destination))
                {
                    s.dispatch(Action::SelectAlert(index));
                    if tx.press_point().is_none() {
                        tx.focus(key, true);
                    }
                }
            })
            .child(text(glyph).font(TextStyle::new(23., 400.)).color(t.text2))
    };
    row()
        .key("alert-switcher")
        .role("group")
        .label("Gleichzeitige Termine")
        .items_center()
        .child(arrow(
            "alert-overlap-prev",
            "Vorheriger",
            "‹",
            (current + count - 1) % count,
        ))
        .child(
            text(format!("{} von {count}", current + 1))
                .key("alert-overlap-count")
                .font(TextStyle::new(14., 500.))
                .color(t.text2)
                .align(Align::Center)
                .min_w(72.),
        )
        .child(arrow(
            "alert-overlap-next",
            "Nächster",
            "›",
            (current + 1) % count,
        ))
}

/// Compact card tabs.
///
/// Selection only moves between meetings that are already on screen: the pills are the alert's
/// own reminders, in the order the engine reported them, so the switcher can never reach a
/// meeting the alert does not carry.
///
/// The strip fits its container, capped at [`SWITCHER_MAX_WIDTH`].
pub(crate) fn switcher(state: &State) -> El {
    let t = ui::theme(state);
    let mut strip = row()
        .key("alert-switcher")
        .role("group")
        // The count the old selector announced stays in the accessible name: the pills show the
        // meetings, and a screen reader still hears why there are several.
        .label(format!("{} gleichzeitige Termine", state.alert.count()))
        .w_full()
        .max_w(SWITCHER_MAX_WIDTH)
        .items_center()
        .gap(6.0);
    for (index, reminder) in state.alert.reminders.iter().enumerate() {
        let selected = index == state.alert.selected;
        // The same two meeting colours the compact card uses, so a meeting keeps its colour when
        // the alert changes size.
        let tint = if index % 2 == 0 { t.accent } else { t.success };
        strip = strip.child(
            el().key(format!("alert-overlap-{index}"))
                .role("tab")
                .label(format!(
                    "Erinnerung für {} um {} anzeigen",
                    reminder.event.title,
                    ui::clock_time(reminder.event.start)
                ))
                .a11y_value(if selected {
                    "Ausgewählt"
                } else {
                    "Nicht ausgewählt"
                })
                .checked(selected)
                .focusable(true)
                .h(38.0)
                .px(12.0)
                .radius(10.0)
                .grow(1.0)
                .min_w(0.0)
                .items_center()
                .justify_center()
                .gap(6.0)
                // The selected pill is the meeting's own colour at the reference's 10% tint,
                // with a 38% hairline; the others wait on the surface, a dot apart.
                .fill(if selected {
                    tint.alpha(0.12)
                } else {
                    t.text.alpha(0.02)
                })
                .border(
                    1.0,
                    if selected {
                        tint.alpha(0.4)
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .motion(motion::SNAPPY)
                .on_press(ui::on(Action::SelectAlert(index)))
                .child(el().size(8.0, 8.0).radius(4.0).fill(tint))
                .child(
                    text(reminder.event.title.clone())
                        .font(TextStyle::new(15.0, 500.0))
                        .color(if selected { tint } else { t.text2 })
                        .max_lines(1)
                        .truncate(),
                ),
        );
    }
    strip
}

/// The meeting the dial counts down to: its title, where it opens and the metadata warnings.
///
/// This is the part that grows with the content. Nothing here is a control: every decision lives
/// in [`alert_actions`], so a long title can push the column taller without stranding an action.
fn alert_meeting(state: &State, reminder: &Reminder) -> El {
    let mut t = ui::theme(state);
    if state.alert.selected % 2 == 1 {
        t.accent = t.success;
    }
    let event = &reminder.event;
    let has_room = event.room.as_deref().is_some_and(|room| !room.is_empty());
    let any_room = state
        .alert
        .reminders
        .iter()
        .any(|r| r.event.room.as_deref().is_some_and(|room| !room.is_empty()));
    let any_stale = state.alert.any_stale();
    let any_linkless = state.alert.any_without_link();

    // The dial carries the countdown and the meeting's own time range, so the column starts at
    // the meeting itself: title, then where it opens and which calendar it came from.
    let mut column = col()
        .w_full()
        .items_center()
        .child(
            text(if state.settings.show_event_titles {
                event.title.as_str()
            } else {
                "Termin"
            })
            .key("alert-title")
            .role("heading")
            .font(TextStyle::new(38.0, 580.0).tracking(-1.8))
            .color(t.text)
            .max_lines(4)
            .w_full()
            .align(Align::Center)
            .wrap(),
        )
        .child({
            let mut detail = row().items_center().gap(8.).pt(4.);
            let provider = if let Some(link) = event.link() {
                detail = detail.child(icon(&CAMERA, 18.).color(t.text2));
                link.kind.label()
            } else {
                "Kalendereintrag"
            };
            let label = if state.alert.count() > 1 {
                format!("{} · {}", provider, state.calendar_name(event))
            } else {
                provider.to_owned()
            };
            if state.alert.count() == 1 && state.can_snooze(reminder) {
                detail = detail
                    .key("alert-details")
                    .role("button")
                    .label("Weitere Aktionen")
                    .help("Weitere Zeiten, stummschalten oder kompakt anzeigen")
                    .focusable(true)
                    .expanded(state.alert.show_snoozes)
                    .on_press(ui::on(Action::ToggleSnoozes));
            }
            detail.child(
                text(label)
                    .key("alert-detail")
                    .font(TextStyle::new(16., 400.))
                    .color(t.text2)
                    .max_lines(1)
                    .truncate(),
            )
        });

    // Optional metadata keeps its space across the overlap set so switching the selected meeting
    // never moves the dial, the title or the action buttons.
    if any_room {
        let mut room = row()
            .items_center()
            .gap(5.0)
            .h(32.0)
            .pt(6.0)
            .opacity(if has_room { 1.0 } else { 0.0 })
            .child(icon(&PIN, 13.0).color(t.text2))
            .child(
                text(event.room.clone().unwrap_or_default())
                    .font(type_::BODY)
                    .color(t.text2)
                    .max_lines(2),
            );
        if !has_room {
            room = room.inert();
        }
        column = column.child(room);
    }
    if any_stale {
        let mut stale = row()
            .items_center()
            .gap(5.0)
            .pt(10.0)
            .opacity(if event.from_cache { 1.0 } else { 0.0 })
            .child(icon(&WARNING, 13.0).color(t.warning))
            .child(ui::warning(&t, "Kalenderdaten eventuell veraltet"));
        if !event.from_cache {
            stale = stale.inert();
        }
        column = column.child(stale);
    }
    if any_linkless {
        let mut linkless = ui::warning(&t, "Kein Meeting-Link. Öffne den Kalendereintrag.")
            .pt(10.0)
            .opacity(if event.has_link() { 0.0 } else { 1.0 });
        if event.has_link() {
            linkless = linkless.inert();
        }
        column = column.child(linkless);
    }
    column
}

/// Every control the full-screen alert offers, below the meeting.
///
/// They follow the meeting in the alert's one column, so the reading order is the dial, the
/// meeting and then the decision. The column's revision key ([`fullscreen`]) remounts them when
/// the selected meeting changes; each key names the action, not the meeting.
fn alert_actions(state: &State, reminder: &Reminder) -> El {
    let mut t = ui::theme(state);
    if state.alert.selected % 2 == 1 {
        t.accent = t.success;
    }
    let event = &reminder.event;
    let can_snooze = state.can_snooze(reminder);

    let join_label = if event.has_link() {
        "Beitreten"
    } else {
        "Termin öffnen"
    };
    let safe_seconds = (event.start - state.now).num_seconds() - 10;
    let seconds = state.settings.default_snooze.min(safe_seconds);
    let delay = if seconds % 60 == 0 {
        format!("{} Min.", seconds / 60)
    } else {
        format!("{seconds} Sek.")
    };
    let snooze = if seconds < state.settings.default_snooze {
        Action::Snooze(Some(crate::state::SnoozeChoice {
            seconds,
            label: delay.clone(),
        }))
    } else {
        Action::Snooze(None)
    };
    let can_snooze = can_snooze && seconds > 0;
    let mut snooze_button = row()
        .key("alert-snooze")
        .role("button")
        .label("Snooze")
        .focusable(true)
        .size(ACTION_WIDTH, 48.)
        .center()
        .gap(8.)
        .radius(12.)
        .fill(t.text.alpha(0.055))
        .press_fill(t.track)
        .on_press(ui::on(snooze))
        .disabled(!can_snooze)
        .child(text("Snooze").font(TextStyle::new(15., 400.)).color(t.text));
    if can_snooze {
        snooze_button = snooze_button
            .a11y_value(delay.clone())
            .child(text(delay).font(TextStyle::new(14., 400.)).color(t.text2));
    }
    let mut column = col()
        .w_full()
        .items_center()
        .child(
            row()
                .justify_center()
                .items_center()
                .gap(ACTION_GAP)
                .pt(if state.alert.count() > 1 { 12. } else { 24. })
                .child(
                    row()
                        .key("alert-join")
                        .fill(t.accent)
                        .role("button")
                        .label(join_label)
                        .focusable(true)
                        .size(ACTION_WIDTH, 48.)
                        .center()
                        .gap(8.)
                        .radius(12.)
                        .on_press(ui::on(Action::Join))
                        .default_button()
                        .child(
                            text(join_label)
                                .font(TextStyle::new(15., 550.))
                                .color(t.on_accent),
                        )
                        .child(icon(&ARROW, 15.).color(t.on_accent)),
                )
                .child(snooze_button),
        )
        .child(el().h(ACTION_GAP))
        .child(dismiss_hold(state));

    if !can_snooze {
        column = column.child(
            text("Zu spät für Snooze")
                .font(type_::LABEL)
                .color(t.text2)
                .pt(8.)
                .key("alert-snooze-unavailable"),
        );
    }
    if state.alert.count() == 1 && can_snooze && !state.alert.show_snoozes {
        return column;
    }

    if can_snooze {
        let chevron = if state.alert.show_snoozes {
            &CHEVRON_DOWN
        } else {
            &CHEVRON_RIGHT
        };
        let mut choices = row().justify_center().gap(8.0).pt(10.0);
        for choice in &reminder.snoozes {
            choices = choices.child(ui::button(
                &t,
                &format!("alert-snooze-{}", choice.seconds),
                &if choice.label.starts_with("Until") {
                    "Bis 10 Sek. vorher".to_owned()
                } else {
                    choice.label.clone()
                },
                ButtonKind::Neutral,
                Action::Snooze(Some(choice.clone())),
            ));
        }
        if !state.alert.show_snoozes {
            choices = el();
        }
        column = column.child(
            col()
                .items_center()
                .pt(10.0)
                .child(
                    el().key("alert-snooze-options")
                        .role("button")
                        .label("Weitere Zeiten")
                        .expanded(state.alert.show_snoozes)
                        .focusable(true)
                        .px(2.0)
                        .py(2.0)
                        .radius(4.0)
                        .motion(motion::SNAPPY)
                        .on_press(ui::on(Action::ToggleSnoozes))
                        .child(
                            row()
                                .items_center()
                                .gap(5.0)
                                .child(icon(chevron, 10.0).color(t.text2))
                                .child(text("Weitere Zeiten").font(type_::LABEL).color(t.text2)),
                        ),
                )
                .child(choices),
        );
    }

    let compact_ready = state.alert.count() == 1 || !state.alert.show_snoozes;
    column = column.child(
        row()
            .items_center()
            .justify_center()
            .gap(18.0)
            .pt(10.0)
            .child(
                el().key("alert-mute")
                    .role("button")
                    .label("Hier bleiben")
                    .help("Nur diesen Termin bis zum Ende stummschalten")
                    .focusable(true)
                    .px(3.0)
                    .py(2.0)
                    .motion(motion::SNAPPY)
                    .on_press(ui::on(Action::Mute))
                    .child(text("Hier bleiben").font(type_::LABEL).color(t.text2)),
            )
            .child(
                el().key("alert-compact")
                    .role("button")
                    .label("Kompakt")
                    // The card yields to open snooze choices, so the control that opens it waits
                    // for them: a press that changed nothing would read as a broken button.
                    .help(if compact_ready {
                        "Kleine Erinnerung anzeigen"
                    } else {
                        "Schließe zuerst die Zeitauswahl"
                    })
                    .disabled(!compact_ready)
                    .focusable(true)
                    .px(3.0)
                    .py(2.0)
                    .motion(motion::SNAPPY)
                    .on_press(|s: &mut State| {
                        if s.alert.show_snoozes {
                            s.dispatch(Action::ToggleSnoozes);
                        }
                        s.dispatch(Action::ToggleCompact);
                    })
                    .child(text("Kompakt").font(type_::LABEL).color(t.text2)),
            ),
    );

    if state.alert.count() > 1 {
        column = column.child(
            el().key("alert-snooze-all")
                .role("button")
                .label("Alle später erinnern")
                .help("Unmittelbar bevorstehende Termine bleiben sichtbar")
                .focusable(true)
                .pt(10.0)
                .px(3.0)
                .py(2.0)
                .motion(motion::SNAPPY)
                .on_press(ui::on(Action::SnoozeAll))
                .disabled(!state.alert.any_snoozable())
                .child(
                    text("Alle später erinnern")
                        .font(type_::LABEL)
                        .color(t.text2),
                ),
        );
    }
    column
}

/// Only Rune's long-press recognizer commits. The progress line is paint-only.
fn dismiss_hold(state: &State) -> El {
    let t = ui::theme(state);
    let revision = state.alert.interaction_revision;
    let overlapping = state.alert.count() > 1;
    let mint = state.alert.selected % 2 == 1;
    // Keep progress across countdown repaints, never across a change of meeting.
    rune::memo::memo(
        "alert-dismiss-hold",
        (revision, t.dark, mint, overlapping),
        || hold_button(t, revision, overlapping, mint),
    )
}

fn hold_button(t: ui::Tok, revision: u64, overlapping: bool, mint: bool) -> El {
    let hint = if overlapping {
        "Drei Sekunden halten oder mit der Tastatur bestätigen. Andere Termine bleiben sichtbar."
    } else {
        "Drei Sekunden halten oder mit der Tastatur bestätigen."
    };
    let accent = if mint { t.success } else { t.accent };
    let progress = rune::Live::new(0.0_f32);
    let width = progress.smooth_with(Curve::tween(DISMISS_HOLD.as_secs_f32(), Easing::LINEAR));
    row()
        .key("alert-dismiss-hold")
        .role("button")
        .label("Erinnerung stoppen")
        .a11y_value("3 s halten")
        .help(hint)
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .size(ROW_WIDTH, 48.)
        .px(16.)
        .items_center()
        .gap(8.)
        .radius(12.)
        .justify_center()
        .on_pressing_change_any(move |down, _| {
            if down {
                progress.set(1.);
            } else {
                progress.snap(0.);
            }
        })
        .press_fill(accent.alpha(0.08))
        .press_motion(
            Curve::tween(DISMISS_HOLD.as_secs_f32(), Easing::LINEAR),
            Curve::tween(0., Easing::LINEAR),
        )
        // Rune delivers an ordinary press on early pointer release. Only
        // keyboard and accessibility activation should open the dialog.
        .on_press(move |s: &mut State, tx: &mut rune::Tx| {
            if tx.press_point().is_none() && s.alert.interaction_revision == revision {
                s.dispatch(Action::RequestDismiss);
            }
        })
        .on_long_press(move |s: &mut State, _pointer, _tx| {
            if s.alert.interaction_revision == revision {
                s.dispatch(Action::RequestDismiss);
                s.dispatch(Action::ConfirmDismiss);
            }
        })
        .long_press_delay(DISMISS_HOLD)
        .child(
            el().key("alert-dismiss-progress")
                .absolute(12., 44.)
                .size(ROW_WIDTH - 24., 2.)
                .origin(0., 0.5)
                .fill(accent)
                .live_w_frac(width),
        )
        .child(
            text("Erinnerung stoppen")
                .font(TextStyle::new(13., 400.))
                .color(t.text2),
        )
        .child(
            text("3 s halten")
                .font(TextStyle::new(12., 400.))
                .color(t.text2),
        )
}

/// The dismissal sheet's content: the Swift `NSAlert` copy, with Cancel as the default button.
fn confirmation(state: &State, reminder: &Reminder) -> El {
    let t = ui::theme(state);
    col()
        .key("alert-confirmation")
        .w_full()
        .h_full()
        .fill(t.bg)
        .items_center()
        .justify_center()
        .child(
            col()
                .key("dismissal-sheet")
                .role("dialog")
                .label("Erinnerung stoppen?")
                .modal::<State>(false, |s| {
                    s.dispatch(Action::CancelDismiss);
                })
                .w(420.0)
                .gap(10.0)
                .px(20.0)
                .py(18.0)
                .radius(10.0)
                .fill(t.panel)
                .border(1.0, t.border)
                .child(
                    row()
                        .items_center()
                        .gap(7.0)
                        .child(icon(&WARNING, 14.0).color(t.warning))
                        .child(ui::heading(&t, "Erinnerung stoppen?")),
                )
                .child(ui::caption(
                    &t,
                    &format!(
                        "Für „{}“ wirst du nur bei wichtigen Änderungen erneut erinnert. Andere Termine bleiben aktiv.",
                        if state.settings.show_event_titles { &reminder.event.title } else { "diesen Termin" }
                    ),
                ))
                .child(
                    row()
                        .key(format!("dismiss-actions-{}",state.alert.interaction_revision))
                        .w_full()
                        .justify_end()
                        .gap(10.0)
                        .pt(8.0)
                        .child(
                            ActionButton {
                                tok: t,
                                key: "dismissal-cancel",
                                caption: "Abbrechen",
                                kind: ButtonKind::Primary,
                                width: 90.0,
                                height: 30.0,
                                font: 12.0,
                                action: Action::CancelDismiss,
                            }
                            .build()
                            .default_button(),
                        )
                        .child(
                            ActionButton {
                                tok: t,
                                key: "dismissal-confirm",
                                caption: "Erinnerung stoppen",
                                kind: ButtonKind::Destructive,
                                width: 160.0,
                                height: 30.0,
                                font: 12.0,
                                action: Action::ConfirmDismiss,
                            }
                            .build(),
                        ),
                ),
        )
}

// ---------------------------------------------------------------------------------------------
// Join fallback strip
// ---------------------------------------------------------------------------------------------

/// The join fallback surface: the newest join result, with the stack counted above it.
///
/// The native strip is one 548×86 window. Older strips scroll below the newest one.
/// Closing or dismissing a strip never touches another meeting's
/// alert or another strip's timer, because both stay in [`State`].
pub fn fallback(state: &State) -> El {
    let t = ui::theme(state);
    if let Some(id) = &state.notification.alternate {
        let identifier = format!("{}{id}", crate::shell::NOTIFICATION_PREFIX);
        return row()
            .key("private-reminder")
            .w_full()
            .h_full()
            .center()
            .gap(16.0)
            .fill(t.bg)
            .child(text("Meeting-Erinnerung").font(type_::BODY).color(t.text))
            .child(
                el().key(format!("alternate-{id}")).child(
                    el().key("show-reminder")
                        .role("button")
                        .label("Erinnerung anzeigen")
                        .focusable(true)
                        .center()
                        .size(176.0, 32.0)
                        .fill(t.accent)
                        .on_press(move |s: &mut State| {
                            s.notification.request = Some(identifier.clone())
                        })
                        .child(
                            text("Erinnerung anzeigen")
                                .font(type_::BODY)
                                .color(t.on_accent),
                        ),
                ),
            );
    }

    // Every strip is mounted with its own controls and its own clock, newest first: the 548×86
    // native window shows the newest join in full, and older strips scroll below it. Indices stay
    // the state's own, so each control acts on the strip it is painted in.
    if state.fallbacks.is_empty() {
        return col()
            .key("fallback-empty")
            .w_full()
            .h_full()
            .center()
            .fill(t.bg)
            .child(
                text("Kein Beitrittsergebnis")
                    .font(type_::BODY)
                    .color(t.text2),
            );
    }

    let mut stack = col()
        .key(ui::keys::FALLBACK_STACK)
        .w_full()
        .h_full()
        .gap(2.0)
        .pt(if state.fallbacks.len() > 1 { 1.0 } else { 8.0 })
        .min_w(0.0)
        .scroll(ScrollSpec::default());
    if state.fallbacks.len() > 1 {
        stack = stack.child(
            text(format!("{} Hinweise", state.fallbacks.len()))
                .font(type_::LABEL)
                .color(t.text2)
                .key(ui::keys::FALLBACK_COUNT),
        );
    }
    for index in (0..state.fallbacks.len()).rev() {
        let strip = &state.fallbacks[index];
        stack = stack.child(
            col()
                .key(format!("strip-instance-{}", strip.instance))
                .w_full()
                .child(fallback_strip(state, index, strip)),
        );
    }
    col().w_full().h_full().fill(t.bg).child(stack)
}

fn fallback_strip(state: &State, index: usize, strip: &crate::state::FallbackAlert) -> El {
    let t = ui::theme(state);
    let fallback = &strip.state;
    let failed = fallback.error.is_some();

    let headline = if failed {
        "Meeting konnte nicht geöffnet werden".to_owned()
    } else {
        format!("Geöffnet in {}", fallback.opened_in)
    };
    let mut details = col().gap(2.0).grow(1.0).min_w(0.0).child(
        text(headline)
            .font(TextStyle::new(13., 550.))
            .max_lines(2)
            .wrap()
            .color(if failed { t.warning } else { t.text })
            .key(ui::keys::fallback_headline(index)),
    );
    if let Some(detail) = fallback.detail() {
        // A warning (such as the urgent default-profile fallback) is secondary; a failure is not,
        // and neither is ever hidden behind the headline.
        details = details.child(
            text(detail)
                .font(type_::LABEL)
                .color(if failed { t.warning } else { t.text2 })
                .max_lines(2)
                .wrap()
                .key(ui::keys::fallback_detail(index)),
        );
    }

    let strip_row = row()
        .key(ui::keys::fallback_row(index))
        .w_full()
        .h(if state.fallbacks.len() > 1 {
            66.0
        } else {
            70.0
        })
        .items_center()
        .gap(8.0)
        .px(8.0)
        .py(4.0)
        .radius(10.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .child(
            icon(if failed { &WARNING } else { &CHECK }, 15.0).color(if failed {
                t.warning
            } else {
                rune::hex(if t.dark { "#30d158" } else { "#1a9e3e" }).unwrap_or(t.accent)
            }),
        )
        .child(details);

    strip_row
        .child(
            text(format!("{}s", strip.seconds_left(state.now)))
                .font(type_::LABEL)
                .color(t.text2)
                .key(ui::keys::fallback_timer(index)),
        )
        .child(ui::button(
            &t,
            &ui::keys::fallback_open_again(index),
            "Erneut öffnen",
            ButtonKind::Neutral,
            Action::FallbackOpenAgainAt(index),
        ))
        .child(ui::button(
            &t,
            &ui::keys::fallback_dismiss(index),
            "Verwerfen",
            ButtonKind::Primary,
            Action::FallbackDismissAt(index),
        ))
        .child(
            el().key(ui::keys::fallback_close(index))
                .role("button")
                .label("Hinweis schließen")
                .help("Hinweis schließen")
                .focusable(true)
                .size(24.0, 24.0)
                .center()
                .radius(5.0)
                .motion(motion::SNAPPY)
                .on_press(ui::on(Action::FallbackCloseAt(index)))
                .child(icon(&XMARK, 12.0).color(t.text2)),
        )
}

// ---------------------------------------------------------------------------------------------
// Typed preview isolation
// ---------------------------------------------------------------------------------------------

/// A sample alert that can never touch reminder state or launch a meeting.
///
/// The type holds no [`State`], so its controls cannot dispatch: the isolation is structural,
/// not a flag the render function must remember to check. The dial is built once, from the live
/// appearance and clock, and is made inert here: a sample dial can neither switch meetings nor
/// join one.
#[derive(Clone)]
pub struct Preview {
    tok: ui::Tok,
    /// The dial, already built: it needs [`State`] for its palette and clock, and the sample keeps
    /// no such handle.
    dial: El,
}

impl Preview {
    /// The synthetic sample a preview shows. The live state is read once for its appearance and
    /// clock, and is not retained: the preview keeps no handle to anything it could change.
    pub fn sample(state: &State) -> Self {
        let start = state.now + chrono::Duration::minutes(2);
        let end = start + chrono::Duration::minutes(30);
        Self {
            tok: ui::theme(state),
            dial: ui::orbit_times(state, start, end, ORBIT_DIAMETER, "preview-countdown"),
        }
    }
}

/// The preview surface: the real alert layout with inert, disabled controls.
pub fn preview(p: &Preview) -> El {
    let t = p.tok;

    col()
        .w_full()
        .h_full()
        .fill(t.bg)
        .scroll(ScrollSpec::default())
        .child(
            // A minimum, not a fixed height, so a preview that outgrows the window scrolls
            // instead of clipping its own controls at both edges.
            el().w_full()
                .min_h_frac(1.0)
                .items_center()
                .justify_center()
                .child(
                    col()
                        .w_full()
                        .items_center()
                        .gap(0.0)
                        .py(32.0)
                        .px(24.0)
                        .max_w(ALERT_CONTENT_WIDTH)
                        .child(
                            row()
                                .items_center()
                                .px(9.0)
                                .py(4.0)
                                .radius(6.0)
                                .fill(t.track)
                                .child(
                                    text("Vorschau · Aktionen deaktiviert")
                                        .font(type_::LABEL)
                                        .color(t.text2)
                                        .key("preview-banner"),
                                ),
                        )
                        .child(p.dial.clone().inert().pt(14.0).pb(14.0))
                        .child(
                            text("Designrunde")
                                .role("heading")
                                .font(TextStyle::new(38.0, 600.0))
                                .color(t.text)
                                .w_full()
                                .align(Align::Center)
                                .pb(8.0),
                        )
                        .child(
                            text("Google Meet")
                                .w_full()
                                .font(type_::BODY)
                                .color(t.text2)
                                .align(Align::Center),
                        )
                        .child(
                            row()
                                .items_center()
                                .gap(5.0)
                                .h(36.0)
                                .pt(8.0)
                                .child(icon(&PIN, 13.0).color(t.text2))
                                .child(
                                    text("Raum 4 · Dritter Stock")
                                        .font(type_::BODY)
                                        .color(t.text2),
                                ),
                        )
                        .child(
                            row()
                                .justify_center()
                                .items_center()
                                .gap(12.0)
                                .pt(26.0)
                                .child(inert_action(
                                    &t,
                                    "preview-join",
                                    "Beitreten",
                                    ACTION_WIDTH,
                                    true,
                                ))
                                .child(inert_action(
                                    &t,
                                    "preview-snooze",
                                    "Snooze",
                                    ACTION_WIDTH,
                                    false,
                                )),
                        )
                        .child(
                            row()
                                .items_center()
                                .justify_center()
                                .gap(18.0)
                                .pt(18.0)
                                .child(inert_action(
                                    &t,
                                    "preview-dismiss",
                                    "Erinnerung stoppen · 3 s halten",
                                    ROW_WIDTH,
                                    false,
                                )),
                        )
                        .child(
                            ActionButton {
                                tok: t,
                                key: "preview-close",
                                caption: "Vorschau schließen",
                                kind: ButtonKind::Neutral,
                                width: 150.0,
                                height: 30.0,
                                font: 12.0,
                                action: Action::ClosePreview,
                            }
                            .build()
                            .pt(8.0),
                        ),
                ),
        )
}

/// A control that looks like the real action and does nothing: no handler, and disabled for
/// pointer, keyboard and assistive technology.
fn inert_action(t: &ui::Tok, key: &str, caption: &str, width: f32, primary: bool) -> El {
    el().key(key.to_string())
        .role("button")
        .label(caption.to_string())
        .a11y_value("In der Vorschau deaktiviert")
        .disabled(true)
        .focusable(false)
        .size(width, 48.0)
        .center()
        .radius(12.0)
        .fill(if primary { t.accent } else { t.panel })
        .border(
            1.0,
            if primary {
                Color::TRANSPARENT
            } else {
                t.border
            },
        )
        .opacity(0.5)
        .child(
            text(caption.to_string())
                .font(TextStyle::new(16.0, 500.0))
                .color(if primary { t.on_accent } else { t.text }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Effect, FallbackState, Surface};
    use chrono::Duration;
    use rune::{Cx, Env, Runtime};

    fn alert_state() -> State {
        let mut state = crate::demo::state();
        state.surface = Surface::Alert;
        state.effects.clear();
        state
    }

    fn runtime(state: State) -> Runtime<State> {
        let surface = state.surface;
        Runtime::new(state, ui::app_view, surface.size(), Env::new(true, 2.0))
    }

    /// A control below a scroll viewport is laid out but not clickable; the shared helper
    /// scrolls it into reach before clicking, so a clipped strip fails loudly instead of passing.
    fn click(rt: &mut Runtime<State>, key: &str) {
        crate::testkit::press(rt, key);
    }

    fn invoke_dismiss(rt: &mut Runtime<State>) {
        assert!(rt.accessibility_action(
            "alert-dismiss-hold",
            rune::rune_a11y::Action::Click,
            None
        ));
        rt.frame(crate::testkit::FRAME);
    }

    fn hold(rt: &mut Runtime<State>, key: &str, seconds: f64) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
        rt.pointer_down(x, y);
        for _ in 0..(seconds * 60.0) as usize {
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(x, y);
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }
    }

    fn two_due() -> State {
        let mut state = alert_state();
        assert!(
            state.alert.count() >= 2,
            "the demo must raise two overlapping reminders"
        );
        state.alert.selected = 0;
        state
    }

    /// A presented control's box, in the window's own points.
    fn rect(rt: &Runtime<State>, key: &str) -> [f32; 4] {
        rt.presented(key)
            .unwrap_or_else(|| panic!("no presented control {key:?}"))
            .0
    }

    #[test]
    fn shield_reference_geometry_and_language() {
        use chrono::Timelike;
        let mut state = two_due();
        let start = state
            .now
            .with_hour(10)
            .unwrap()
            .with_minute(0)
            .unwrap()
            .with_second(0)
            .unwrap();
        state.now = start - Duration::seconds(222);
        state.settings.default_snooze = 60;
        state.alert.reminders.truncate(1);
        let event = &mut state.alert.reminders[0].event;
        event.room = None;
        event.start = start;
        event.end = start + Duration::minutes(30);
        let mut rt = Runtime::new(state, ui::app_view, (1100., 800.), Env::new(true, 1.));
        rt.frame(0.);
        let join = rect(&rt, "alert-join");
        let snooze = rect(&rt, "alert-snooze");
        let stop = rect(&rt, "alert-dismiss-hold");
        assert_eq!(&join[2..], &[180., 48.]);
        assert_eq!(&snooze[2..], &join[2..]);
        assert_eq!(snooze[0] - join[0], 192.);
        assert_eq!(stop, [join[0], join[1] + 60., 372., 48.]);
        assert_eq!(rect(&rt, "orbit")[2], 416.);
        let tree = rt.accessibility_json().to_string();
        assert!(tree.contains("Beitreten") && tree.contains("Erinnerung stoppen"));
        assert!(tree.contains("3 Min.") && tree.contains("10:00 – 10:30"));
        click(&mut rt, "alert-snooze");
        assert!(
            rt.state
                .effects
                .iter()
                .any(|e| matches!(e, Effect::Schedule { seconds: 60, .. }))
        );
    }

    #[test]
    fn shield_early_release_never_dismisses() {
        for seconds in [1.5, 0., 2.95] {
            let mut rt = runtime(two_due());
            rt.frame(0.);
            let before = rt.state.derived.due.clone();
            hold(&mut rt, "alert-dismiss-hold", seconds);
            assert!(
                !rt.state.alert.confirming_dismiss,
                "dialog after {seconds}s"
            );
            assert!(rt.find("dismissal-confirm").is_none());
            assert_eq!(rt.state.derived.due, before);
            assert!(rt.state.effects.is_empty());
        }
    }

    #[test]
    fn shield_progress_reaches_half_the_button_after_a_second_and_a_half() {
        let mut rt = runtime(two_due());
        rt.frame(0.);
        let (x, y) = rt.find("alert-dismiss-hold").unwrap();
        rt.pointer_down(x, y);
        for frame in 0..90 {
            if frame == 60 {
                rt.update(|s, _| s.now += Duration::seconds(1));
            }
            rt.frame(1. / 60.);
        }
        let image = rt.capture_subtree_pixels("alert-dismiss-hold").unwrap();
        let (w, h) = image.size();
        let pixels = image.rgba();
        // The middle of the progress stroke is three points above the bottom.
        let alpha = |x: u32| pixels[4 * ((h - 6) * w + x) as usize + 3];
        assert!(
            alpha(w * 2 / 5).saturating_sub(alpha(w * 3 / 5)) > 100,
            "the line should reach 40% but not 60%"
        );
        rt.pointer_up(x, y);
        rt.frame(0.);
        assert_eq!(rt.state.alert.count(), 2);
        assert!(!rt.state.alert.confirming_dismiss);
    }

    #[test]
    fn shield_snooze_returns_before_the_danger_point() {
        let mut state = two_due();
        state.settings.default_snooze = 120;
        state.alert.reminders[0].event.start = state.now + Duration::seconds(46);
        let mut rt = runtime(state);
        rt.frame(0.);
        click(&mut rt, "alert-snooze");
        assert!(
            rt.state
                .effects
                .iter()
                .any(|e| matches!(e, Effect::Schedule { seconds: 36, .. }))
        );
    }

    #[test]
    fn shield_single_meeting_keeps_secondary_actions_reachable() {
        let mut state = two_due();
        let id = state.alert.reminders[0].event.id.clone();
        state.events.retain(|e| e.id == id);
        state.refresh();
        assert_eq!(state.alert.count(), 1);
        let mut rt = runtime(state);
        rt.frame(0.);
        assert!(rt.find("alert-snooze-options").is_none());
        assert!(rt.find("alert-switcher").is_none());
        click(&mut rt, "alert-details");
        assert!(rt.find("alert-mute").is_some());
        click(&mut rt, "alert-compact");
        assert!(shows_compact(&rt.state));
    }

    #[test]
    fn the_dial_sits_above_the_title_at_the_reference_size() {
        let mut rt = runtime(two_due());
        rt.frame(0.0);
        let dial = rect(&rt, "orbit");
        let digits = rect(&rt, "alert-countdown");
        let title = rect(&rt, "alert-title");
        assert!(
            (dial[2] - ORBIT_DIAMETER).abs() < 1.0,
            "the dial is {:.1} pt wide, not {ORBIT_DIAMETER}",
            dial[2]
        );
        assert!(
            digits[1] >= dial[1] && digits[1] + digits[3] <= dial[1] + dial[3],
            "the countdown text is drawn inside the dial"
        );
        assert!(
            dial[1] + dial[3] <= title[1],
            "the dial sits above the title"
        );
    }

    #[test]
    fn shield_navigation_wraps_many_meetings_and_keeps_keyboard_focus() {
        let mut state = two_due();
        for i in 2..24 {
            let mut event = state.alert.reminders[0].event.clone();
            event.id = format!("meeting-{i}");
            event.title = format!("Termin mit langem Titel {i}");
            event.ical_uid = None;
            state.events.push(event);
        }
        state.refresh();
        assert_eq!(state.alert.count(), 24);
        state.alert.selected = 0;
        let mut rt = runtime(state);
        rt.frame(0.);
        assert_actions_inside_window(&rt);
        let tree = rt.accessibility_json().to_string();
        for (dir, index) in [("Vorheriger", 23), ("Nächster", 1)] {
            assert!(tree.contains(&format!(
                "{dir} Termin: {}",
                rt.state.alert.reminders[index].event.title
            )));
        }
        rt.update(|_, tx| tx.focus("alert-overlap-prev", true));
        rt.frame(0.);
        for (key, index) in [(rune::Key::Enter, 23), (rune::Key::Text(" ".into()), 22)] {
            rt.key(rune::KeyEvent {
                key,
                mods: Default::default(),
            });
            rt.frame(0.);
            assert_eq!(rt.state.alert.selected, index);
        }
        click(&mut rt, "alert-overlap-next");
        click(&mut rt, "alert-overlap-next");
        assert_eq!(rt.state.alert.selected, 0);
        rt.update(|s, _| s.settings.show_event_titles = false);
        rt.frame(0.);
        let tree = rt.accessibility_json().to_string();
        assert!(tree.contains("Nächster Termin: Termin 2"));
        assert!(!tree.contains("Termin mit langem Titel"));
    }

    #[test]
    fn desktop_shield_keeps_navigation_when_an_alarm_is_missing_from_the_agenda() {
        let mut state = two_due();
        let missing = state.alert.reminders[1].event.id.clone();
        state.events.retain(|e| e.id != missing);
        let mut rt = Runtime::new(state, ui::app_view, (1100., 720.), Env::new(true, 1.));
        rt.frame(0.);
        assert_actions_inside_window(&rt);
        assert!(rt.find("alert-overlap-next").is_some());
    }

    #[test]
    fn desktop_shield_keeps_stressed_controls_beside_the_day() {
        let mut rt = Runtime::new(stressed(), ui::app_view, (1100., 720.), Env::new(true, 1.));
        rt.frame(0.);
        for key in [
            "alert-title",
            "alert-join",
            "alert-snooze",
            "alert-dismiss-hold",
            "alert-snooze-all",
        ] {
            let [x, y, w, h] = rect(&rt, key);
            assert!(
                x >= 0.
                    && x + w <= rect(&rt, "alert-day-panel")[0] - 12.
                    && y >= 0.
                    && y + h <= 720.1,
                "{key}: {x},{y} {w}x{h}"
            );
        }
    }

    #[test]
    fn desktop_shield_reserves_the_day_panel_and_centres_the_dial() {
        let mut state = crate::demo::timeline();
        state.surface = Surface::Alert;
        let mut rt = Runtime::new(state, ui::app_view, (1440., 900.), Env::new(true, 1.));
        rt.frame(0.);
        let [left, top, width, height] = rect(&rt, "alert-day-panel");
        assert_eq!([top, width, height], [130., 340., 640.]);
        assert!((left + width / 2. - 1440. * 0.81).abs() < 1.);
        let [x, _, w, _] = rect(&rt, "orbit");
        assert!((x + w / 2. - 720.).abs() < 1.);
        assert!(rt.find("alert-overlap-next").is_none());
        assert!(rt.find("day-now").is_some());
        let other = 1 - rt.state.alert.selected;
        click(&mut rt, &format!("day-parallel-{other}"));
        assert_eq!(rt.state.alert.selected, other);
        assert!(rt.state.effects.is_empty());
        rt.update(|s, _| s.settings.show_event_titles = false);
        rt.frame(0.);
        for element in rt.elements() {
            if let Some(value) = element.text {
                assert!(
                    !rt.state.events.iter().any(|e| value.contains(&e.title)),
                    "private title in {}",
                    element.path
                );
            }
        }
        rt.update(|s, _| s.alert.reminders[1].event.start += Duration::days(1));
        rt.frame(0.);
        assert!(rt.find("alert-overlap-next").is_some());
    }

    #[test]
    fn shield_resize_keeps_controls_centered_and_identity_stable() {
        let mut rt = Runtime::new(
            crate::demo::timeline(),
            ui::app_view,
            (900., 720.),
            Env::new(true, 1.),
        );
        rt.frame(0.);
        let path = |rt: &Runtime<State>| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("alert-join") && !e.exiting)
                .unwrap()
                .path
        };
        let initial = path(&rt);
        for (width, height) in [
            (2560., 1440.),
            (1440., 900.),
            (1280., 800.),
            (1100., 900.),
            (1100., 720.),
            (900., 720.),
        ] {
            rt.set_viewport((width, height), 1.);
            rt.frame(1. / 60.);
            for key in [
                "orbit",
                "alert-countdown",
                "alert-title",
                "alert-dismiss-hold",
            ] {
                let [x, y, w, h] = rect(&rt, key);
                assert!(
                    (x + w / 2. - width / 2.).abs() < 1.,
                    "{key}: {x} + {w}/2 at {width}"
                );
                assert!(y >= 0. && y + h <= height + 0.1);
            }
            let join = rect(&rt, "alert-join");
            let snooze = rect(&rt, "alert-snooze");
            assert!((join[0] + snooze[0] + snooze[2] - width).abs() < 1.);
            if width >= 1100. {
                let [x, y, w, h] = rect(&rt, "alert-day-panel");
                assert!(x >= snooze[0] + snooze[2] + 12. && x + w <= width);
                assert!((y + h / 2. - height / 2.).abs() < 1.);
                let dial = rect(&rt, "orbit");
                assert!(dial[0] + dial[2] + 12. <= x);
                if width >= 1440. {
                    assert!((x + w / 2. - width * 0.81).abs() < 1.);
                    for (key, offset) in [
                        ("orbit", -396.25),
                        ("alert-title", 95.75),
                        ("alert-join", 211.25),
                        ("alert-dismiss-hold", 271.25),
                    ] {
                        assert!(
                            (rect(&rt, key)[1] - height / 2. - offset).abs() < 1.,
                            "{key} moved vertically"
                        );
                    }
                }
            } else {
                assert!(rt.find("alert-overlap-next").is_some());
            }
            assert_eq!(path(&rt), initial);
            assert_eq!(rt.state.alert.selected, 0);
        }
    }

    #[test]
    fn desktop_day_press_cannot_select_a_replaced_occurrence() {
        let mut rt = Runtime::new(two_due(), ui::app_view, (1440., 900.), Env::new(true, 1.));
        rt.frame(0.);
        let (x, y) = rt.find("day-parallel-1").unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            let id = &s.alert.reminders[1].event.id;
            s.events
                .iter_mut()
                .find(|e| &e.id == id)
                .unwrap()
                .title
                .push_str(" geändert");
            s.refresh();
        });
        rt.frame(1. / 60.);
        rt.pointer_up(x, y);
        rt.frame(1. / 60.);
        assert_eq!(rt.state.alert.selected, 0);
        assert_eq!(rt.state.alert.count(), 2);
        assert!(rt.state.effects.is_empty());
    }

    #[test]
    fn the_switcher_selects_among_simultaneous_meetings() {
        let mut rt = runtime(two_due());
        rt.frame(0.0);
        assert!(rt.find("alert-day-panel").is_none());
        let first = rect(&rt, "alert-overlap-prev");
        let second = rect(&rt, "alert-overlap-next");
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("1 von 2"))
        );
        let dial = rect(&rt, "orbit");
        assert!(
            (first[1] - second[1]).abs() < 0.5,
            "both meetings share one switcher row"
        );
        assert!(
            first[1] + first[3] <= dial[1],
            "the switcher sits above the dial"
        );

        let other = rt.state.alert.reminders[1].event.title.clone();
        click(&mut rt, "alert-overlap-next");
        assert_eq!(rt.state.alert.selected, 1);
        let shown = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("alert-title"))
            .and_then(|element| element.text);
        assert_eq!(shown.as_deref(), Some(other.as_str()));
    }

    /// Every control the alert must offer, complete inside the window: the checker rejects a
    /// control whose centre is clipped, and a control nobody can reach is not an action.
    fn assert_actions_inside_window(rt: &Runtime<State>) {
        let (width, height) = rt.viewport();
        for key in [
            "alert-overlap-prev",
            "alert-overlap-next",
            "alert-countdown",
            "alert-title",
            "alert-join",
            "alert-snooze",
            "alert-snooze-options",
            "alert-mute",
            "alert-dismiss-hold",
            "alert-compact",
            "alert-snooze-all",
        ] {
            let [x, y, w, h] = rect(rt, key);
            assert!(
                x >= 0.0 && y >= 0.0 && x + w <= width + 0.02 && y + h <= height + 0.02,
                "{key} leaves the {width}x{height} window: {x:.1},{y:.1} {w:.1}x{h:.1}"
            );
        }
    }

    #[test]
    fn every_alert_action_stays_inside_the_window() {
        let mut rt = runtime(two_due());
        rt.frame(0.0);
        assert_actions_inside_window(&rt);
    }

    #[test]
    fn a_room_and_a_stale_calendar_do_not_push_the_actions_out() {
        let mut state = two_due();
        for event in &mut state.events {
            if event.id.starts_with("standup") || event.id.starts_with("design-review") {
                event.room = Some("Room 4 · Third floor".to_string());
                event.from_cache = true;
            }
        }
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        let tree = rt.accessibility_json().to_string();
        assert!(tree.contains("Room 4 · Third floor"), "the room is shown");
        assert!(
            tree.contains("Kalenderdaten eventuell veraltet"),
            "the stale warning is shown"
        );
        assert_actions_inside_window(&rt);
    }

    #[test]
    fn the_alert_offers_the_compact_card() {
        let mut rt = runtime(two_due());
        rt.frame(0.0);
        assert!(rt.find("alert-compact").is_some());
        click(&mut rt, "alert-compact");
        assert_eq!(rt.state.last_action(), Some(&Action::ToggleCompact));
        assert!(rt.state.alert.compact, "the alert switched to the card");
        assert!(
            rt.state.alert.compact_until.is_some(),
            "the card states when it returns to the full layout"
        );
    }

    #[test]
    fn the_compact_control_waits_for_open_snooze_choices() {
        let mut rt = runtime(two_due());
        rt.frame(0.0);
        click(&mut rt, "alert-snooze-options");
        let control = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("alert-compact"))
            .expect("the compact control is on the alert");
        assert!(control.disabled, "open snooze choices keep the full layout");
        assert!(!shows_compact(&rt.state));
        assert!(rt.state.alert.compact_until.is_none());
    }

    #[test]
    fn the_compact_card_yields_to_every_decision() {
        let mut state = two_due();
        state.alert.compact = true;
        assert!(shows_compact(&state), "the user's own choice is shown");

        state.alert.show_snoozes = true;
        assert!(
            !shows_compact(&state),
            "open snooze choices stay full screen"
        );
        state.alert.show_snoozes = false;

        state.alert.confirming_dismiss = true;
        assert!(!shows_compact(&state), "a confirmation stays full screen");
        state.alert.confirming_dismiss = false;

        state.preview = crate::state::Preview::Alert;
        assert!(
            !shows_compact(&state),
            "a sample never stands in for an alert"
        );
        state.preview = crate::state::Preview::Off;

        state.alert = Default::default();
        state.alert.compact = true;
        assert!(!shows_compact(&state), "nothing due means no card");
    }

    #[test]
    fn compact_presentation_replaces_the_fullscreen_layout() {
        let mut full = two_due();
        let mut full_rt = runtime(full.clone());
        full_rt.frame(0.0);

        full.alert.compact = true;
        full.alert.compact_until = Some(full.now + Duration::seconds(90));
        let mut compact_rt = runtime(full);
        compact_rt.frame(0.0);

        let keys = |rt: &Runtime<State>| -> Vec<String> {
            rt.elements()
                .into_iter()
                .filter_map(|element| element.key)
                .collect()
        };
        assert_ne!(
            keys(&compact_rt),
            keys(&full_rt),
            "the card is a different layout, not the full screen with a new label"
        );
        assert!(
            compact_rt.presented("surface").is_some(),
            "the card renders its root"
        );
    }

    #[test]
    fn the_alert_dial_keeps_its_key_while_another_window_is_in_front() {
        // The alert is an overlay. While it is up, `state.surface` still names the window
        // underneath, so the dial must not borrow that window's keys.
        let mut state = two_due();
        state.surface = Surface::Agenda;
        let view = |s: &State, _cx: &mut Cx<State>| crate::alerts::fullscreen(s);
        let mut rt = Runtime::new(state, view, (900.0, 720.0), Env::new(true, 2.0));
        rt.frame(0.0);
        assert!(rt.find("alert-countdown").is_some());
        assert!(rt.find("agenda-countdown").is_none());
    }

    #[test]
    fn join_opens_the_selected_meeting() {
        let mut rt = runtime(two_due());
        rt.frame(0.0);
        let expected = rt
            .state
            .alert
            .selected_reminder()
            .and_then(|reminder| reminder.event.link())
            .map(|link| link.url.clone())
            .expect("the selected demo meeting has a link");
        click(&mut rt, "alert-join");
        assert_eq!(rt.state.last_action(), Some(&Action::Join));
        assert!(
            rt.state.effects.iter().any(|effect| matches!(
                effect,
                Effect::OpenMeeting { url: Some(url), .. } if url == &expected
            )),
            "join opens the selected meeting: {:?}",
            rt.state.effects
        );
    }

    #[test]
    fn a_snooze_choice_reaches_the_scheduler() {
        let mut rt = runtime(alert_state());
        rt.frame(0.0);
        click(&mut rt, "alert-snooze-options");
        assert!(rt.state.alert.show_snoozes);
        let seconds = rt.state.alert.reminders[0].snoozes[0].seconds;
        click(&mut rt, &format!("alert-snooze-{seconds}"));
        assert!(matches!(
            rt.state.last_action(),
            Some(Action::Snooze(Some(choice))) if choice.seconds == seconds
        ));
        assert!(!rt.state.alert.show_snoozes);
    }

    #[test]
    fn snooze_closes_at_the_danger_point() {
        let mut state = alert_state();
        let now = state.now;
        for event in &mut state.events {
            if event.id.starts_with("standup") || event.id.starts_with("design-review") {
                event.start = now + Duration::seconds(5);
                event.end = now + Duration::minutes(30);
            }
        }
        state.refresh();
        assert!(!state.alert.is_empty());
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("alert-snooze-unavailable").is_some());
        click(&mut rt, "alert-snooze");
        assert_eq!(
            rt.state.last_action(),
            None,
            "a disabled snooze must not dispatch"
        );
    }

    #[test]
    fn keyboard_dismiss_asks_before_stopping_any_occurrence() {
        for key in [rune::Key::Enter, rune::Key::Text(" ".into())] {
            let mut rt = runtime(two_due());
            rt.frame(0.);
            rt.update(|_, tx| tx.focus("alert-dismiss-hold", true));
            rt.frame(0.);
            rt.key(rune::KeyEvent {
                key,
                mods: Default::default(),
            });
            rt.frame(0.);
            assert!(rt.state.alert.confirming_dismiss);
            assert_eq!(rt.state.alert.count(), 2);
            assert!(rt.state.effects.is_empty());
            click(&mut rt, "dismissal-cancel");
            assert!(!rt.state.alert.confirming_dismiss);
            assert_eq!(rt.state.alert.count(), 2);
        }
    }

    #[test]
    fn a_full_hold_cannot_follow_a_replaced_occurrence() {
        let mut rt = runtime(two_due());
        rt.frame(0.);
        let (x, y) = rt.find("alert-dismiss-hold").unwrap();
        rt.pointer_down(x, y);
        rt.frame(0.1);
        rt.update(|s, _| {
            let id = s.alert.reminders[0].event.id.clone();
            s.events
                .iter_mut()
                .find(|e| e.id == id)
                .unwrap()
                .title
                .push_str(" geändert");
            s.refresh();
        });
        for _ in 0..195 {
            rt.frame(1. / 60.);
        }
        rt.pointer_up(x, y);
        rt.frame(0.);
        assert!(!rt.state.alert.confirming_dismiss);
        assert_eq!(rt.state.alert.count(), 2);
        assert!(rt.state.effects.is_empty());
    }

    #[test]
    fn dismissing_one_overlap_preserves_the_other() {
        let mut rt = runtime(two_due());
        rt.frame(0.0);
        let dismissed = rt.state.alert.reminders[0].event.id.clone();
        let survivor = rt.state.alert.reminders[1].event.id.clone();

        invoke_dismiss(&mut rt);
        assert!(rt.state.alert.confirming_dismiss);
        click(&mut rt, "dismissal-confirm");

        assert!(!rt.state.alert.confirming_dismiss);
        assert_eq!(
            rt.state.alert.reminders.len(),
            1,
            "the other meeting keeps its alert"
        );
        assert_eq!(rt.state.alert.reminders[0].event.id, survivor);
        assert_ne!(dismissed, survivor);
        assert!(rt.find("alert-title").is_some());
    }

    #[test]
    fn a_hold_dismisses_without_waiting_for_the_sheet() {
        for selected in 0..2 {
            let mut state = two_due();
            state.dispatch(Action::SelectAlert(selected));
            let sibling = state.alert.reminders[1 - selected].event.id.clone();
            let mut rt = runtime(state);
            rt.frame(0.0);
            hold(&mut rt, "alert-dismiss-hold", 3.2);
            assert_eq!(rt.state.last_action(), Some(&Action::ConfirmDismiss));
            assert!(!rt.state.alert.confirming_dismiss);
            assert_eq!(rt.state.derived.due, vec![sibling]);
        }
    }

    #[test]
    fn overlap_selection_switches_the_meeting_under_the_controls() {
        let mut rt = runtime(two_due());
        rt.frame(0.0);
        let second = rt.state.alert.reminders[1].event.id.clone();
        let expected = rt.state.alert.reminders[1]
            .event
            .link()
            .map(|link| link.url.clone())
            .expect("the second demo meeting has a link");
        click(&mut rt, "alert-overlap-next");
        assert_eq!(rt.state.alert.selected, 1);
        assert_eq!(
            rt.state.alert.selected_reminder().map(|r| &r.event.id),
            Some(&second)
        );
        click(&mut rt, "alert-join");
        assert!(rt.state.effects.iter().any(|effect| matches!(
            effect,
            Effect::OpenMeeting { url: Some(url), .. } if url == &expected
        )));
    }

    #[test]
    fn stay_here_survives_material_edits_and_cannot_be_rearmed_from_the_agenda() {
        for selected in 0..2 {
            let mut s = two_due();
            s.dispatch(Action::SelectAlert(selected));
            let muted = s.alert.reminders[selected].event.id.clone();
            let other = s.alert.reminders[1 - selected].event.id.clone();
            let mut rt = runtime(s);
            rt.frame(0.0);
            crate::testkit::press_role(&mut rt, "button", "Hier bleiben");
            let s = &mut rt.state;
            assert!(s.effects.contains(&Effect::Mute {
                event_id: muted.clone()
            }));
            assert!(s.effects.contains(&Effect::SaveReminders));
            assert_eq!(s.derived.due, vec![other.clone()]);
            let event = s.events.iter_mut().find(|e| e.id == muted).unwrap();
            event.title.push_str(" (updated)");
            event.start += Duration::seconds(5);
            s.refresh();
            assert_eq!(
                s.derived.due,
                vec![other.clone()],
                "mute outlives material changes"
            );
            assert!(!s.can_alert_again(s.event(&muted).unwrap()));
            assert!(s.dispatch(Action::AlertAgain(muted)).is_empty());
            assert_eq!(s.derived.due, vec![other]);
        }
    }

    #[test]
    fn shield_press_cannot_follow_a_changed_selection() {
        for key in [
            "alert-join",
            "alert-snooze",
            "alert-mute",
            "alert-dismiss-hold",
            "alert-snooze-all",
        ] {
            let mut rt = runtime(two_due());
            rt.frame(0.);
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.update(|s, _| {
                s.dispatch(Action::SelectAlert(1));
            });
            rt.frame(1. / 60.);
            rt.pointer_up(x, y);
            rt.frame(1. / 60.);
            assert_eq!(
                rt.state.last_action(),
                Some(&Action::SelectAlert(1)),
                "{key} followed the new target"
            );
            assert_eq!(rt.state.alert.count(), 2);
        }
    }

    #[test]
    fn fallback_press_cannot_follow_a_replacement_at_the_same_index() {
        for key in [
            "fallback-open-again-0",
            "fallback-dismiss-0",
            "fallback-close-0",
        ] {
            let mut state = two_due();
            state.surface = Surface::Fallback;
            state.show_fallback(FallbackState {
                event_id: Some(state.alert.reminders[0].event.id.clone()),
                ..Default::default()
            });
            let mut rt = runtime(state);
            rt.frame(0.);
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.update(|s, _| {
                s.fallbacks.clear();
                s.show_fallback(FallbackState {
                    event_id: Some(s.alert.reminders[1].event.id.clone()),
                    ..Default::default()
                });
                s.effects.clear();
            });
            rt.frame(1. / 60.);
            rt.pointer_up(x, y);
            rt.frame(1. / 60.);
            assert_eq!(rt.state.fallbacks.len(), 1, "{key} closed the replacement");
            assert!(
                rt.state.effects.is_empty(),
                "{key} acted on the replacement"
            );
        }
    }

    #[test]
    fn private_reminder_press_cannot_open_a_replacement() {
        let mut state = two_due();
        state.surface = Surface::Fallback;
        state.notification.alternate = Some(state.derived.due[0].clone());
        let mut rt = runtime(state);
        rt.frame(0.);
        let (x, y) = rt.find("show-reminder").unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| s.notification.alternate = Some(s.derived.due[1].clone()));
        rt.frame(1. / 60.);
        rt.pointer_up(x, y);
        rt.frame(1. / 60.);
        assert!(rt.state.notification.request.is_none());
    }

    #[test]
    fn a_private_reminder_opens_only_on_explicit_request() {
        let mut state = alert_state();
        let id = state.derived.due[0].clone();
        state.notification.alternate = Some(id.clone());
        state.surface = Surface::Fallback;
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("show-reminder").is_some());
        click(&mut rt, "show-reminder");
        assert_eq!(
            rt.state.notification.request,
            Some(format!("{}{id}", crate::shell::NOTIFICATION_PREFIX))
        );
        assert_eq!(rt.state.alert.count(), 2);
    }

    #[test]
    fn fallback_strips_close_independently() {
        let mut state = alert_state();
        state.show_fallback(FallbackState {
            event_id: Some("standup-2026-09-14".to_string()),
            opened_in: "Chrome · Work".to_string(),
            warning: None,
            error: None,
        });
        state.show_fallback(FallbackState {
            event_id: Some("design-review-2026-09-14".to_string()),
            opened_in: "Safari".to_string(),
            warning: None,
            error: None,
        });
        state.surface = Surface::Fallback;
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("fallback-count").is_some());

        // Index 0 is the oldest join; close the newest (index 1) to reveal it.
        click(&mut rt, "fallback-close-1");
        assert_eq!(rt.state.fallbacks.len(), 1);
        assert_eq!(
            rt.state.fallbacks[0].state.opened_in, "Chrome · Work",
            "the older strip is revealed, not lost"
        );
        assert_eq!(rt.state.alert.reminders.len(), 2, "no alert is dismissed");
        assert_eq!(rt.state.surface, Surface::Fallback);
        assert_eq!(
            rt.state.fallbacks.len(),
            1,
            "the revealed strip stays mounted"
        );
        assert!(rt.find("fallback-headline-0").is_some());
    }

    #[test]
    fn dismissing_a_strip_dismisses_only_its_meeting() {
        let mut state = alert_state();
        state.show_fallback(FallbackState {
            event_id: Some("standup-2026-09-14".to_string()),
            opened_in: "Chrome · Work".to_string(),
            warning: None,
            error: None,
        });
        state.surface = Surface::Fallback;
        let mut rt = runtime(state);
        rt.frame(0.0);
        click(&mut rt, "fallback-dismiss-0");
        assert!(rt.state.fallbacks.is_empty());
        assert_eq!(
            rt.state.alert.reminders.len(),
            1,
            "only the joined meeting is dismissed"
        );
        // Gap (state.rs): `close_fallback_surface` moves to Agenda whenever the last strip
        // closes, even while a reminder is still due, so the surface is Agenda here. The
        // meeting itself is preserved, which is what this module guarantees.
        assert!(rt.state.alert.reminders[0].event.end > rt.state.now);
    }

    #[test]
    fn reopening_a_strip_restarts_only_its_timer() {
        let mut state = alert_state();
        state.show_fallback(FallbackState {
            event_id: Some("standup-2026-09-14".to_string()),
            opened_in: "Chrome · Work".to_string(),
            warning: None,
            error: None,
        });
        state.show_fallback(FallbackState {
            event_id: None,
            opened_in: "Safari".to_string(),
            warning: None,
            error: None,
        });
        state.surface = Surface::Fallback;
        let later = state.now + Duration::seconds(6);
        state.advance(later);
        let before = state.fallbacks[1].seconds_left(later);
        assert!(before <= 5);

        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("fallback-timer-0").is_some());
        click(&mut rt, "fallback-open-again-1");
        assert_eq!(rt.state.fallbacks[1].seconds_left(rt.state.now), 10);
        assert!(
            rt.state.fallbacks[0].seconds_left(rt.state.now) < 10,
            "the older strip keeps its own timer"
        );
    }

    #[test]
    fn a_failed_join_stays_visible() {
        let mut state = alert_state();
        state.show_fallback(FallbackState {
            event_id: Some("standup-2026-09-14".to_string()),
            opened_in: "Chrome · Work".to_string(),
            warning: None,
            error: Some("The meeting link is not a web address.".to_string()),
        });
        state.surface = Surface::Fallback;
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.presented("fallback-headline-0").is_some());
        assert!(rt.presented("fallback-detail-0").is_some());
        let tree = rt.accessibility_json().to_string();
        assert!(
            tree.contains("Meeting konnte nicht geöffnet werden"),
            "a non-urgent failure is announced, not hidden"
        );
    }

    #[test]
    fn an_urgent_profile_fallback_keeps_its_warning_visible() {
        let mut state = alert_state();
        state.show_fallback(FallbackState {
            event_id: Some("standup-2026-09-14".to_string()),
            opened_in: "Google Chrome".to_string(),
            warning: Some("Couldn't open profile-work; opened Google Chrome default.".to_string()),
            error: None,
        });
        state.surface = Surface::Fallback;
        let mut rt = runtime(state);
        rt.frame(0.0);
        let tree = rt.accessibility_json().to_string();
        assert!(tree.contains("Geöffnet in Google Chrome"));
        assert!(tree.contains("opened Google Chrome default"));
    }

    #[test]
    fn preview_controls_cannot_change_anything() {
        let mut state = alert_state();
        state.preview = crate::state::Preview::Alert;
        state.alert = Default::default();
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("preview-banner").is_some());
        assert!(rt.find("preview-close").is_some());

        let before_events = rt.state.events.clone();
        let before_fallbacks = rt.state.fallbacks.len();
        for key in ["preview-join", "preview-snooze", "preview-dismiss"] {
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            for _ in 0..2 {
                rt.frame(1.0 / 60.0);
            }
        }
        assert!(rt.state.effects.is_empty(), "no effect escapes a preview");
        assert_eq!(rt.state.last_action(), None);
        assert_eq!(rt.state.events, before_events);
        assert_eq!(rt.state.fallbacks.len(), before_fallbacks);
        assert!(rt.state.alert.is_empty());
    }

    /// The alert's worst case in its own window, as `--scene alert-stress` builds it: two
    /// meetings at once, a 70-character title, a room, cached (stale) calendar data and the
    /// snooze choices open. Every later change to the alert's density is measured against this.
    fn stressed() -> State {
        const LONG_TITLE: &str =
            "Quarterly cross-functional roadmap review with the platform team, sync";
        assert_eq!(
            LONG_TITLE.chars().count(),
            70,
            "the stress title keeps its length"
        );

        let mut state = alert_state();
        for event in &mut state.events {
            if event.id.starts_with("standup") || event.id.starts_with("design-review") {
                event.room = Some("Room 4 · Third floor".to_string());
                event.from_cache = true;
            }
        }
        if let Some(event) = state
            .events
            .iter_mut()
            .find(|event| event.id.starts_with("standup"))
        {
            event.title = LONG_TITLE.to_string();
        }
        state.refresh();
        // The engine owns the alert's order; select the long-titled meeting wherever it landed.
        if let Some(index) = state
            .alert
            .reminders
            .iter()
            .position(|reminder| reminder.event.title == LONG_TITLE)
        {
            state.alert.selected = index;
        }
        state.alert.show_snoozes = true;
        state
    }

    #[test]
    fn two_meetings_a_long_title_a_room_and_stale_data_still_fit_the_alert_window() {
        let mut rt = runtime(stressed());
        rt.frame(0.0);

        let title = rt
            .state
            .alert
            .selected_reminder()
            .unwrap()
            .event
            .title
            .clone();
        assert_eq!(title.chars().count(), 70);
        let shown = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("alert-title"))
            .and_then(|element| element.text);
        assert_eq!(
            shown.as_deref(),
            Some(title.as_str()),
            "the whole title is painted, not a truncated one"
        );

        // Every control, including the open snooze choices, is inside the 900 x 720 window on the
        // first frame: no scrolling, nothing cut off above or below.
        assert_actions_inside_window(&rt);
        for choice in rt.state.alert.selected_reminder().unwrap().snoozes.clone() {
            let key = format!("alert-snooze-{}", choice.seconds);
            let [x, y, w, h] = rect(&rt, &key);
            let (width, height) = rt.viewport();
            assert!(
                x >= 0.0 && y >= 0.0 && x + w <= width + 0.02 && y + h <= height + 0.02,
                "{key} leaves the {width}x{height} window: {x:.1},{y:.1} {w:.1}x{h:.1}"
            );
        }
        let tree = rt.accessibility_json().to_string();
        assert!(tree.contains("Room 4 · Third floor"), "the room is shown");
        assert!(
            tree.contains("Kalenderdaten eventuell veraltet"),
            "the stale warning is shown"
        );
    }

    /// The controls keep their meaning on the stressed alert: each one is reachable and does what
    /// its label says. A fresh alert per control keeps one action from removing another's target.
    #[test]
    fn every_control_on_the_stressed_alert_still_acts() {
        // The meetings switch without losing the other meeting.
        let mut rt = runtime(stressed());
        rt.frame(0.0);
        let other = (rt.state.alert.selected + 1) % rt.state.alert.count();
        let other_title = rt.state.alert.reminders[other].event.title.clone();
        click(&mut rt, "alert-overlap-next");
        assert_eq!(rt.state.alert.selected, other);
        assert_eq!(
            rt.state
                .alert
                .selected_reminder()
                .map(|r| r.event.title.clone()),
            Some(other_title)
        );

        // An open snooze choice reaches the scheduler.
        let mut rt = runtime(stressed());
        rt.frame(0.0);
        let seconds = rt.state.alert.selected_reminder().unwrap().snoozes[0].seconds;
        click(&mut rt, &format!("alert-snooze-{}", seconds));
        assert!(matches!(
            rt.state.last_action(),
            Some(Action::Snooze(Some(choice))) if choice.seconds == seconds
        ));

        // Join opens the selected meeting.
        let mut rt = runtime(stressed());
        rt.frame(0.0);
        let expected = rt
            .state
            .alert
            .selected_reminder()
            .and_then(|reminder| reminder.event.link())
            .map(|link| link.url.clone())
            .expect("the selected meeting has a link");
        click(&mut rt, "alert-join");
        assert_eq!(rt.state.last_action(), Some(&Action::Join));
        assert!(rt.state.effects.iter().any(|effect| matches!(
            effect,
            Effect::OpenMeeting { url: Some(url), .. } if url == &expected
        )));

        // "Stay here" mutes only this occurrence.
        let mut rt = runtime(stressed());
        rt.frame(0.0);
        let muted = rt.state.alert.selected_reminder().unwrap().event.id.clone();
        click(&mut rt, "alert-mute");
        assert!(rt.state.effects.contains(&Effect::Mute {
            event_id: muted.clone()
        }));
        assert!(rt.state.effects.contains(&Effect::SaveReminders));

        // "Snooze all visible" reaches the scheduler for every meeting that can safely return.
        let mut rt = runtime(stressed());
        rt.frame(0.0);
        click(&mut rt, "alert-snooze-all");
        assert_eq!(rt.state.last_action(), Some(&Action::SnoozeAll));

        // Assistive activation still asks first, including on the dense layout.
        let mut rt = runtime(stressed());
        rt.frame(0.0);
        invoke_dismiss(&mut rt);
        assert!(rt.state.alert.confirming_dismiss);
        click(&mut rt, "dismissal-cancel");
        assert!(!rt.state.alert.confirming_dismiss);
        assert_eq!(
            rt.state.alert.count(),
            2,
            "cancelling leaves both meetings alerting"
        );
        invoke_dismiss(&mut rt);
        click(&mut rt, "dismissal-confirm");
        assert_eq!(rt.state.alert.count(), 1, "one meeting is dismissed");

        // Compact still switches the alert to its card. It waits for the snooze choices, so the
        // disclosure is closed first, which is also the proof that the disclosure still works.
        let mut rt = runtime(stressed());
        rt.frame(0.0);
        click(&mut rt, "alert-snooze-options");
        assert!(!rt.state.alert.show_snoozes);
        click(&mut rt, "alert-compact");
        assert_eq!(rt.state.last_action(), Some(&Action::ToggleCompact));
        assert!(rt.state.alert.compact);
    }

    /// The same defect class for anything taller than the alert: content that outgrows the window
    /// scrolls into reach instead of being clipped on both edges. Before the viewport's content
    /// was given a minimum height, this control could not be reached at all.
    #[test]
    fn an_alert_taller_than_its_window_scrolls_its_controls_into_reach() {
        let mut state = stressed();
        let selected = state.alert.selected_reminder().unwrap().event.id.clone();
        let long = "Quarterly cross-functional roadmap review with the platform team, sync \
                    and a second sentence that no calendar would ever write in full";
        // Through the event store, as a real edit would arrive: editing the reminder alone makes
        // the reducer treat the meeting as replaced and cancels the confirmation.
        if let Some(event) = state.events.iter_mut().find(|event| event.id == selected) {
            event.title = long.to_string();
        }
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        let (_, height) = rt.viewport();
        let title = rect(&rt, "alert-title");
        let last = rect(&rt, "alert-snooze-all");
        assert!(
            title[1] < 0.0 || last[1] + last[3] > height || title[1] + title[3] > height,
            "the fixture must overflow the window or it proves nothing"
        );

        // The dismissal sheet is also reachable below the fold, and it still asks first.
        crate::testkit::reveal(&mut rt, "alert-dismiss-hold");
        let [x, y, w, h] = rect(&rt, "alert-dismiss-hold");
        assert!(
            x >= 0.0 && y >= 0.0 && x + w <= 900.02 && y + h <= height + 0.02,
            "the dismiss control is scrolled fully into the window: {x:.1},{y:.1} {w:.1}x{h:.1}"
        );
        invoke_dismiss(&mut rt);
        assert!(rt.state.alert.confirming_dismiss);
        click(&mut rt, "dismissal-cancel");
        assert_eq!(
            rt.state.alert.count(),
            2,
            "cancelling leaves both meetings alerting"
        );

        // A control revealed from below the fold acts through the same reducer. Snoozing every
        // meeting ends the alert, which is what the dispatcher asks for.
        crate::testkit::reveal(&mut rt, "alert-snooze-all");
        let [x, y, w, h] = rect(&rt, "alert-snooze-all");
        assert!(
            x >= 0.0 && y >= 0.0 && x + w <= 900.02 && y + h <= height + 0.02,
            "the control is scrolled fully into the window: {x:.1},{y:.1} {w:.1}x{h:.1}"
        );
        rt.click("alert-snooze-all");
        rt.frame(crate::testkit::FRAME);
        assert_eq!(rt.state.last_action(), Some(&Action::SnoozeAll));
    }

    /// A preview is the same layout and obeys the same rule at a window smaller than its content.
    #[test]
    fn a_preview_taller_than_its_window_scrolls_its_own_controls_into_reach() {
        let mut state = alert_state();
        state.preview = crate::state::Preview::Alert;
        state.alert = Default::default();
        let view = |s: &State, _cx: &mut Cx<State>| crate::alerts::preview(&Preview::sample(s));
        let mut rt = Runtime::new(state, view, (900.0, 480.0), Env::new(true, 2.0));
        rt.frame(0.0);
        assert!(
            rect(&rt, "preview-close")[1] >= 480.0,
            "the fixture overflows"
        );
        click(&mut rt, "preview-close");
        assert_eq!(rt.state.last_action(), Some(&Action::ClosePreview));
    }

    #[test]
    fn a_preview_never_hides_a_live_alert() {
        let mut state = two_due();
        state.preview = crate::state::Preview::Alert;
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("alert-join").is_some(), "the live alert wins");
        assert!(rt.find("preview-banner").is_none());
    }
}
