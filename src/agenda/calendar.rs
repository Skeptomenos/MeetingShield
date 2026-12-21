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
        .focusable(true)
        .size(28.0, 28.0)
        .center()
        .on_press(ui::on(action))
        .child(rune::icon(symbol, 16.0).color(t.text))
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
    let weekday = if date == today {
        "Heute"
    } else {
        WEEKDAYS[date.weekday().num_days_from_monday() as usize]
    };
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
    row()
        .w_full()
        .items_center()
        .gap(4.0)
        .child(
            el().key("month-toggle")
                .role("button")
                .label("Monatskalender")
                .expanded(!state.month.expanded)
                .focusable(true)
                .on_press(ui::on(Action::ToggleMonth))
                .child(
                    text(title)
                        .key("month-title")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(t.text),
                ),
        )
        .child(el().grow(1.0))
        .child(shift_button(false, &t))
        .child(
            el().key("month-today")
                .role("button")
                .label("Heute")
                .focusable(true)
                .on_press(ui::on(Action::ShowToday))
                .px(8.0)
                .h(28.0)
                .center()
                .radius(8.0)
                .fill(t.text.alpha(0.07))
                .child(
                    text("Heute")
                        .font(TextStyle::new(13.0, 500.0))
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
    let mut section = col().w_full().gap(10.0).child(navigation(state, selected));
    if state.month.expanded {
        return section;
    }
    let mut days = row().w_full();
    for day in ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"] {
        days = days.child(
            column()
                .h(16.0)
                .child(text(day).font(TextStyle::new(11.0, 400.0)).color(t.text2)),
        );
    }
    section = section.child(days);
    let first = selected.with_day(1).unwrap_or(selected);
    let offset = first.weekday().num_days_from_monday();
    let mut grid = col().key(format!("month-grid-{first}")).w_full().gap(4.0);
    let mut visible_month = state.month.clone();
    visible_month.month = first;
    for index in 0..visible_month.cells().len().div_ceil(7) {
        let mut week = row().w_full().key(format!("month-week-{index}"));
        for weekday in 0..7 {
            let delta = (index * 7 + weekday) as i64 - i64::from(offset);
            let Some(date) = first.checked_add_signed(Duration::days(delta)) else {
                week = week.child(column());
                continue;
            };
            let busy = coverage.verified(date) && events.iter().any(|e| occurs(e, date));
            week =
                week.child(column().child(day_cell(&t, state.month.today, selected, date, busy)));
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
        .on_press(ui::on(Action::SelectAgendaDay(date)))
        .size(32.0, 32.0)
        .center()
        .radius(16.0)
        .child(
            text(date.day().to_string())
                .font(TextStyle::new(13.0, if active { 650.0 } else { 400.0 }))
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
                .absolute(14.0, 25.0)
                .size(4.0, 4.0)
                .radius(2.0)
                .fill(color),
        );
    }
    cell
}
