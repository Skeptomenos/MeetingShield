//! Today's timeline on the full-screen alert.
use crate::state::{Action, AgendaCoverage, Event, State};
use crate::ui;
use rune::{El, ScrollSpec, TextStyle, col, el, row, text};

const HEIGHT: f32 = 76.;
const LABEL: f32 = 26.;
const NOW_HEIGHT: f32 = 36.;
// 640 pt panel minus vertical padding, title, caption and two gaps.
const VIEWPORT: f32 = 640. - 40. - 25. - LABEL - 16.;

fn entry(state: &State, event: &Event, ordinal: usize) -> El {
    let t = ui::theme(state);
    let alert = state
        .alert
        .reminders
        .iter()
        .position(|r| r.event.same_version(event));
    let selected = alert.is_some_and(|i| i == state.alert.selected);
    let past = event.end <= state.now;
    let color = if selected {
        t.accent
    } else if past {
        t.text2
    } else {
        t.text
    };
    let title = if state.settings.show_event_titles {
        event.title.clone()
    } else {
        format!("Termin {ordinal}")
    };
    let time = if event.all_day {
        "Ganztägig".into()
    } else {
        format!(
            "{}–{}",
            ui::clock_time(event.start),
            ui::clock_time(event.end)
        )
    };
    let mut line = row()
        .w_full()
        .items_center()
        .child(text(time).font(TextStyle::new(12., 550.)).color(color))
        .child(el().grow(1.));
    if alert.is_some() {
        line = line.child(
            text(if selected {
                "Ausgewählt"
            } else {
                "Alarm anzeigen"
            })
            .key(if selected {
                "day-selected".into()
            } else {
                format!("day-alarm-{ordinal}")
            })
            .font(TextStyle::new(12., 600.))
            .color(t.accent),
        );
    }
    let key = match alert {
        Some(index) => format!("day-parallel-{index}"),
        None => format!("day-event-{ordinal}"),
    };
    let mut item = col()
        .key(key)
        .h(HEIGHT)
        .w_full()
        .px(9.)
        .justify_center()
        .gap(3.)
        .child(line)
        .child(
            text(&title)
                .font(TextStyle::new(15., 600.))
                .color(color)
                .truncate(),
        );
    if state.settings.show_event_titles
        && let (Some(account), Some(calendar)) = (
            state.account(&event.account_id),
            state.event_calendar(event),
        )
    {
        item = item.child(
            text(format!(
                "{} · {}",
                account.display_identity(),
                state.calendar_display_name(calendar)
            ))
            .font(TextStyle::new(12., 400.))
            .color(t.text2)
            .truncate(),
        );
    }
    if selected {
        item = item.child(
            el().absolute(0., 10.)
                .size(3., 56.)
                .radius(1.5)
                .fill(t.accent),
        );
    }
    if let Some(index) = alert {
        let revision = state.alert.interaction_revision;
        let target = event.clone();
        item = item
            .role("button")
            .label(format!("Termin anzeigen: {title}"))
            .focusable(true)
            .tab_always(true)
            .press_on_return()
            .focus_ring(2., 1., t.accent)
            .on_press(move |s: &mut State, _: &mut rune::Tx| {
                if s.alert.interaction_revision == revision
                    && s.alert
                        .reminders
                        .get(index)
                        .is_some_and(|r| r.event.same_version(&target))
                {
                    s.dispatch(Action::SelectAlert(index));
                }
            });
    }
    item
}

pub(super) fn day(state: &State) -> El {
    let t = ui::theme(state);
    let today = state.now.date_naive();
    let events = state.day_events(today);
    let mut list = col()
        .w_full()
        .shrink_by(0.)
        .transition(rune::Transition::none())
        .key(format!("day-actions-{}", state.alert.interaction_revision));
    let mut offset = 0.;
    let mut visible_height = 0.;
    let mut cursor = 0.;
    let mut ordinal = 0;
    let mut parallel = 0;
    let heading = |label: &str| {
        text(label)
            .h(LABEL)
            .font(TextStyle::new(12., 600.))
            .color(t.text2)
    };
    for (phase, label) in ["Früher", "Läuft gerade", "Später"].into_iter().enumerate() {
        if phase == 1 {
            // Open on the last earlier row, with the time marker immediately below.
            offset = (cursor - HEIGHT).max(0.);
            cursor += NOW_HEIGHT;
            visible_height = cursor - offset;
            list = list.child(
                row()
                    .key("day-now")
                    .w_full()
                    .h(NOW_HEIGHT)
                    .items_center()
                    .gap(8.)
                    .child(
                        text(format!("Jetzt · {}", ui::clock_time(state.now)))
                            .font(TextStyle::new(13., 600.))
                            .color(t.accent),
                    )
                    .child(el().grow(1.).h(1.).fill(t.accent)),
            );
        }
        let mut rows: Vec<_> = events
            .iter()
            .copied()
            .filter(|e| {
                phase
                    == if e.end <= state.now {
                        0
                    } else if e.start <= state.now {
                        1
                    } else {
                        2
                    }
            })
            .collect();
        if rows.is_empty() {
            continue;
        }
        list = list.child(heading(label));
        cursor += LABEL;
        while !rows.is_empty() {
            let mut end = rows[0].end;
            let mut n = 1;
            while n < rows.len() && rows[n].start < end {
                end = end.max(rows[n].end);
                n += 1;
            }
            if n > 1 {
                list = list.child(
                    heading(&format!("{n} Termine mit Überschneidung"))
                        .key(format!("day-group-{parallel}")),
                );
                parallel += 1;
                cursor += LABEL;
            }
            for event in rows.drain(..n) {
                ordinal += 1;
                list = list.child(entry(state, event, ordinal));
                cursor += HEIGHT;
                if phase != 0 && cursor - offset <= VIEWPORT {
                    visible_height = cursor - offset;
                }
            }
        }
    }
    let notice = match state.day_coverage(today) {
        AgendaCoverage::Loading => "Kalender werden geladen …",
        AgendaCoverage::Unknown => "Kalenderdaten nicht bestätigt",
        AgendaCoverage::Partial => "Termine möglicherweise unvollständig",
        AgendaCoverage::Complete => "Tagesübersicht",
    };
    col()
        .key("alert-day-panel")
        .w_full()
        .h_full()
        .max_h(640.)
        .min_h(0.)
        .px(18.)
        .py(20.)
        .gap(8.)
        .child(
            text(format!("Heute · {}", state.now.format("%d.%m.")))
                .font(TextStyle::new(20., 600.))
                .color(t.text),
        )
        .child(heading(notice))
        .child(
            col()
                .key("day-scroll")
                .w_full()
                .max_h(if cursor - offset > VIEWPORT {
                    visible_height
                } else {
                    VIEWPORT
                })
                .min_h(0.)
                .grow(1.)
                .scroll(ScrollSpec::default())
                .on_mount(move |_: &mut State, tx: &mut rune::Tx| {
                    tx.scroll_to_instant("day-scroll", 0., offset)
                })
                .child(list),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn runtime(state: State) -> Runtime<State> {
        let mut rt = Runtime::new(state, |s, _| day(s), (340., 640.), Env::new(true, 2.));
        for _ in 0..3 {
            rt.frame(1. / 60.);
        }
        rt
    }

    #[test]
    fn embedded_timeline_is_transparent_and_bounded() {
        let state = crate::demo::timeline();
        let panel = day(&state);
        for layer in [&panel, panel.children.last().unwrap()] {
            assert_eq!(layer.vis.fill, rune::Color::TRANSPARENT);
            assert_eq!(layer.vis.border_width(), 0.);
        }
        let mut rt = Runtime::new(state, ui::app_view, (1440., 900.), Env::new(true, 1.));
        rt.frame(0.);
        let [_, _, width, height] = rt.presented("alert-day-panel").unwrap().0;
        assert_eq!((width, height), (340., 640.));
    }

    #[test]
    fn initial_view_shows_whole_rows_and_can_reach_the_last_meeting() {
        let mut rt = runtime(crate::demo::timeline());
        let [_, top, _, height] = rt.presented("day-scroll").unwrap().0;
        let bottom = top + height;
        for key in [
            "day-now",
            "day-parallel-0",
            "day-parallel-1",
            "day-event-4",
            "day-event-5",
            "day-event-6",
            "day-event-7",
            "day-event-8",
        ] {
            let [_, y, _, h] = rt.presented(key).unwrap().0;
            assert!(
                y >= bottom || (y >= top && y + h <= bottom),
                "{key}: {y}..{} outside {top}..{bottom}",
                y + h
            );
            if key == "day-now" {
                assert!(y < bottom);
            }
        }
        for _ in 0..10 {
            rt.wheel(150., 320., -100.);
            rt.frame(1. / 60.);
        }
        let [_, y, _, h] = rt.presented("day-event-8").unwrap().0;
        assert!(y >= top && y + h <= bottom + 0.5);
    }

    #[test]
    fn long_day_opens_at_now_and_allows_scrolling_back() {
        let mut state = crate::demo::timeline();
        let early = state
            .events
            .iter()
            .find(|e| e.end < state.now)
            .unwrap()
            .clone();
        for i in 0..15 {
            state.events.push(Event {
                id: format!("early-{i}"),
                ..early.clone()
            });
        }
        let mut rt = runtime(state);
        let y = rt.presented("day-now").unwrap().0[1];
        assert!((90. ..300.).contains(&y), "marker at {y}");
        rt.wheel(150., 210., 120.);
        rt.frame(1. / 60.);
        assert!(rt.presented("day-now").unwrap().0[1] > y);
    }

    #[test]
    fn privacy_hides_all_timeline_titles_after_selection() {
        let mut rt = Runtime::new(
            crate::demo::timeline(),
            ui::app_view,
            (1440., 900.),
            Env::new(true, 1.),
        );
        rt.frame(0.);
        for key in ["day-parallel-1", "day-parallel-0"] {
            rt.click(key);
            rt.frame(0.);
        }
        rt.update(|s, _| s.settings.show_event_titles = false);
        rt.frame(0.);
        assert!(!rt.state.settings.show_event_titles);
        for element in rt
            .elements()
            .into_iter()
            .filter(|e| e.path.contains("/alert-day-panel/"))
        {
            if let Some(value) = element.text {
                assert!(
                    !rt.state.events.iter().any(|e| value.contains(&e.title)),
                    "{}",
                    element.path
                );
            }
        }
    }

    #[test]
    fn current_time_and_parallel_meetings_are_present() {
        let rt = runtime(crate::demo::timeline());
        assert!(rt.find("day-now").is_some());
        assert!(rt.find("day-group-1").is_some());
        assert!(rt.find("day-parallel-0").is_some());
        assert!(rt.find("day-selected").is_some());
    }
}
