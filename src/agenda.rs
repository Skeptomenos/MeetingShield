//! Menu bar popover: next meeting, agenda, month, bottom bar.
//!
//! The shell owns the clock, windows and effects. The selected date is local to the agenda;
//! meeting actions go through [`Action`] and the engine.
//!
//! The month and day list use the same filtered events. A simultaneous meeting can replace the
//! highlighted occurrence only while it remains in that list and shares the next start time.

use chrono::NaiveDate;
use rune::tok::{motion, type_};
use rune::{Color, El, Icon, ScrollSpec, TextStyle, col, el, icon, row, text};
use std::hash::{DefaultHasher, Hash, Hasher};

use crate::state::{Action, Event, HealthAction, HealthLevel, State, VisibilityKind};
use crate::ui;

mod calendar;
mod coverage;
mod status;
use coverage::Coverage;
/// The agenda's German copy for producer warnings, for other surfaces that show the same text.
///
/// The status panel reads this name too, so one table serves every surface and Settings never
/// keeps a second one.
pub(crate) use status::{failed_accounts, german as german_status, settings_remedy};
pub const PREFERRED_WIDTH: f32 = crate::state::size::AGENDA.0;

/// Exact port of `MenuContentView.preferredHeight(eventCount:...)`.
///
/// The Rune surface uses the fixed [`crate::state::size::AGENDA`] height and scrolls instead;
/// the formula stays here as the parity reference and is asserted in the tests.
pub fn preferred_height(
    event_count: usize,
    persistence_warning: bool,
    notification_warning: bool,
    shows_month: bool,
    shows_health: bool,
) -> f32 {
    232.0
        + (event_count.min(5) as f32) * 46.0
        + if persistence_warning { 35.0 } else { 0.0 }
        + if notification_warning { 55.0 } else { 0.0 }
        + if shows_month { 245.0 } else { 0.0 }
        + if shows_health { 92.0 } else { 0.0 }
}

// ---------------------------------------------------------------------------------------------
// Icons (SF Symbol stand-ins drawn as SVG, so the port needs no icon font).
// ---------------------------------------------------------------------------------------------

const SHIELD_CHECK: Icon = Icon {
    name: "shield-check",
    view: 24.0,
    body: r#"<path d="M12 3 19 6v5c0 4.2-2.9 7.9-7 9-4.1-1.1-7-4.8-7-9V6l7-3Z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/><path d="m8.8 11.8 2.2 2.2 4.2-4.4" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
const SHIELD_WARNING: Icon = Icon {
    name: "shield-warning",
    view: 24.0,
    body: r#"<path d="M12 3 19 6v5c0 4.2-2.9 7.9-7 9-4.1-1.1-7-4.8-7-9V6l7-3Z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/><path d="M12 8.2v4.2" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><circle cx="12" cy="15.4" r="0.9" fill="currentColor"/>"#,
};
const SHIELD_OFF: Icon = Icon {
    name: "shield-off",
    view: 24.0,
    body: r#"<path d="M12 3 19 6v5c0 4.2-2.9 7.9-7 9-4.1-1.1-7-4.8-7-9V6l7-3Z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/><path d="m8.6 9.4 6.8 6.8M15.4 9.4l-6.8 6.8" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>"#,
};
const REFRESH: Icon = Icon {
    name: "agenda-refresh",
    view: 24.0,
    body: r#"<path d="M20 10a8.5 8.5 0 1 0 0 5M20 4v6h-6" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
const CHEVRON_RIGHT: Icon = Icon {
    name: "chevron-right",
    view: 24.0,
    body: r#"<path d="m10 7 5 5-5 5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
const OPEN_MEETING: Icon = Icon {
    name: "agenda-open-meeting",
    view: 24.0,
    body: r#"<path d="M5 19 19 5M6 5h13v13" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
const CHEVRON_LEFT: Icon = Icon {
    name: "chevron-left",
    view: 24.0,
    body: r#"<path d="m14 7-5 5 5 5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
const PLUS: Icon = Icon {
    name: "plus",
    view: 24.0,
    body: r#"<path d="M12 5v14M5 12h14" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};
const GEAR: Icon = Icon {
    name: "gear",
    view: 24.0,
    body: r#"<path d="M12 15.4a3.4 3.4 0 1 0 0-6.8 3.4 3.4 0 0 0 0 6.8Z" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M19.3 13.5a7.6 7.6 0 0 0 0-3l2-1.4-2-3.5-2.3 1a7.7 7.7 0 0 0-2.6-1.5L14.1 2.5H9.9L9.6 5.1a7.7 7.7 0 0 0-2.6 1.5l-2.3-1-2 3.5 2 1.4a7.6 7.6 0 0 0 0 3l-2 1.4 2 3.5 2.3-1a7.7 7.7 0 0 0 2.6 1.5l.3 2.6h4.2l.3-2.6a7.7 7.7 0 0 0 2.6-1.5l2.3 1 2-3.5-2-1.4Z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/>"#,
};
const PRESENTATION: Icon = Icon {
    name: "presentation",
    view: 24.0,
    body: r#"<path d="M3 4h18v13H3zM12 17v4m-5 0h10" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

fn icon_button(
    key: &str,
    def: &'static Icon,
    size: f32,
    label: &str,
    color: Color,
    action: Action,
) -> El {
    el().key(key.to_string())
        .role("button")
        .label(label.to_string())
        .help(label.to_string())
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .size(22.0, 22.0)
        .center()
        .radius(5.0)
        .motion(motion::SNAPPY)
        .on_press(ui::on(action))
        .child(icon(def, size).color(color))
}

// ---------------------------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------------------------

/// The popover.
pub fn view(state: &State) -> El {
    let t = ui::theme(state);

    let day = state.agenda_day.unwrap_or(state.month.today);
    let coverage = Coverage::new(state);
    let events = state.agenda();
    // The month stays put: only what belongs to the chosen day scrolls below it.
    let header = col()
        .key("agenda-header")
        .w_full()
        .gap(6.)
        .px(12.)
        .pt(8.)
        .child(calendar::month(state, day, &events, &coverage))
        .child(ui::divider(&t));
    let mut body = col().w_full().gap(6.).px(12.).pt(6.).pb(8.);
    if state.health_expanded && status::raised(state) {
        body = body.child(status::details(state));
    }
    body = body.child(agenda_section(state, day, events, &coverage));

    col()
        .key("agenda")
        .w_full()
        .h_full()
        .fill(t.bg)
        .child(header)
        .child(
            col()
                .key("agenda-scroll")
                .w_full()
                .min_h(0.0)
                .grow(1.0)
                .scroll(ScrollSpec::default())
                .child(body),
        )
        .child(bottom_bar(state))
}

/// The panel opens above the meetings, so both of its controls return to the top.
fn toggle_panel(state: &mut State, tx: &mut rune::Tx) {
    state.dispatch(Action::ToggleHealth);
    tx.scroll_to_instant("agenda-scroll", 0., 0.);
}

fn health_toggle(state: &State) -> El {
    let t = ui::theme(state);
    let def = match state.health.level {
        HealthLevel::Healthy => &SHIELD_CHECK,
        HealthLevel::Partial => &SHIELD_WARNING,
        HealthLevel::Unavailable => &SHIELD_OFF,
    };
    let mark = el().key("health-toggle").size(32., 32.).center();
    // Without a problem there is nothing to open: the shield only says that all is well.
    if !status::raised(state) {
        return mark
            .role("img")
            .label("Schutz aktiv")
            .help("Schutz aktiv")
            .child(icon(def, 17.0).color(t.text2));
    }
    mark.role("button")
        .label("Schutzdetails")
        .help("Schutzdetails")
        .expanded(state.health_expanded)
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .radius(5.0)
        .motion(motion::SNAPPY)
        .on_press(toggle_panel)
        .child(icon(def, 17.0).color(if state.health_expanded {
            t.accent
        } else {
            t.text2
        }))
}

/// The meetings that start at the same instant as the one the hero shows, in agenda order.
///
/// Simultaneous meetings are a normal day, not an overlap error: the engine keeps both and the
/// highlight shows one. The group is derived, so it can never disagree with the agenda below it.
fn simultaneous<'a>(state: &'a State, next: &Event) -> Vec<&'a Event> {
    state
        .agenda()
        .into_iter()
        .filter(|event| event.start == next.start)
        .collect()
}

/// The meeting the hero shows: the person's choice while it still starts with the engine's next
/// meeting, otherwise the engine's next meeting.
///
/// A choice from an earlier start (or a meeting that moved) is ignored rather than carried over,
/// so a stale id can never put the wrong meeting under the countdown.
fn hero_event<'a>(state: &'a State, next: &'a Event) -> &'a Event {
    state
        .next_focus
        .as_deref()
        .and_then(|id| {
            simultaneous(state, next)
                .into_iter()
                .find(|event| event.id == id)
        })
        .unwrap_or(next)
}

fn source(state: &State, event: &Event) -> String {
    let account = state
        .account(&event.account_id)
        .map(crate::state::Account::display_identity)
        .unwrap_or_else(|| "Konto unbekannt".into());
    let calendar = state
        .event_calendar(event)
        .map(|c| state.calendar_display_name(c))
        .unwrap_or_else(|| "Kalender unbekannt".into());
    format!("{account} · {calendar}")
}

fn eta(state: &State, event: &Event) -> String {
    let remaining = ui::countdown(event.start, state.now);
    if event.start > state.now {
        format!("in {remaining}")
    } else {
        remaining
    }
}

fn calendar_color(state: &State, event: &Event) -> Color {
    let t = ui::theme(state);
    state
        .event_calendar(event)
        .and_then(|c| c.color.as_deref())
        .and_then(rune::hex)
        .unwrap_or_else(|| {
            let mut hash = DefaultHasher::new();
            (&event.account_id, &event.calendar_id).hash(&mut hash);
            [t.accent, t.success, t.text2][(hash.finish() % 3) as usize]
        })
}

fn info_button(state: &State, event: &Event, hero: bool) -> El {
    let id = event.id.clone();
    let t = ui::theme(state);
    let mut hint = source(state, event);
    if let Some(link) = event.link() {
        hint.push_str(" · ");
        hint.push_str(link.kind.label());
    }
    el().key(if hero {
        "next-info".into()
    } else {
        format!("agenda-info-{id}")
    })
    .role("button")
    .label(format!("Details zu {}", event.title))
    .help(hint)
    .expanded(state.agenda_details.as_ref() == Some(&id))
    .focusable(true)
    .tab_always(true)
    .press_on_return()
    .size(24., 28.)
    .center()
    .shrink_by(0.)
    .radius(6.)
    .focus_ring(2., 1., t.text)
    .on_press(move |s: &mut State, tx: &mut rune::Tx| {
        s.agenda_details = (s.agenda_details.as_ref() != Some(&id)).then(|| id.clone());
        if s.agenda_details.is_some() {
            tx.scroll_into_view("agenda-details");
        }
    })
    .child(
        el().size(9., 9.)
            .radius(4.5)
            .fill(calendar_color(state, event)),
    )
}

fn with_details(section: El, state: &State, event: &Event, hero: bool) -> El {
    if state.agenda_details.as_ref() != Some(&event.id) {
        return section;
    }
    let t = ui::theme(state);
    let mut details = col().key("agenda-details").w_full().px(6.).gap(2.).child(
        text(source(state, event))
            .key(if hero {
                "next-source".into()
            } else {
                format!("agenda-source-{}", event.id)
            })
            .font(type_::LABEL)
            .color(t.text2)
            .wrap(),
    );
    if let Some(link) = event.link() {
        details = details.child(text(link.kind.label()).font(type_::LABEL).color(t.text2));
    }
    section.child(details)
}

fn next_section(state: &State, event: &Event) -> El {
    let t = ui::theme(state);
    let group = simultaneous(state, event);
    let mut section = col().key("next-hero").w_full().gap(3.0);
    if group.len() > 1 {
        section = section.child(switcher(state, &group, event));
    }
    let mut time = if event.all_day {
        "Ganztägig".to_string()
    } else {
        format!(
            "{}–{}",
            ui::clock_time(event.start),
            ui::clock_time(event.end)
        )
    };
    time.push_str(" · ");
    time.push_str(&eta(state, event));
    let info = col()
        .min_w(0.0)
        .grow(1.0)
        .gap(2.0)
        .child(
            text(&event.title)
                .font(TextStyle::new(16.0, 600.0))
                .color(t.text)
                .truncate()
                .key("next-title"),
        )
        .child(
            text(time)
                .font(TextStyle::new(12.0, 400.0))
                .color(t.text2)
                .truncate()
                .key("next-detail"),
        );
    let mut hero = row()
        .w_full()
        .items_center()
        .gap(4.)
        .py(3.)
        .child(info_button(state, event, true))
        .child(info);
    if event.has_link() {
        hero = hero.child(
            ui::button(
                &t,
                "next-join",
                "Beitreten",
                ui::ButtonKind::Primary,
                Action::OpenEvent(event.id.clone()),
            )
            .size(82.0, 32.0)
            .focus_ring(2.0, 3.0, t.text)
            .shrink_by(0.0),
        );
    }
    section = with_details(section.child(hero), state, event, true);
    if state.can_alert_again(event) {
        section = section.child(alert_again(&t, event));
    }
    section
}

/// The chip row that chooses one of the meetings starting together.
///
/// Each chip is a radio in the row's group; the title is the accessible name.
fn switcher(state: &State, group: &[&Event], selected: &Event) -> El {
    let t = ui::theme(state);
    let mut chips = row()
        .key("next-switch")
        .role("group")
        .label("Gleichzeitige Termine")
        .w_full()
        .gap(6.0);
    for (index, event) in group.iter().enumerate() {
        let tint = calendar_color(state, event);
        let on = event.id == selected.id;
        chips = chips.child(
            el().key(format!("next-switch-{index}"))
                .role("radio")
                .label(&event.title)
                .checked(on)
                .focusable(true)
                .h(26.0)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .px(8.0)
                .radius(8.0)
                .center()
                .focus_ring(2.0, 1.0, t.text)
                .motion(motion::SNAPPY)
                .on_press(ui::on(Action::SelectNext(event.id.clone())))
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .items_center()
                        .gap(6.0)
                        .child(el().size(8.0, 8.0).radius(4.0).fill(tint).shrink_by(0.0))
                        .child(
                            text(&event.title)
                                .font(TextStyle::new(12.0, if on { 650.0 } else { 500.0 }))
                                .color(if on { t.accent } else { t.text2 })
                                .max_lines(1)
                                .truncate()
                                .grow(1.0)
                                .min_w(0.0),
                        ),
                ),
        );
    }
    chips
}

// Rune resolves the release against the current handler at the pressed key path. Keep
// the public control keys stable, but replace their common parent when the displayed
// targets change. Never embed titles or meeting links in the element tree's keys.
fn action_scope(day: NaiveDate, events: &[&Event], hero: Option<&Event>) -> String {
    let mut scope = DefaultHasher::new();
    day.hash(&mut scope);
    hero.map(|e| &e.id).hash(&mut scope);
    for event in events {
        event.id.hash(&mut scope);
        event.account_id.hash(&mut scope);
        event.calendar_id.hash(&mut scope);
        event.start.hash(&mut scope);
        event.end.hash(&mut scope);
        event.title.hash(&mut scope);
        event.room.hash(&mut scope);
        event.original_start.hash(&mut scope);
        event.recurring_event_id.hash(&mut scope);
        event.ical_uid.hash(&mut scope);
        event.all_day.hash(&mut scope);
        std::mem::discriminant(&event.rsvp).hash(&mut scope);
        std::mem::discriminant(&event.busy).hash(&mut scope);
        std::mem::discriminant(&event.kind).hash(&mut scope);
        event.links.len().hash(&mut scope);
        for link in &event.links {
            std::mem::discriminant(&link.kind).hash(&mut scope);
            link.url.hash(&mut scope);
        }
    }
    format!("agenda-actions-{:x}", scope.finish())
}

fn agenda_section(
    state: &State,
    day: NaiveDate,
    mut events: Vec<&Event>,
    coverage: &Coverage,
) -> El {
    let t = ui::theme(state);
    // A failed refresh limits what we can verify, not which known meetings we show.
    events.retain(|e| coverage.requested(day) && calendar::occurs(e, day));
    let count = events.len();
    let mut heading = row()
        .w_full()
        .items_center()
        .child(
            text(calendar::day_title(day, state.month.today))
                .font(TextStyle::new(14.0, 600.0))
                .color(t.text)
                .key("agenda-heading"),
        )
        .child(el().grow(1.0));
    if count > 0 && coverage.verified(day) {
        heading = heading.child(
            text(if count == 1 {
                "1 Termin".into()
            } else {
                format!("{count} Termine")
            })
            .key("agenda-count")
            .font(type_::LABEL)
            .color(t.text2),
        );
    }
    let mut section = col().w_full().gap(3.0).child(heading);
    if let Some((key, message)) = coverage.notice(day) {
        if !events.is_empty()
            && matches!(
                state.agenda_coverage(),
                crate::state::AgendaCoverage::Partial | crate::state::AgendaCoverage::Unknown
            )
        {
            section = section.child(el().key(key).role("status").label(message));
        } else if let Some(notice) = coverage
            .requested(day)
            .then(|| status::account_notice(state, &t))
            .flatten()
        {
            section = section.child(notice);
        } else {
            section = section.child(
                text(message)
                    .key(key)
                    .font(type_::LABEL)
                    .color(t.text2)
                    .wrap(),
            );
        }
    } else if events.is_empty() {
        return section.child(
            text(if day == state.month.today {
                "Keine weiteren Termine"
            } else {
                "Keine Termine"
            })
            .font(type_::BODY)
            .color(t.text2)
            .key("next-empty"),
        );
    }
    let hero = state
        .next_event()
        .filter(|e| e.start.date_naive() == day)
        .map(|next| hero_event(state, next))
        .filter(|e| events.iter().any(|candidate| candidate.id == e.id));
    section = section.key(action_scope(day, &events, hero));
    if let Some(event) = hero {
        section = section.child(next_section(state, event));
    }

    for event in events {
        if hero.is_some_and(|e| e.id == event.id) {
            continue;
        }
        let time_text = if event.all_day {
            "Ganztägig".to_string()
        } else {
            ui::clock_time(event.start)
        };
        let mut agenda_row = row()
            .key(format!("agenda-{}", event.id))
            .grow(1.)
            .min_w(0.)
            .h(30.)
            .items_center()
            .gap(6.)
            .child(
                text(time_text)
                    .font(TextStyle::new(
                        if event.all_day { 11.0 } else { 13.0 },
                        500.0,
                    ))
                    .color(t.text2)
                    .w(if event.all_day { 64.0 } else { 44.0 }),
            )
            .child(
                text(&event.title)
                    .font(TextStyle::new(13., 500.))
                    .color(t.text)
                    .grow(1.)
                    .min_w(0.)
                    .truncate(),
            );
        if event.has_link() {
            agenda_row = agenda_row
                .role("button")
                .label(format!("{} beitreten", event.title))
                .focusable(true)
                .tab_always(true)
                .press_on_return()
                .focus_ring(2., 1., t.text)
                .on_press(ui::on(Action::OpenEvent(event.id.clone())))
                .child(icon(&OPEN_MEETING, 16.0).color(t.text2));
        }
        section = section.child(
            row()
                .w_full()
                .items_center()
                .gap(4.)
                .child(info_button(state, event, false))
                .child(agenda_row),
        );
        section = with_details(section, state, event, false);
        if state.can_alert_again(event) {
            section = section.child(alert_again(&t, event));
        }
    }
    section
}

fn alert_again(t: &ui::Tok, event: &Event) -> El {
    el().key(format!("agenda-alert-again-{}", event.id))
        .role("button")
        .label(format!("Erneut erinnern: {}", event.title))
        .focusable(true)
        .px(3.0)
        .py(2.0)
        .radius(4.0)
        .motion(motion::SNAPPY)
        .on_press(ui::on(Action::AlertAgain(event.id.clone())))
        .child(text("Erneut erinnern").font(type_::LABEL).color(t.accent))
}

fn bottom_bar(state: &State) -> El {
    let t = ui::theme(state);
    col().w_full().child(ui::divider(&t)).child(
        row()
            .w_full()
            .items_center()
            .px(12.0)
            .py(3.0)
            .fill(t.sidebar)
            .child(
                icon_button(
                    "open-settings",
                    &GEAR,
                    17.,
                    "Einstellungen",
                    t.text2,
                    Action::OpenSettings,
                )
                .size(32., 32.),
            )
            .child(el().grow(1.0))
            .child(
                icon_button(
                    "presentation-mode",
                    &PRESENTATION,
                    18.,
                    "Präsentationsmodus",
                    if state.presentation_mode {
                        t.accent
                    } else {
                        t.text2
                    },
                    Action::TogglePresentation(!state.presentation_mode),
                )
                .role("checkbox")
                .checked(state.presentation_mode)
                .size(32., 32.),
            )
            .child(el().grow(1.))
            .child(health_toggle(state))
            .child(el().grow(1.))
            .child(
                icon_button(
                    "new-event",
                    &PLUS,
                    18.0,
                    "Neuer Termin",
                    t.text2,
                    Action::OpenNewEvent,
                )
                .size(32., 32.),
            )
            .child(el().grow(1.))
            .child(
                icon_button(
                    "agenda-refresh",
                    &REFRESH,
                    16.0,
                    "Aktualisieren",
                    t.text2,
                    Action::PerformHealth(HealthAction::Refresh),
                )
                .size(32., 32.),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{AgendaCoverage, Effect, Surface, size};
    use chrono::{Datelike, Duration};
    use rune::{Env, Runtime};

    fn agenda_state() -> State {
        let mut state = crate::demo::state();
        state.surface = Surface::Agenda;
        state.effects.clear();
        state
    }

    /// What the hero's title currently says.
    fn title_text(rt: &Runtime<State>) -> String {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("next-title"))
            .and_then(|element| element.text)
            .expect("the hero names the meeting")
    }

    fn runtime(state: State) -> Runtime<State> {
        Runtime::new(state, ui::app_view, size::AGENDA, Env::new(true, 2.0))
    }

    fn click(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }
    }

    #[test]
    fn compact_agenda_shows_time_and_discloses_source_without_joining() {
        let mut rt = Runtime::new(
            agenda_state(),
            ui::app_view,
            (340., 480.),
            Env::new(true, 2.),
        );
        rt.frame(0.);
        let labels = rt.elements();
        assert!(
            labels.iter().any(|e| e.text.as_deref() == Some("Heute")
                && e.key.as_deref() == Some("agenda-heading"))
        );
        assert!(labels.iter().any(|e| {
            e.text
                .as_deref()
                .is_some_and(|s| s.contains(" · in 2 Min."))
        }));
        assert!(!labels.iter().any(|e| {
            e.text
                .as_deref()
                .is_some_and(|s| s.contains('@') || s == "Einstellungen …" || s == "Präsentation")
        }));
        click(&mut rt, "next-info");
        assert!(rt.find("next-source").is_some());
        assert!(rt.state.effects.is_empty());
        click(&mut rt, "next-info");
        assert!(rt.find("next-source").is_none());
    }

    #[test]
    fn the_month_stays_while_the_day_scrolls_and_another_day_starts_at_the_top() {
        let mut state = crate::demo::timeline();
        state.surface = Surface::Agenda;
        let last = state.agenda().last().unwrap().id.clone();
        let mut rt = runtime(state);
        rt.frame(0.);
        let y = |rt: &Runtime<State>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key}"))
                .rect[1]
        };
        let row = format!("agenda-info-{last}");
        let (month, heading, before) = (y(&rt, "month"), y(&rt, "agenda-heading"), y(&rt, &row));
        let settle = |rt: &mut Runtime<State>, at: f32| {
            for _ in 0..10 {
                rt.wheel(160., at, -80.);
                rt.frame(1. / 60.);
            }
        };
        settle(&mut rt, 100.);
        assert_eq!(y(&rt, &row), before, "the month itself does not scroll");
        settle(&mut rt, 300.);
        assert!(y(&rt, &row) < before, "the meetings scroll");
        assert_eq!(y(&rt, "month"), month, "the month stays");

        click(&mut rt, "month-next");
        rt.frame(1. / 60.);
        assert_eq!(y(&rt, "month"), month);
        assert!((y(&rt, "agenda-heading") - heading).abs() < 40.);
        assert!(y(&rt, "agenda-heading") > month + 100.);
        click(&mut rt, "month-today");
        rt.frame(1. / 60.);
        assert_eq!(y(&rt, "agenda-heading"), heading, "today starts at the top");
    }

    #[test]
    fn both_status_controls_show_the_panel_from_any_scroll_position() {
        for control in ["status-warning", "health-toggle"] {
            let mut state = crate::demo::timeline();
            state.surface = Surface::Agenda;
            state.warnings.persistence = true;
            let mut rt = runtime(state);
            rt.frame(0.);
            for _ in 0..10 {
                rt.wheel(160., 300., -80.);
                rt.frame(1. / 60.);
            }
            click(&mut rt, control);
            rt.frame(1. / 60.);
            let panel = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("status-details"))
                .unwrap();
            assert_eq!(
                panel.visible[1], panel.rect[1],
                "{control}: the panel starts in view"
            );
        }
    }

    #[test]
    fn last_row_disclosure_scrolls_its_source_into_view() {
        let mut state = crate::demo::timeline();
        state.surface = Surface::Agenda;
        let last = state.agenda().last().unwrap().id.clone();
        let mut rt = runtime(state);
        rt.frame(0.);
        for _ in 0..10 {
            rt.wheel(160., 300., -80.);
            rt.frame(1. / 60.);
        }
        click(&mut rt, &format!("agenda-info-{last}"));
        for _ in 0..30 {
            rt.frame(1. / 60.);
        }
        let key = format!("agenda-source-{last}");
        let source = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_ref() == Some(&key))
            .unwrap();
        assert!(source.visible[3] >= source.rect[3] - 0.5);
        assert!(rt.state.effects.is_empty());
        rt.update(|s, _| {
            s.dispatch(Action::ShowNextMonth);
        });
        assert!(rt.state.agenda_details.is_none());
    }

    #[test]
    fn browsing_outside_the_window_is_not_an_empty_day() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        let due = rt.state.derived.due.clone();
        let next = rt.state.derived.next.clone();
        click(&mut rt, "month-next");
        assert!(rt.find("agenda-unknown").is_some());
        assert!(rt.find("next-empty").is_none());
        assert!(
            !rt.elements()
                .iter()
                .any(|e| matches!(e.text.as_deref(), Some("0 Termine" | "Keine Termine")))
        );
        assert_eq!(rt.state.derived.due, due);
        assert_eq!(rt.state.derived.next, next);
        click(&mut rt, "month-today");
        assert!(rt.find("next-join").is_some());
    }

    #[test]
    fn next_only_shows_the_meeting_without_claiming_daily_coverage() {
        let mut state = agenda_state();
        state.settings.visibility.kind = crate::state::VisibilityKind::NextMeetingOnly;
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("next-join").is_some());
        assert!(rt.find("agenda-partial").is_some());
        assert!(
            !rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("1 Termin"))
        );
    }

    #[test]
    fn repeated_failures_keep_today_and_the_next_join_visible() {
        let mut state = crate::demo::stale_agenda();
        state.health_expanded = true;
        state.health.title = "Partly protected".into();
        state.health.schedule = "Some selected calendars could not be refreshed. Cached meetings may be out of date. Notifications are off, so reminders only appear in the app.".into();
        state.warnings.status = Some(
            "2 calendar accounts could not be refreshed. Saved meetings are shown where available."
                .into(),
        );
        state.warnings.notification =
            Some("Notifications are turned off for Meeting Shield in System Settings.".into());
        state.warnings.agenda_coverage = AgendaCoverage::Partial;
        state.warnings.fetch_window = Some(shield_engine::sync::Window {
            start: state.now.timestamp() - 86400,
            end: state.now.timestamp() - 1,
        });
        let mut rt = runtime(state);
        rt.frame(0.);
        let shown = rt
            .elements()
            .into_iter()
            .filter_map(|e| e.text)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!shown.contains("Außerhalb"), "{shown}");
        assert!(shown.contains("2 Konten nicht aktuell"), "{shown}");
        assert_eq!(shown.matches("Mitteilungen").count(), 1, "{shown}");
        for key in [
            "status-partial",
            "status-cache",
            "health-refresh",
            "health-open-settings",
            "agenda-count",
            "next-empty",
        ] {
            assert!(rt.find(key).is_none(), "{key}");
        }
        for key in [
            "health-diagnostics",
            "status-error-settings",
            "status-notification-settings",
            "next-title",
            "next-join",
        ] {
            let [x, y, w, h] = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key}: {shown}"))
                .rect;
            assert!(
                x >= 0. && x + w <= 340. && y >= 0. && y + h <= 440.,
                "{key}: {x},{y} {w}×{h}"
            );
        }
        click(&mut rt, "status-notification-settings");
        assert_eq!(rt.state.take_effects(), [Effect::OpenNotificationSettings]);
        click(&mut rt, "status-error-settings");
        assert_eq!(rt.state.pane, crate::state::SettingsPane::Calendars);
        assert_eq!(rt.state.take_effects(), [Effect::Show(Surface::Settings)]);
    }

    #[test]
    fn incomplete_dates_hide_totals_and_markers_without_hiding_known_events() {
        for (coverage, status) in [
            (AgendaCoverage::Partial, "agenda-partial"),
            (AgendaCoverage::Unknown, "agenda-unknown"),
            (AgendaCoverage::Loading, "agenda-loading"),
        ] {
            let mut state = agenda_state();
            state.warnings.agenda_coverage = coverage;
            let marker = format!("month-busy-{}", state.month.today);
            let mut rt = runtime(state);
            rt.frame(0.);
            assert!(rt.find(status).is_some());
            assert!(rt.find(&marker).is_none());
            assert!(rt.find("agenda-count").is_none());
            assert!(rt.find("next-join").is_some());
            rt.update(|s, _| {
                s.events.clear();
                s.refresh();
            });
            rt.frame(0.);
            assert!(rt.find(status).is_some());
            assert!(rt.find("next-empty").is_none());
        }
    }

    #[test]
    fn window_end_at_midnight_excludes_tomorrow_and_a_partial_day_is_not_empty() {
        let mut state = agenda_state();
        let today = state.now.date_naive();
        let tomorrow = today.succ_opt().unwrap();
        let window = Coverage::new(&state);
        assert!(window.verified(today));
        assert!(!window.in_window(tomorrow));
        state.settings.visibility.kind = VisibilityKind::NextDays;
        state.settings.visibility.days = 1;
        state.warnings.fetch_window = Some(shield_engine::sync::Window {
            start: state.now.timestamp(),
            end: state.settings.visibility.end(state.now).timestamp(),
        });
        state.events.clear();
        state.dispatch(Action::SelectAgendaDay(tomorrow));
        let mut rt = runtime(state);
        rt.frame(0.);
        assert!(rt.find("agenda-partial").is_some());
        assert!(rt.find("next-empty").is_none());
    }

    #[test]
    fn missing_email_uses_account_identity_instead_of_an_unknown_source() {
        let mut state = agenda_state();
        let event = state.next_event().unwrap().clone();
        let account = state
            .accounts
            .iter_mut()
            .find(|a| a.id == event.account_id)
            .unwrap();
        account.email.clear();
        account.display_name = "Studio Süd".into();
        let identity = account.display_identity();
        assert!(identity.starts_with("Studio Süd"));
        assert_eq!(source(&state, &event), format!("{identity} · Team"));

        let address = "primary@example.test";
        let mut event = event;
        state
            .accounts
            .iter_mut()
            .find(|a| a.id == event.account_id)
            .unwrap()
            .id = address.into();
        state
            .calendars
            .iter_mut()
            .find(|c| c.account_id == event.account_id && c.id == event.calendar_id)
            .unwrap()
            .account_id = address.into();
        event.account_id = address.into();
        assert_eq!(source(&state, &event), "primary@example.test · Team");
    }

    #[test]
    fn a_healthy_account_still_needs_a_completed_fetch_before_claiming_empty() {
        for (coverage, key) in [
            (AgendaCoverage::Unknown, "agenda-unknown"),
            (AgendaCoverage::Loading, "agenda-loading"),
            (AgendaCoverage::Partial, "agenda-partial"),
            (AgendaCoverage::Complete, "next-empty"),
        ] {
            let mut state = agenda_state();
            state.events.clear();
            state.health.level = HealthLevel::Healthy;
            state.warnings.agenda_coverage = coverage;
            state.refresh();
            let mut rt = runtime(state);
            rt.frame(0.);
            assert!(rt.find(key).is_some(), "{coverage:?}");
            assert_eq!(
                rt.find("next-empty").is_some(),
                coverage == AgendaCoverage::Complete
            );
        }
    }

    #[test]
    fn both_overlap_choices_stay_flat_for_either_selection() {
        let state = agenda_state();
        let group = simultaneous(&state, state.next_event().unwrap());
        assert_eq!(group.len(), 2);
        for selected in &group {
            let choices = switcher(&state, &group, selected);
            assert_eq!(choices.children.len(), 2);
            for choice in &choices.children {
                assert_eq!(choice.vis.fill, Color::TRANSPARENT);
                assert_eq!(choice.vis.border_width(), 0.0);
            }
        }
    }

    #[test]
    fn highlighted_meeting_has_no_background_or_border() {
        let mut state = agenda_state();
        for dark in [true, false] {
            state.dark = dark;
            let section = next_section(&state, state.next_event().unwrap());
            let meeting = section.children.last().expect("highlighted meeting");
            assert_eq!(meeting.vis.fill, Color::TRANSPARENT);
            assert_eq!(meeting.vis.border_width(), 0.0);
        }
    }

    #[test]
    fn combined_agenda_opens_with_german_month_and_scoped_source() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        assert!(rt.find("month-today").is_some());
        assert!(rt.find_by_role("button", "Beitreten").is_ok());
        let event = rt.state.next_event().unwrap();
        assert!(rt.find("agenda-count").is_some());
        assert!(
            rt.find(&format!("month-busy-{}", rt.state.month.today))
                .is_some()
        );
        let account = rt.state.account(&event.account_id).unwrap();
        let calendar = rt.state.event_calendar(event).unwrap();
        let source = format!(
            "{} · {}",
            account.email,
            rt.state.calendar_display_name(calendar)
        );
        let id = event.id.clone();
        click(&mut rt, "next-info");
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("next-source")
                    && e.text.as_deref() == Some(source.as_str()))
        );
        assert!(rt.find(&format!("agenda-{id}")).is_none());
    }

    #[test]
    fn same_named_calendars_keep_distinct_sources_and_join_targets() {
        let mut state = agenda_state();
        let personal = state
            .calendars
            .iter()
            .find(|c| c.primary && c.account_id != state.events[0].account_id)
            .unwrap()
            .clone();
        let other = &mut state.events[1];
        other.account_id = personal.account_id.clone();
        other.calendar_id = personal.id;
        let id = other.id.clone();
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        let source_for = |rt: &Runtime<State>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .and_then(|e| e.text)
                .unwrap()
        };
        click(&mut rt, "next-info");
        assert_eq!(source_for(&rt, "next-source"), "studio@example.com · Team");
        click(&mut rt, &format!("agenda-info-{id}"));
        assert_eq!(
            source_for(&rt, &format!("agenda-source-{id}")),
            "privat@example.com · Team"
        );
        click(&mut rt, "next-switch-1");
        assert_eq!(source_for(&rt, "next-source"), "privat@example.com · Team");
        click(&mut rt, "next-join");
        assert_eq!(rt.state.last_action(), Some(&Action::OpenEvent(id)));
    }

    #[test]
    fn six_week_month_and_adjacent_days_are_navigable() {
        let mut state = agenda_state();
        state.agenda_day = NaiveDate::from_ymd_opt(2026, 3, 1);
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("März 2026"))
        );
        assert!(rt.find("month-week-5").is_some());
        click(&mut rt, "month-outside-2026-04-01");
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("April 2026"))
        );
        click(&mut rt, "month-today");
        assert_eq!(rt.state.last_action(), Some(&Action::ShowToday));
        assert!(rt.state.agenda_day.is_none());
    }

    #[test]
    fn popover_height_matches_the_swift_formula() {
        assert_eq!(preferred_height(0, false, false, false, false), 232.0);
        assert_eq!(
            preferred_height(3, false, false, false, false),
            232.0 + 138.0
        );
        assert_eq!(
            preferred_height(9, true, true, true, true),
            232.0 + 230.0 + 35.0 + 55.0 + 245.0 + 92.0
        );
    }

    #[test]
    fn the_month_disclosure_navigates_months() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        let before = rt.state.month.month;

        click(&mut rt, "month-toggle");
        assert!(rt.state.month.expanded);
        click(&mut rt, "month-next");
        assert!(rt.state.month.month > before);
        assert!(rt.find("month-title").is_some(), "the grid stays mounted");
        click(&mut rt, "month-previous");
        assert_eq!(rt.state.month.month, before);
    }

    #[test]
    fn the_month_grid_fills_the_popover() {
        let mut state = agenda_state();
        state.month.expanded = false;
        let first = state.month.today.with_day(1).unwrap();
        let mut rt = runtime(state);
        rt.frame(0.0);
        let (week, _) = rt.presented("month-week-0").expect("week row");
        assert!((week[2] - (PREFERRED_WIDTH - 24.0)).abs() < 0.5);
        let column = (PREFERRED_WIDTH - 24.0) / 7.0;
        let (cell, _) = rt.presented("month-day-1").expect("day 1");
        let expected = 12.0 + column * (first.weekday().num_days_from_monday() as f32 + 0.5);
        assert!((cell[0] + cell[2] / 2.0 - expected).abs() < 0.5);
    }

    #[test]
    fn presentation_mode_switches_from_the_bottom_bar() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        click(&mut rt, "presentation-mode");
        assert!(rt.state.presentation_mode);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::TogglePresentation(true))
        );
        click(&mut rt, "presentation-mode");
        assert!(!rt.state.presentation_mode);
    }

    #[test]
    fn protection_details_offer_their_actions() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        crate::testkit::press(&mut rt, "health-toggle");
        assert!(rt.state.health_expanded);
        crate::testkit::press(&mut rt, "health-refresh");
        assert!(rt.state.effects.contains(&Effect::Refresh));
        rt.state.effects.clear();
        crate::testkit::press(&mut rt, "health-diagnostics");
        assert_eq!(
            rt.state.effects,
            vec![Effect::Show(crate::state::Surface::Settings)]
        );
        assert_eq!(rt.state.pane, crate::state::SettingsPane::General);
    }

    #[test]
    fn a_meeting_can_be_alerted_again_once_from_the_agenda() {
        let mut state = agenda_state();
        let event = state.alert.selected_reminder().unwrap().event.clone();
        state.engine.acknowledge(&event);
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        let id = event.id.as_str();
        assert!(rt.state.event(id).is_some(), "demo fixture");
        assert!(rt.find(&format!("agenda-alert-again-{id}")).is_some());

        // Keep the action reachable even below a six-week month.
        rt.wheel(PREFERRED_WIDTH / 2.0, rt.viewport().1 / 2.0, -80.0);
        rt.frame(crate::testkit::FRAME);
        crate::testkit::press(&mut rt, &format!("agenda-alert-again-{id}"));
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::AlertAgain(id.to_string()))
        );
        assert_eq!(rt.state.surface, Surface::Alert);
        assert!(rt.state.derived.due.contains(&event.id));
        assert!(!rt.state.can_alert_again(&event));
    }

    #[test]
    fn a_due_meeting_offers_no_alert_again_control() {
        let rt_state = agenda_state();
        let due = rt_state
            .due()
            .first()
            .map(|event| event.id.clone())
            .expect("the demo has a due meeting");
        let mut rt = runtime(rt_state);
        rt.frame(0.0);
        assert!(rt.find(&format!("agenda-alert-again-{due}")).is_none());
    }

    #[test]
    fn stale_agenda_press_cancels_for_changed_link_or_selection() {
        for (key, changed) in [
            ("next-join", None),
            ("next-join", Some(0_usize)),
            ("agenda-design-review-2026-09-14", Some(1)),
            ("next-switch-1", Some(1)),
        ] {
            let mut rt = runtime(agenda_state());
            rt.frame(0.0);
            click(&mut rt, "month-toggle");
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.update(|s, _| {
                if let Some(index) = changed {
                    s.events[index].links[0].url = "https://example.test/changed".into();
                    s.refresh();
                } else {
                    s.dispatch(Action::SelectNext(s.events[1].id.clone()));
                }
            });
            rt.frame(1. / 60.);
            rt.pointer_up(x, y);
            rt.frame(1. / 60.);
            assert_eq!(
                rt.state.next_focus.is_none(),
                changed.is_some(),
                "{key} retargeted the switcher"
            );
            assert!(
                !rt.state
                    .effects
                    .iter()
                    .any(|e| matches!(e, Effect::OpenMeeting { .. })),
                "{key} opened a changed meeting"
            );
        }
    }

    #[test]
    fn an_ordinary_repaint_keeps_the_join_press() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        let (x, y) = rt.find("next-join").unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            s.advance(s.now + Duration::seconds(1));
        });
        rt.frame(1. / 60.);
        rt.pointer_up(x, y);
        rt.frame(1. / 60.);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::OpenEvent("standup-2026-09-14".into()))
        );
    }

    #[test]
    fn a_secondary_meeting_opens_calmly_and_refresh_stays_accessible() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        click(&mut rt, "agenda-refresh");
        assert!(rt.state.effects.contains(&Effect::Refresh));
        click(&mut rt, "month-toggle");
        let id = "design-review-2026-09-14";
        click(&mut rt, &format!("agenda-{id}"));
        assert!(rt.state.effects.iter().any(|effect| matches!(
            effect,Effect::OpenMeeting{event_id, urgent:false,..} if event_id==id
        )));
    }

    #[test]
    fn the_next_linked_meeting_offers_a_join_control() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        let next = rt
            .state
            .next_event()
            .expect("the demo has a next meeting")
            .clone();
        assert_eq!(next.id, "standup-2026-09-14", "demo fixture");
        assert!(next.has_link(), "demo fixture: the next meeting has a link");

        let button = rt
            .find_by_role("button", "Beitreten")
            .expect("the agenda offers an accessible Join");
        assert_eq!(button.key.as_deref(), Some("next-join"));

        crate::testkit::press(&mut rt, "next-join");
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::OpenEvent(next.id.clone())),
            "Join is the reducer's calm open"
        );
        assert!(
            rt.state.effects.iter().any(|effect| matches!(
                effect,
                Effect::OpenMeeting { event_id, urgent: false, .. } if *event_id == next.id
            )),
            "a calm open reaches the shell: {:?}",
            rt.state.effects
        );
        assert_eq!(
            rt.state.alert.count(),
            2,
            "a calm open acknowledges nothing"
        );
    }

    #[test]
    fn a_next_meeting_without_a_link_offers_no_join() {
        let mut state = agenda_state();
        for event in &mut state.events {
            event.links.clear();
        }
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.state.next_event().is_some(), "a meeting is still next");
        assert!(rt.find("next-join").is_none(), "nothing to open");
        assert!(
            rt.find_by_role("button", "Beitreten").is_err(),
            "no accessible Join either"
        );
    }

    #[test]
    fn the_join_control_leaves_every_other_control_in_place() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        for key in [
            "next-title",
            "next-detail",
            "next-join",
            "health-toggle",
            "month-toggle",
            "presentation-mode",
            "new-event",
            "open-settings",
            "agenda-heading",
        ] {
            assert!(rt.find(key).is_some(), "{key} is still mounted");
        }
        assert!(
            rt.find("agenda-alert-again-one-on-one-2026-09-14")
                .is_none()
        );
    }

    #[test]
    fn an_empty_window_says_so() {
        let mut state = agenda_state();
        state.events.clear();
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("next-empty").is_some());
        assert!(rt.find("agenda-heading").is_some());
    }

    #[test]
    fn selecting_an_unloaded_day_and_returning_preserves_the_next_meeting() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        let next = title_text(&rt);
        let empty = if rt.state.month.today.day() == 1 {
            3
        } else {
            1
        };
        click(&mut rt, &format!("month-day-{empty}"));
        assert!(rt.find("agenda-unknown").is_some());
        assert!(rt.find("next-join").is_none());
        assert_eq!(rt.state.next_event().unwrap().title, next);
        click(&mut rt, "month-today");
        assert_eq!(title_text(&rt), next);
        let (join, _) = rt.presented("next-join").unwrap();
        let (title, _) = rt.presented("next-title").unwrap();
        assert!(join[0] >= title[0] + title[2]);
        assert!(join[0] + join[2] <= PREFERRED_WIDTH);
        assert!((join[1]..=join[1] + join[3]).contains(&(title[1] + title[3] / 2.0)));
    }

    #[test]
    fn agenda_eta_keeps_hours_and_minutes() {
        let s = agenda_state();
        let mut event = s.events[0].clone();
        for (seconds, expected) in [
            (6300, "in 1 Std. 45 Min."),
            (120, "in 2 Min."),
            (59, "in <1 Min."),
            (0, "Jetzt"),
        ] {
            event.start = s.now + chrono::Duration::seconds(seconds);
            assert_eq!(eta(&s, &event), expected);
        }
    }

    #[test]
    fn the_hero_and_the_agenda_heading_fit_above_the_fold() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        for key in ["next-title", "next-join", "agenda-heading"] {
            let element = rt
                .elements()
                .into_iter()
                .find(|element| element.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} is mounted"));
            assert!(
                (element.visible[3] - element.rect[3]).abs() < 0.5,
                "{key} is not clipped by the viewport: {:?} of {:?}",
                element.visible,
                element.rect
            );
        }
    }

    #[test]
    fn simultaneous_meetings_are_one_choice_in_the_hero() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        let next = rt.state.next_event().expect("demo fixture").clone();
        let group: Vec<&str> = rt
            .state
            .agenda()
            .iter()
            .filter(|event| event.start == next.start)
            .map(|event| event.title.as_str())
            .collect();
        assert_eq!(
            group,
            ["Designrunde", "Projektstart"],
            "the demo has two meetings that start together"
        );

        assert!(rt.find("next-switch").is_some(), "the group is offered");
        assert!(rt.find("next-switch-0").is_some());
        assert!(rt.find("next-switch-1").is_some());
        assert!(rt.find("next-switch-2").is_none(), "one chip per meeting");
        for name in group {
            assert_eq!(
                rt.find_all_by_role("radio", name).len(),
                1,
                "{name} is an accessible choice"
            );
        }
    }

    #[test]
    fn choosing_a_simultaneous_meeting_moves_the_title_and_the_join() {
        let mut rt = runtime(agenda_state());
        rt.frame(0.0);
        assert_eq!(title_text(&rt), "Designrunde");

        crate::testkit::press(&mut rt, "next-switch-1");
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::SelectNext("design-review-2026-09-14".to_string()))
        );
        assert_eq!(title_text(&rt), "Projektstart");

        crate::testkit::press(&mut rt, "next-join");
        assert!(
            rt.state.effects.iter().any(|effect| matches!(
                effect,
                Effect::OpenMeeting { event_id, .. } if event_id == "design-review-2026-09-14"
            )),
            "Join follows the chosen meeting: {:?}",
            rt.state.effects
        );
    }

    #[test]
    fn a_lone_next_meeting_offers_no_switcher() {
        let mut state = agenda_state();
        for event in &mut state.events {
            if event.id == "design-review-2026-09-14" {
                event.start += Duration::minutes(5);
                event.end += Duration::minutes(5);
            }
        }
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("next-switch").is_none());
        assert!(rt.find("next-switch-0").is_none());
        assert!(rt.find("next-join").is_some(), "the hero still joins");
    }

    #[test]
    fn a_choice_from_another_start_is_ignored() {
        let mut state = agenda_state();
        state.next_focus = Some("one-on-one-2026-09-14".to_string());
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert_eq!(title_text(&rt), "Designrunde");
        assert!(
            rt.find("next-switch").is_some(),
            "the simultaneous group is still offered"
        );
    }
}
