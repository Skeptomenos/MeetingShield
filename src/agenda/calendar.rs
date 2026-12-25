use chrono::{Datelike, Duration, NaiveDate};
use rune::{El, TextStyle, col, el, row, text};

use super::{Action, CHEVRON_LEFT, CHEVRON_RIGHT, Event, State, ui};

fn shift_button(forward: bool, t: &ui::Tok) -> El {
    let (key, label, symbol, action) = if forward {
        (
            "month-next",
            "Nächster Monat",
            &CHEVRON_RIGHT,
            Action::ShowNextMonth,
        )
    } else {
        (
            "month-previous",
            "Voriger Monat",
            &CHEVRON_LEFT,
            Action::ShowPreviousMonth,
        )
    };
    el().key(key)
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .size(24.0, 24.0)
        .center()
        .radius(6.0)
        .motion(rune::tok::motion::SNAPPY)
        .on_press(show(action))
        .child(rune::icon(symbol, 14.0).color(t.text))
}

/// Shows another day from its first meeting, wherever the previous day was scrolled to.
fn show(action: Action) -> impl Fn(&mut State, &mut rune::Tx) + 'static {
    move |state, tx| {
        state.dispatch(action.clone());
        tx.scroll_to_instant("agenda-scroll", 0., 0.);
    }
}

const MONTHS: [&str; 12] = [
    "Januar",
    "Februar",
    "März",
    "April",
    "Mai",
    "Juni",
    "Juli",
    "August",
    "September",
    "Oktober",
    "November",
    "Dezember",
];
const WEEKDAYS: [&str; 7] = [
    "Montag",
    "Dienstag",
    "Mittwoch",
    "Donnerstag",
    "Freitag",
    "Samstag",
    "Sonntag",
];
fn column() -> El {
    el().w(0.0).grow(1.0).center()
}

pub(super) fn day_title(date: NaiveDate, today: NaiveDate) -> String {
    if date == today {
        return "Heute".into();
    }
    let weekday = WEEKDAYS[date.weekday().num_days_from_monday() as usize];
    format!(
        "{weekday}, {}. {}",
        date.day(),
        MONTHS[date.month0() as usize]
    )
}

/// A date contains an occurrence if its local day intersects the half-open meeting interval.
pub(super) fn occurs(event: &Event, day: NaiveDate) -> bool {
    event.start.date_naive() <= day
        && (event.end.date_naive() > day
            || (event.end.date_naive() == day && event.end.time() != chrono::NaiveTime::MIN))
}

fn navigation(state: &State, selected: NaiveDate) -> El {
    let t = ui::theme(state);
    let title = format!("{} {}", MONTHS[selected.month0() as usize], selected.year());
    let mut header = row()
        .key("month-navigation")
        .w_full()
        .items_center()
        .gap(4.0)
        .child(
            el().key("month-toggle")
                .role("button")
                .label("Monatskalender")
                .expanded(!state.month.expanded)
                .focusable(true)
                .tab_always(true)
                .press_on_return()
                .shrink()
                .min_w(0.0)
                .on_press(ui::on(Action::ToggleMonth))
                .child(
                    text(title)
                        .key("month-title")
                        .font(TextStyle::new(15.0, 600.0))
                        .color(t.text)
                        .truncate(),
                ),
        );
    // One orange control for every non-blocking problem, beside the month it qualifies.
    if let Some(warning) = super::status::warning(state) {
        header = header.child(warning);
    }
    header
        .child(el().grow(1.0))
        .child(shift_button(false, &t))
        .child(
            el().key("month-today")
                .role("button")
                .label("Heute")
                .help("Heute")
                .focusable(true)
                .tab_always(true)
                .press_on_return()
                .on_press(show(Action::ShowToday))
                .px(7.0)
                .h(24.0)
                .center()
                .radius(7.0)
                .motion(rune::tok::motion::SNAPPY)
                .fill(t.text.alpha(0.07))
                .child(
                    text("Heute")
                        .font(TextStyle::new(12.5, 500.0))
                        .color(t.text),
                ),
        )
        .child(shift_button(true, &t))
}

pub(super) fn month(
    state: &State,
    selected: NaiveDate,
    events: &[&Event],
    coverage: &super::Coverage,
) -> El {
    let t = ui::theme(state);
    let mut section = col()
        .key("month")
        .w_full()
        .gap(4.0)
        .child(navigation(state, selected));
    if state.month.expanded {
        return section;
    }
    let mut days = row().key("month-weekdays").w_full();
    for day in ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"] {
        days = days.child(
            column()
                .h(14.0)
                .child(text(day).font(TextStyle::new(10.5, 500.0)).color(t.text2)),
        );
    }
    section = section.child(days);
    let first = selected.with_day(1).unwrap_or(selected);
    let offset = first.weekday().num_days_from_monday();
    let mut grid = col().key(format!("month-grid-{first}")).w_full().gap(2.0);
    let mut visible_month = state.month.clone();
    visible_month.month = first;
    for index in 0..visible_month.cells().len().div_ceil(7) {
        let mut week = row().w_full().key(format!("month-week-{index}"));
        for weekday in 0..7 {
            let delta = (index * 7 + weekday) as i64 - i64::from(offset);
            let Some(date) = first.checked_add_signed(Duration::days(delta)) else {
                week = week.child(column().h(27.0));
                continue;
            };
            let busy = coverage.verified(date) && events.iter().any(|e| occurs(e, date));
            week = week.child(column().h(27.0).child(day_cell(
                &t,
                state.month.today,
                selected,
                date,
                busy,
            )));
        }
        grid = grid.child(week);
    }
    section.child(grid)
}

fn day_cell(t: &ui::Tok, today: NaiveDate, selected: NaiveDate, date: NaiveDate, busy: bool) -> El {
    let outside = selected.month() != date.month();
    let active = date == selected;
    let color = if active {
        t.on_accent
    } else if outside {
        t.text2
    } else if date == today {
        t.accent
    } else {
        t.text
    };
    let key = if outside {
        format!("month-outside-{date}")
    } else {
        format!("month-day-{}", date.day())
    };
    let mut cell = el()
        .key(key)
        .role("button")
        .label(format!(
            "{}. {} {}",
            date.day(),
            MONTHS[date.month0() as usize],
            date.year()
        ))
        .a11y_value(match (active, busy) {
            (true, true) => "Ausgewählt, mit Terminen",
            (true, false) => "Ausgewählt",
            (false, true) => "Mit Terminen",
            (false, false) => "",
        })
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .on_press(show(Action::SelectAgendaDay(date)))
        .size(27.0, 27.0)
        .center()
        .radius(13.5)
        .motion(rune::tok::motion::SNAPPY)
        .child(
            text(date.day().to_string())
                .font(TextStyle::new(12.5, if active { 650.0 } else { 400.0 }))
                .color(color),
        );
    if active {
        cell = cell.fill(t.accent);
    } else if date == today {
        cell = cell.border(1.0, t.accent);
    }
    if busy {
        cell = cell.child(
            el().key(format!("month-busy-{date}"))
                .absolute(12.0, 22.5)
                .size(3.0, 3.0)
                .radius(1.5)
                .fill(color),
        );
    }
    cell
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Surface;
    use rune::{Env, Runtime};

    fn agenda_state() -> State {
        let mut state = crate::demo::state();
        state.surface = Surface::Agenda;
        state.effects.clear();
        state
    }

    fn runtime(state: State) -> Runtime<State> {
        Runtime::new(
            state,
            crate::ui::app_view,
            (340.0, 480.0),
            Env::new(true, 2.0),
        )
    }

    #[test]
    fn a_five_week_month_fits_the_compact_agenda_at_twelve_points() {
        let mut state = agenda_state();
        // February 2026 starts on Sunday and has 28 days: five Monday-first weeks.
        state.agenda_day = NaiveDate::from_ymd_opt(2026, 2, 1);
        let mut rt = runtime(state);
        rt.frame(0.0);

        let (section, _) = rt.presented("month").expect("month section");
        assert!(
            section[3] <= 195.0,
            "five-week month is {}pt tall, target is at most 195pt",
            section[3]
        );

        let (week, _) = rt.presented("month-week-0").expect("first week");
        assert!(
            (week[0] - 12.0).abs() < 0.5,
            "week starts at {}pt, expected the 12pt outer padding",
            week[0]
        );
        assert!(
            (week[0] + week[2] - (340.0 - 12.0)).abs() < 0.5,
            "week ends at {}pt, expected 328pt",
            week[0] + week[2]
        );
        assert!(rt.find("month-week-4").is_some());
        assert!(rt.find("month-week-5").is_none());
        for key in [
            "month-toggle",
            "month-today",
            "month-previous",
            "month-next",
        ] {
            assert!(rt.find(key).is_some(), "{key} is still mounted");
        }
    }

    #[test]
    fn heute_is_only_the_heading_for_today() {
        let today = NaiveDate::from_ymd_opt(2026, 2, 2).unwrap();
        let other = NaiveDate::from_ymd_opt(2026, 2, 3).unwrap();
        assert_eq!(day_title(today, today), "Heute");
        assert!(day_title(other, today).starts_with("Dienstag, "));
        assert!(!day_title(other, today).contains("Heute"));
    }
}
