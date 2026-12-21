use super::{ButtonKind, button, clock_digits, clock_time, orbit_times, theme};
use crate::state::{Action, State};
use rune::{El, TextStyle, col, row, text};

/// Compact and full-screen controls share the same selected reminder and reducer.
pub fn compact(state: &State) -> El {
    let mut t = theme(state);
    let Some(reminder) = state.alert.selected_reminder() else {
        return col();
    };
    let event = &reminder.event;
    let mut panel = col()
        .key("compact-panel")
        .w(470.)
        .max_w_full()
        .px(18.)
        .py(18.)
        .gap(12.)
        .radius(24.)
        .fill(t.sidebar)
        .border(1., t.border);
    let count = state.alert.count();
    if count > 1 {
        let mut tabs = row().w_full().gap(6.);
        let selected = state.alert.selected;
        // Keep a previous/next pair for very crowded calendars.
        if count > 3 {
            for (key, name, i) in [
                (
                    "previous",
                    "Vorheriges Meeting",
                    (selected + count - 1) % count,
                ),
                ("next", "Nächstes Meeting", (selected + 1) % count),
            ] {
                tabs = tabs.child(
                    button(&t, key, name, ButtonKind::Neutral, Action::SelectAlert(i)).grow(1.),
                );
            }
        } else {
            tabs = crate::alerts::switcher(state);
        }
        panel = panel.child(tabs);
    }
    let source = event
        .link()
        .map(|link| link.kind.label())
        .unwrap_or("Kein Meeting-Link");
    let status = if state.now >= event.start {
        "Läuft".into()
    } else {
        clock_time(event.start)
    };
    let mut summary = col()
        // Take the width the dial leaves, so a long title truncates inside the card instead of
        // widening the row past its own border.
        .grow(1.)
        .min_w(0.)
        .gap(6.)
        .child(
            text(event.title.clone())
                .key("alert-title")
                .role("heading")
                .font(TextStyle::new(21., 600.))
                .color(t.text)
                .truncate(),
        )
        .child(
            text(format!("{status} · {source}"))
                .key("compact-detail")
                .color(t.text2)
                .truncate(),
        );
    // The full-screen alert reserves the stale notice across the whole overlap set, so switching
    // meetings never moves the title or the actions. The dial row has the vertical room to keep
    // that promise here too, and the words and the warning colour stay the same.
    if state.alert.any_stale() {
        let mut stale = super::warning(&t, "Kalenderdaten eventuell veraltet")
            .key("compact-stale")
            .role("status")
            .max_lines(2)
            .opacity(if event.from_cache { 1.0 } else { 0.0 });
        if !event.from_cache {
            stale = stale.inert();
        }
        summary = summary.child(stale);
    }
    panel = panel.child(
        row()
            .items_center()
            .gap(14.)
            .child(orbit_times(
                state,
                event.start,
                event.end,
                112.,
                "alert-countdown",
            ))
            .child(summary),
    );
    let mut actions = row()
        .key(format!(
            "compact-actions-{}",
            state.alert.interaction_revision
        ))
        .w_full()
        .justify_center()
        .gap(10.);
    if state.alert.selected % 2 == 1 {
        t.accent = t.success;
    }
    actions = actions.child(
        button(
            &t,
            "alert-join",
            if event.has_link() {
                "Meeting beitreten"
            } else {
                "Termin öffnen"
            },
            ButtonKind::Primary,
            Action::Join,
        )
        .w(192.)
        .h(40.),
    );
    actions = actions.child(
        button(
            &t,
            "alert-snooze",
            "Später erinnern",
            ButtonKind::Neutral,
            Action::Snooze(None),
        )
        .w(132.)
        .h(40.)
        .disabled(!state.can_snooze(reminder)),
    );
    let remaining = state.alert.compact_until.map_or(0, |until| {
        let left = until - state.now;
        (left.num_seconds() + i64::from(left.subsec_nanos() > 0)).max(0)
    });
    panel = panel.child(actions).child(
        row()
            .w_full()
            .items_center()
            .justify_between()
            .child(
                text(format!("Vollbild in {}", clock_digits(remaining)))
                    .key("compact-timer")
                    .font(TextStyle::new(13., 450.))
                    .color(t.text2),
            )
            .child(button(
                &t,
                "compact-expand",
                "Vollbild",
                ButtonKind::Quiet,
                Action::ToggleCompact,
            )),
    );
    col().w_full().h_full().center().fill(t.bg).child(panel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Effect, Surface};
    use rune::{ElementInfo, Env, Runtime};

    const STALE: &str = "Kalenderdaten eventuell veraltet";

    fn runtime(state: State) -> Runtime<State> {
        Runtime::new(
            state,
            crate::ui::app_view,
            crate::state::size::COMPACT,
            Env::new(true, 1.0),
        )
    }

    /// The live demo alert, in its compact card.
    fn compact_state() -> State {
        let mut state = crate::demo::state();
        state.surface = Surface::Alert;
        state.dispatch(Action::ToggleCompact);
        state
    }

    /// The live demo alert with two more overlapping meetings, past the stepping threshold.
    fn crowded_compact_state() -> State {
        let mut state = crate::demo::state();
        let template = state
            .events
            .iter()
            .find(|event| event.id.starts_with("standup"))
            .expect("the demo carries the standup")
            .clone();
        for index in 0..2 {
            let mut extra = template.clone();
            extra.id = format!("crowd-{index}-2026-09-14");
            extra.title = format!("Crowd meeting {index}");
            state.events.push(extra);
        }
        state.refresh();
        state.surface = Surface::Alert;
        state.dispatch(Action::ToggleCompact);
        state
    }

    /// The live demo alert with its first reminder marked cached, still overlapping a live one.
    fn stale_compact_state() -> State {
        let mut state = crate::demo::state();
        let event = state
            .events
            .iter_mut()
            .find(|event| event.id.starts_with("standup"))
            .expect("the demo carries the standup");
        event.from_cache = true;
        state.refresh();
        state.surface = Surface::Alert;
        state.dispatch(Action::ToggleCompact);
        state
    }

    /// The demo's cached, linkless one-on-one, made due and selected.
    ///
    /// The change goes through the event store and the reducer, as a real cached fetch would:
    /// editing `alert.reminders` alone would make the reducer drop compact consent.
    fn cached_one_on_one_due(state: &mut State, title: &str) -> usize {
        let now = state.now;
        let event = state
            .events
            .iter_mut()
            .find(|event| event.id.starts_with("one-on-one"))
            .expect("the demo carries a cached, linkless meeting");
        assert!(event.from_cache && event.links.is_empty());
        event.start = now + chrono::Duration::minutes(2);
        event.end = now + chrono::Duration::minutes(32);
        event.title = title.to_string();
        state.refresh();
        state.surface = Surface::Alert;
        state.dispatch(Action::ToggleCompact);
        state
            .alert
            .reminders
            .iter()
            .position(|reminder| reminder.event.id.starts_with("one-on-one"))
            .expect("the cached meeting is due")
    }

    fn element(rt: &Runtime<State>, key: &str) -> ElementInfo {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element {key:?}"))
    }

    fn rect(rt: &Runtime<State>, key: &str) -> [f32; 4] {
        rt.presented(key)
            .unwrap_or_else(|| panic!("no presented element {key:?}"))
            .0
    }

    fn overlaps(first: [f32; 4], second: [f32; 4]) -> bool {
        first[0].max(second[0]) + 0.02 < (first[0] + first[2]).min(second[0] + second[2])
            && first[1].max(second[1]) + 0.02 < (first[1] + first[3]).min(second[1] + second[3])
    }

    /// The card is 470 x 304 pt: a control outside it, or under another control, is not an action.
    fn assert_reachable(rt: &Runtime<State>, key: &str, height: f32) {
        let (width, _) = rt.viewport();
        let (rect, opacity) = rt
            .presented(key)
            .unwrap_or_else(|| panic!("no presented element {key:?}"));
        let [x, y, w, h] = rect;
        assert!(opacity > 0.0, "{key} is transparent");
        assert!(
            x >= 0.0 && y >= 0.0 && x + w <= width + 0.02 && y + h <= height + 0.02,
            "{key} leaves the {width}x{height} card: {x:.1},{y:.1} {w:.1}x{h:.1}"
        );
    }

    #[test]
    fn a_cached_meeting_shows_the_stale_warning() {
        let mut rt = runtime(stale_compact_state());
        rt.frame(0.0);

        let warning = element(&rt, "compact-stale");
        assert_eq!(warning.text.as_deref(), Some(STALE));
        assert_eq!(warning.role, "status", "a screen reader hears the state");
        assert!(
            !warning.inert && warning.opacity > 0.0,
            "the warning is shown"
        );
        assert!(
            rt.accessibility_json().to_string().contains(STALE),
            "the stale state reaches the accessibility tree"
        );
    }

    #[test]
    fn a_live_meeting_set_has_no_stale_warning() {
        let state = compact_state();
        assert!(!state.alert.any_stale(), "the demo set is live");
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(
            rt.elements()
                .iter()
                .all(|element| element.key.as_deref() != Some("compact-stale")),
            "a live set says nothing about stale data"
        );
    }

    #[test]
    fn the_stale_warning_follows_the_selected_overlap_without_moving_the_controls() {
        let mut rt = runtime(stale_compact_state());
        assert!(rt.state.alert.count() > 1, "the demo raises overlaps");
        rt.frame(0.0);
        assert!(
            !element(&rt, "compact-stale").inert,
            "the cached meeting warns"
        );
        let warning_rect = rect(&rt, "compact-stale");
        let keys = [
            "alert-title",
            "compact-detail",
            "alert-join",
            "alert-snooze",
            "compact-timer",
            "compact-expand",
        ];
        let before: Vec<[f32; 2]> = keys
            .iter()
            .map(|key| [rect(&rt, key)[0], rect(&rt, key)[1]])
            .collect();

        crate::testkit::press(&mut rt, "alert-overlap-1");
        // Let the reserved notice fade out; the click has already made it inert.
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }

        assert_eq!(rt.state.alert.selected, 1);
        assert!(!rt.state.alert.selected_reminder().unwrap().event.from_cache);
        let warning = element(&rt, "compact-stale");
        assert!(warning.inert, "a live meeting does not carry the warning");
        assert!(warning.opacity < 0.01, "the warning has faded out");
        assert!(
            !rt.accessibility_json().to_string().contains(STALE),
            "hidden warning is not announced"
        );
        assert_eq!(
            rect(&rt, "compact-stale"),
            warning_rect,
            "the warning keeps its reserved place across the overlap set"
        );
        let after: Vec<[f32; 2]> = keys
            .iter()
            .map(|key| [rect(&rt, key)[0], rect(&rt, key)[1]])
            .collect();
        assert_eq!(before, after, "switching the meeting moved the card");
    }

    #[test]
    fn the_compact_chrome_speaks_german() {
        let mut rt = runtime(compact_state());
        rt.frame(0.0);

        for label in ["Meeting beitreten", "Später erinnern", "Vollbild"] {
            assert_eq!(
                rt.find_all_by_role("button", label).len(),
                1,
                "the card offers {label:?}"
            );
        }
        assert_eq!(
            rt.find_all_by_role("button", "Join meeting").len()
                + rt.find_all_by_role("button", "Snooze").len()
                + rt.find_all_by_role("button", "Full screen").len(),
            0,
            "no English control survives on the card"
        );
        let timer = element(&rt, "compact-timer");
        assert!(
            timer
                .text
                .as_deref()
                .is_some_and(|text| text.starts_with("Vollbild in ")),
            "the timer names the German action: {:?}",
            timer.text
        );
    }

    #[test]
    fn a_crowded_calendar_offers_german_stepping_controls() {
        let state = crowded_compact_state();
        assert!(
            state.alert.count() > 3,
            "the crowded card uses the stepping pair, not the pills"
        );
        let mut rt = runtime(state);
        rt.frame(0.0);

        for label in ["Vorheriges Meeting", "Nächstes Meeting"] {
            assert_eq!(
                rt.find_all_by_role("button", label).len(),
                1,
                "the crowded card offers {label:?}"
            );
        }
        assert!(
            rt.elements()
                .iter()
                .all(|element| element.text.as_deref() != Some("Previous meeting")),
            "no English stepping control survives"
        );
    }

    #[test]
    fn a_running_meeting_says_it_is_running_in_german() {
        let mut state = compact_state();
        let start = state
            .alert
            .selected_reminder()
            .expect("the alert has a selection")
            .event
            .start;
        state.now = start + chrono::Duration::seconds(30);
        let mut rt = runtime(state);
        rt.frame(0.0);

        let detail = element(&rt, "compact-detail");
        assert!(
            detail
                .text
                .as_deref()
                .is_some_and(|text| text.starts_with("Läuft · ")),
            "a running meeting says so in German: {:?}",
            detail.text
        );
    }

    #[test]
    fn a_cached_linkless_long_title_keeps_the_controls_reachable() {
        let mut state = compact_state();
        let index = cached_one_on_one_due(
            &mut state,
            "Quarterly cross-platform architecture and security review with the platform organisation",
        );
        state.dispatch(Action::SelectAlert(index));
        let count = state.alert.count();
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert_eq!(rt.state.alert.selected, index);
        assert!(rt.state.alert.selected_reminder().unwrap().event.from_cache);
        assert!(!rt.state.alert.selected_reminder().unwrap().event.has_link());
        let controls = [
            "alert-overlap-0",
            "alert-overlap-1",
            "alert-title",
            "compact-detail",
            "compact-stale",
            "alert-countdown",
            "alert-join",
            "alert-snooze",
            "compact-timer",
            "compact-expand",
        ];
        for key in controls {
            assert_reachable(&rt, key, 304.0);
        }
        for (position, first) in controls.iter().enumerate() {
            for second in &controls[position + 1..] {
                assert!(
                    !overlaps(rect(&rt, first), rect(&rt, second)),
                    "{first} overlaps {second}"
                );
            }
        }
        let title = rect(&rt, "alert-title");
        assert!(
            title[0] + title[2] <= 470.0 - 18.0 + 0.02,
            "the long title stays inside the card's padding"
        );

        assert_eq!(
            rt.find_all_by_role("button", "Termin öffnen").len(),
            1,
            "a linkless meeting keeps the honest open-event label"
        );
        crate::testkit::press(&mut rt, "alert-join");
        assert!(
            rt.state
                .effects
                .iter()
                .any(|effect| matches!(effect, Effect::OpenMeeting { url: None, .. })),
            "the linkless control opens the event without a link: {:?}",
            rt.state.effects
        );
        assert_eq!(
            rt.state.alert.count(),
            count,
            "join never dismisses a meeting"
        );

        crate::testkit::press(&mut rt, "compact-expand");
        assert!(!rt.state.alert.compact, "Vollbild stays reachable");
    }
}
