//! Headless surface and control tests.
//!
//! These drive the real Rune runtime: layout, paint, pointer routing, the reducer, and the
//! engine through `shield_engine::Scheduler`. No window, no display, synthetic state only.
//!
//! Controls are found by their accessible role and label, so a surface can be restyled or
//! rewritten without breaking the journey these tests lock.

use chrono::Duration;
use meeting_shield::demo;
use meeting_shield::state::{Action, AgendaCoverage, SettingsPane, State, Surface};
use meeting_shield::ui;
use rune::{Env, Runtime};

fn state(surface: Surface) -> State {
    if surface == Surface::Migration {
        return demo::migration_preview();
    }
    let mut state = demo::state();
    state.surface = surface;
    if surface == Surface::Fallback {
        state.show_fallback(demo::fallback());
    }
    state
}

fn runtime(surface: Surface, dark: bool) -> Runtime<State> {
    Runtime::new(
        state(surface),
        ui::app_view,
        surface.size(),
        Env::new(dark, 2.0),
    )
}

/// The meeting name the agenda's hero currently displays under its countdown.
fn hero_title(rt: &Runtime<State>) -> String {
    rt.elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some("next-title"))
        .and_then(|element| element.text)
        .expect("the hero names the meeting under its countdown")
}

#[test]
fn a_strip_press_does_not_follow_a_reused_stack_index() {
    let mut s = state(Surface::Alert);
    let a = s.alert.reminders[0].event.id.clone();
    let b = s.alert.reminders[1].event.id.clone();
    s.show_fallback(meeting_shield::state::FallbackState {
        event_id: Some(a),
        ..Default::default()
    });
    let mut rt = Runtime::new(
        s,
        ui::app_view,
        Surface::Fallback.size(),
        Env::new(true, 1.),
    );
    rt.frame(0.);
    let (x, y) = rt.find("fallback-dismiss-0").unwrap();
    rt.pointer_down(x, y);
    rt.update(|s, _| {
        s.fallbacks.clear();
        s.show_fallback(meeting_shield::state::FallbackState {
            event_id: Some(b.clone()),
            ..Default::default()
        });
    });
    rt.frame(1. / 60.);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
    assert!(rt.state.derived.due.contains(&b));
}

#[test]
fn compact_press_cannot_join_a_new_selection_before_release() {
    let mut s = state(Surface::Alert);
    s.dispatch(Action::ToggleCompact);
    let mut rt = Runtime::new(
        s,
        ui::app_view,
        meeting_shield::state::size::COMPACT,
        Env::new(true, 1.),
    );
    rt.frame(0.);
    let (x, y) = rt.find("alert-join").unwrap();
    rt.pointer_down(x, y);
    rt.update(|s, _| {
        s.dispatch(Action::SelectAlert(1));
    });
    rt.frame(1. / 60.);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
    assert!(
        !rt.state
            .effects
            .iter()
            .any(|e| matches!(e, meeting_shield::state::Effect::OpenMeeting { .. }))
    );
}

#[test]
fn an_old_browser_result_never_offers_dismiss_for_a_changed_meeting() {
    let mut s = state(Surface::Alert);
    let effects = s.dispatch(Action::Join);
    let report =
        meeting_shield::shell::run(&meeting_shield::shell::DemoServices::new(), &s, effects);
    let id = s.alert.reminders[0].event.id.clone();
    s.events
        .iter_mut()
        .find(|e| e.id == id)
        .unwrap()
        .title
        .push_str(" revised");
    s.refresh();
    meeting_shield::shell::apply_launch_results(&mut s, &report);
    assert!(s.fallbacks.is_empty());
    assert!(s.derived.due.contains(&id));
}

#[test]
fn stale_fallback_cannot_dismiss_or_reopen_a_changed_occurrence() {
    for action in [Action::FallbackDismiss, Action::FallbackOpenAgain] {
        let mut s = state(Surface::Alert);
        let id = s.alert.reminders[0].event.id.clone();
        s.show_fallback(meeting_shield::state::FallbackState {
            event_id: Some(id.clone()),
            ..Default::default()
        });
        s.events.iter_mut().find(|e| e.id == id).unwrap().room = Some("Different room".into());
        s.refresh();
        assert!(s.dispatch(action).is_empty());
        assert!(s.derived.due.contains(&id));
    }
}

#[test]
fn confirmation_survives_only_unchanged_material_and_is_consumed_once() {
    let mut s = state(Surface::Alert);
    let id = s.alert.reminders[0].event.id.clone();
    s.dispatch(Action::ToggleCompact);
    s.dispatch(Action::RequestDismiss);
    s.events.reverse();
    for event in &mut s.events {
        event.from_cache = !event.from_cache;
    }
    s.refresh();
    assert!(s.alert.compact && s.alert.confirming_dismiss);
    s.dispatch(Action::ConfirmDismiss);
    assert!(!s.derived.due.contains(&id));
    assert_eq!(s.alert.count(), 1);
    assert!(s.dispatch(Action::ConfirmDismiss).is_empty());
    assert_eq!(s.alert.count(), 1);
}

#[test]
fn compact_never_covers_a_newly_due_occurrence() {
    for keep_first in [true, false] {
        let mut s = state(Surface::Alert);
        let first = s.alert.reminders[0].event.clone();
        let mut second = s.alert.reminders[1].event.clone();
        second.start = first.start + Duration::seconds(30);
        s.events = vec![first.clone(), second.clone()];
        s.refresh();
        assert_eq!(s.alert.count(), 1);
        s.dispatch(Action::ToggleCompact);
        assert!(s.alert.compact);
        if !keep_first {
            s.events.remove(0);
        }
        s.now += Duration::seconds(31);
        s.refresh();
        assert!(s.derived.due.contains(&second.id));
        assert!(
            !s.alert.compact && s.alert.compact_until.is_none(),
            "compact leaked to a new reminder (first remains: {keep_first})"
        );
    }
}

#[test]
fn dismissal_and_snooze_choices_never_transfer_to_a_replacement() {
    for change in ["removed", "room", "retitle", "selection", "link", "origin"] {
        let mut s = state(Surface::Alert);
        let id = s.alert.reminders[0].event.id.clone();
        s.dispatch(Action::ToggleSnoozes);
        s.dispatch(Action::RequestDismiss);
        assert!(s.alert.confirming_dismiss);
        let event = s.events.iter_mut().find(|e| e.id == id).unwrap();
        match change {
            "removed" => s.events.retain(|e| e.id != id),
            "room" => event.room = Some("Other room".into()),
            "retitle" => event.title.push_str(" revised"),
            "selection" => {
                s.dispatch(Action::SelectAlert(1));
            }
            "link" => event.links.clear(),
            _ => event.original_start = Some(event.start.timestamp()),
        }
        s.refresh();
        let due = s.derived.due.clone();
        assert!(!due.is_empty());
        assert!(
            !s.alert.confirming_dismiss && !s.alert.show_snoozes,
            "transferred after {change}"
        );
        assert!(s.dispatch(Action::ConfirmDismiss).is_empty());
        assert_eq!(s.derived.due, due);
    }
}

#[test]
fn demo_agenda_coverage_is_confirmed_until_calendar_selection_changes() {
    assert_eq!(State::default().agenda_coverage(), AgendaCoverage::Unknown);
    let mut s = demo::state();
    assert_eq!(s.agenda_coverage(), AgendaCoverage::Complete);
    s.dispatch(Action::SetCalendarDisplay {
        calendar: s.calendar_scope(&s.calendars[0]),
        mode: meeting_shield::state::DisplayMode::Off,
    });
    assert_eq!(s.agenda_coverage(), AgendaCoverage::Unknown);
}

#[test]
fn wide_shield_timeline_selects_only_active_alarms() {
    let mut rt = Runtime::new(
        demo::timeline(),
        ui::app_view,
        (1440., 900.),
        Env::new(true, 1.),
    );
    rt.frame(0.);
    let ([x, y, w, h], _) = rt.presented("alert-day-panel").expect("day timeline");
    assert_eq!(w, 340.);
    assert!((x + w / 2. - 1440. * 0.81).abs() <= 1.);
    assert!((h - 640.).abs() <= 1. && (y + h / 2. - 450.).abs() <= 1.);
    for key in ["orbit", "alert-countdown"] {
        let ([left, _, width, _], _) = rt.presented(key).unwrap();
        assert!((left + width / 2. - 720.).abs() <= 1., "{key}");
    }
    assert!(rt.find("day-now").is_some());
    assert!(rt.find("alert-switcher").is_none());
    let due = rt.state.derived.due.clone();
    assert_eq!(due.len(), 2);
    for (id, title) in [(&due[1], "Projektstart"), (&due[0], "Designrunde")] {
        let target = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.path.contains("/alert-day-panel/")
                    && e.role == "button"
                    && e.focusable
                    && e.label
                        .as_deref()
                        .is_some_and(|label| label.contains(title))
            })
            .expect("active row names its destination");
        rt.click(target.key.as_deref().unwrap());
        rt.frame(0.);
        assert_eq!(rt.state.alert.selected_reminder().unwrap().event.id, *id);
        assert_eq!(rt.state.derived.due, due);
        assert!(rt.state.effects.is_empty());
    }
    rt.update(|s, _| s.settings.show_event_titles = false);
    rt.frame(0.);
    let tree = rt.accessibility_json().to_string();
    for event in &rt.state.events {
        assert!(
            !tree.contains(&event.title),
            "private title in accessibility tree"
        );
        assert!(!rt.elements().iter().any(|e| {
            e.text
                .as_deref()
                .is_some_and(|text| text.contains(&event.title))
        }));
    }
}

#[test]
fn wide_shield_without_a_fetch_window_keeps_the_unknown_notice() {
    let state = state(Surface::Alert);
    assert_eq!(
        state.day_coverage(state.now.date_naive()),
        AgendaCoverage::Unknown
    );
    let mut rt = Runtime::new(state, ui::app_view, (1440., 900.), Env::new(true, 1.));
    rt.frame(0.);
    assert!(rt.elements().iter().any(|e| {
        e.path.contains("/alert-day-panel/")
            && e.text.as_deref() == Some("Kalenderdaten nicht bestätigt")
    }));
}

#[test]
fn full_day_fixture_includes_past_and_overlapping_non_alert_meetings() {
    let state = demo::timeline();
    assert_eq!(
        state.day_coverage(state.now.date_naive()),
        AgendaCoverage::Complete
    );
    assert!(state.events.iter().any(|e| e.end < state.now));
    let passive: Vec<_> = state
        .events
        .iter()
        .filter(|e| e.calendar_id == demo::FOCUS_CALENDAR)
        .collect();
    assert!(passive.iter().any(|a| passive.iter().any(|b| {
        a.id != b.id
            && a.start > state.now
            && b.start > state.now
            && a.start < b.end
            && b.start < a.end
    })));
    assert_eq!(state.alert.count(), 2);
}

#[test]
fn full_screen_overlap_navigation_names_the_destination_and_preserves_both_alerts() {
    let mut rt = runtime(Surface::Alert, true);
    rt.frame(0.);
    assert!(rt.find("alert-day-panel").is_none());
    let due = rt.state.derived.due.clone();
    assert_eq!(due.len(), 2);
    for (action, destination, count) in [
        ("Nächster Termin: Projektstart", "Projektstart", "2 von 2"),
        ("Vorheriger Termin: Designrunde", "Designrunde", "1 von 2"),
    ] {
        rt.click_by_role("button", action);
        rt.frame(0.);
        for (key, value) in [("alert-title", destination), ("alert-overlap-count", count)] {
            assert!(
                rt.elements()
                    .iter()
                    .any(|e| { e.key.as_deref() == Some(key) && e.text.as_deref() == Some(value) }),
                "{key} must display {value}"
            );
        }
        assert_eq!(rt.state.derived.due, due);
        assert!(rt.state.effects.is_empty());
    }
}

#[test]
fn full_screen_overlap_navigation_respects_privacy_and_disappears_for_one_meeting() {
    let mut rt = runtime(Surface::Alert, true);
    rt.update(|s, _| s.settings.show_event_titles = false);
    rt.frame(0.);
    for (key, direction) in [
        ("alert-overlap-prev", "Vorheriger Termin"),
        ("alert-overlap-next", "Nächster Termin"),
    ] {
        let control = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .expect("navigation button");
        let label = control.label.unwrap();
        assert_eq!(label, format!("{direction}: Termin 2"));
    }
    let tree = rt.accessibility_json().to_string();
    assert!(!tree.contains("Projektstart") && !tree.contains("Designrunde"));
    rt.click("alert-snooze");
    for _ in 0..30 {
        rt.frame(1. / 60.);
    }
    assert_eq!(rt.state.alert.count(), 1);
    assert!(!rt.elements().iter().any(|e| {
        e.key
            .as_deref()
            .is_some_and(|key| key == "alert-switcher" || key.starts_with("alert-overlap-"))
    }));
}

#[test]
fn a_hold_in_progress_cannot_dismiss_a_replacement() {
    let mut rt = runtime(Surface::Alert, true);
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
            .push_str(" revised");
        s.refresh();
    });
    for _ in 0..195 {
        rt.frame(1. / 60.);
    }
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
    assert_eq!(rt.state.alert.count(), 2);
    assert!(!rt.state.alert.confirming_dismiss);
}

#[test]
fn compact_linkless_meeting_keeps_open_event() {
    let mut s = state(Surface::Alert);
    for event in &mut s.events {
        event.links.clear();
    }
    // Apply the material change before asking to compact this new set.
    s.refresh();
    s.dispatch(Action::ToggleCompact);
    assert!(s.alert.compact);
    let mut rt = Runtime::new(
        s,
        ui::app_view,
        meeting_shield::state::size::COMPACT,
        Env::new(true, 1.),
    );
    rt.frame(0.);
    assert_eq!(rt.find_all_by_role("button", "Termin öffnen").len(), 1);
    rt.click("alert-join");
    rt.frame(0.);
    assert!(rt.state.effects.iter().any(|e| matches!(
        e,
        meeting_shield::state::Effect::OpenMeeting { url: None, .. }
    )));
    assert!(!rt.state.alert.is_empty());
}

#[test]
fn compact_identifies_the_selected_meeting_and_distinguishes_elapsed_time() {
    let mut s = state(Surface::Alert);
    s.now = s.alert.reminders[1].event.start + Duration::seconds(11);
    s.dispatch(Action::ToggleCompact);
    s.dispatch(Action::SelectAlert(1));
    let mut rt = Runtime::new(
        s,
        ui::app_view,
        meeting_shield::state::size::COMPACT,
        Env::new(true, 1.),
    );
    rt.frame(0.);
    assert!(rt.elements().iter().any(
        |e| e.key.as_deref() == Some("alert-countdown") && e.text.as_deref() == Some("<1 Min.")
    ));
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|s| s.contains("Läuft")))
    );
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.key.as_deref() == Some("alert-overlap-1") && e.role == "tab")
    );
    for key in [
        "alert-overlap-0",
        "alert-overlap-1",
        "alert-title",
        "alert-countdown",
        "alert-join",
        "compact-expand",
    ] {
        let [x, y, w, h] = rt.presented(key).unwrap().0;
        assert!(
            x >= 0. && y >= 0. && x + w <= 470. && y + h <= 304.,
            "{key} is clipped"
        );
    }
}

#[test]
fn compact_selects_the_join_target_without_dismissing_an_overlap() {
    let mut rt = runtime(Surface::Alert, true);
    rt.frame(0.);
    let due = rt.state.derived.due.clone();
    rt.click("alert-compact");
    rt.frame(0.);
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.key.as_deref() == Some("compact-panel"))
    );
    rt.click("alert-overlap-1");
    rt.frame(0.);
    rt.click("alert-join");
    rt.frame(0.);
    assert!(rt.state.effects.iter().any(|effect| matches!(effect,
        meeting_shield::state::Effect::OpenMeeting { event_id, .. } if event_id == &due[1])));
    assert_eq!(rt.state.derived.due, due);
    rt.click("compact-expand");
    rt.frame(1. / 60.);
    assert!(!rt.state.alert.compact, "{:?}", rt.state.last_action());
    assert_eq!(rt.state.alert.selected, 1);
    assert!(
        rt.find("alert-compact").is_some(),
        "full-screen actions return"
    );
}

#[test]
fn compact_agenda_hides_sources_until_interaction() {
    let mut rt = Runtime::new(
        demo::normal_agenda(),
        ui::app_view,
        Surface::Agenda.size(),
        Env::new(true, 2.),
    );
    rt.frame(0.);
    assert_eq!(rt.viewport(), (340., 480.));
    assert_eq!(hero_title(&rt), "Designrunde");
    let due = rt.state.derived.due.clone();
    assert_eq!(due.len(), 2);
    assert!(rt.state.events.iter().all(|e| !e.from_cache));
    assert_eq!(rt.state.agenda_coverage(), AgendaCoverage::Complete);
    assert!(rt.find("status-warning").is_none());
    for node in rt.elements() {
        if let Some(text) = node.text {
            for detail in ["@", "Google Meet", "Zoom", "Team", "Projekte", "Familie"] {
                assert!(!text.contains(detail), "unexpected agenda detail: {text}");
            }
        }
    }
    rt.click("next-info");
    rt.frame(0.);
    assert!(rt.elements().iter().any(|e| {
        e.key.as_deref() == Some("next-source")
            && e.text
                .as_deref()
                .is_some_and(|s| s.contains("studio@example.com · Team"))
    }));
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|s| s.contains("Google Meet")))
    );
    rt.click("next-info");
    rt.frame(0.);
    assert!(rt.find("next-source").is_none());
    assert_eq!(rt.state.derived.due, due);
    assert!(rt.state.effects.is_empty());
}

#[test]
fn compact_agenda_stale_data_keeps_both_reminders_and_hides_warning_copy() {
    let mut rt = Runtime::new(
        demo::stale_agenda(),
        ui::app_view,
        Surface::Agenda.size(),
        Env::new(false, 2.),
    );
    rt.frame(0.);
    assert_eq!(rt.state.agenda_coverage(), AgendaCoverage::Partial);
    assert!(rt.state.events.iter().all(|e| e.from_cache));
    assert_eq!(rt.state.alert.count(), 2);
    assert_eq!(hero_title(&rt), "Designrunde");
    assert!(rt.find("next-join").is_some());
    assert!(rt.find("agenda-count").is_none());
    assert!(rt.find("next-empty").is_none());
    for node in rt.elements() {
        let text = node.text.unwrap_or_default();
        assert!(
            !text.contains("veraltet") && !text.contains("unvollständig") && !text.contains('@'),
            "{text}"
        );
    }
    let due = rt.state.derived.due.clone();
    rt.click_by_role("button", "Status und Hinweise");
    rt.frame(0.);
    assert!(rt.find("status-details").is_some());
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.key.as_deref() == Some("status-stale"))
    );
    assert_eq!(rt.state.derived.due, due);
    assert!(rt.state.effects.is_empty());
}

#[test]
fn expanded_agenda_warning_keeps_both_remedies_and_join_in_view() {
    let mut state = demo::stale_agenda();
    state.warnings.status = Some(
        "2 calendar accounts could not be refreshed. Saved meetings are shown where available."
            .into(),
    );
    state.warnings.notification =
        Some("Notifications are turned off for Meeting Shield in System Settings.".into());
    let mut rt = Runtime::new(state, ui::app_view, (340., 480.), Env::new(true, 1.));
    rt.frame(0.);
    assert!(rt.find("status-details").is_none());
    rt.click("status-warning");
    for _ in 0..60 {
        rt.frame(1. / 60.);
    }
    assert!(rt.find("status-details").is_some());
    assert_eq!(hero_title(&rt), "Designrunde");
    let elements = rt.elements();
    for key in [
        "next-title",
        "next-detail",
        "next-join",
        "status-error-settings",
        "status-notification-settings",
    ] {
        let node = elements
            .iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing {key}"));
        assert!(node.rect[2] > 0. && node.rect[3] > 0.);
        assert_eq!(node.visible, node.rect, "{key} is clipped");
        if !matches!(key, "next-title" | "next-detail") {
            assert_eq!(node.role, "button");
            assert!(node.focusable && !node.disabled && !node.inert, "{key}");
        }
    }
    assert!(rt.state.effects.is_empty());
}

#[test]
fn compact_agenda_footer_icons_explain_their_actions_on_hover() {
    let mut rt = runtime(Surface::Agenda, true);
    rt.frame(0.);
    for (key, label) in [
        ("open-settings", "Einstellungen"),
        ("presentation-mode", "Präsentationsmodus"),
        ("health-toggle", "Schutzdetails"),
        ("new-event", "Neuer Termin"),
        ("agenda-refresh", "Aktualisieren"),
    ] {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
        rt.pointer_move(x, y);
        for _ in 0..75 {
            rt.frame(1. / 60.);
        }
        assert_eq!(
            rt.help_tooltip().map(|(text, _)| text),
            Some(label),
            "{key}"
        );
        assert!(rt.state.effects.is_empty());
    }
}

#[test]
fn the_next_join_sits_inline_to_the_right_of_the_next_title() {
    let mut rt = runtime(Surface::Agenda, true);
    rt.frame(0.0);
    let (title, _) = rt
        .presented("next-title")
        .expect("the hero names the next meeting");
    let (join, opacity) = rt
        .presented("next-join")
        .expect("a linked next meeting offers Beitreten");
    let [tx, ty, tw, th] = title;
    let [jx, jy, jw, jh] = join;
    assert!(
        tw > 0.0 && th > 0.0 && jw > 0.0 && jh > 0.0,
        "both controls are laid out: title {title:?}, join {join:?}"
    );
    assert!(opacity > 0.0, "Beitreten is painted");
    assert!(
        jx >= tx + tw,
        "Beitreten starts where the title ends, not below it: join x {jx}, title end {}",
        tx + tw
    );
    assert!(
        jy < ty + th && jy + jh > ty,
        "Beitreten shares the title's line: title y {ty}..{}, join y {jy}..{}",
        ty + th,
        jy + jh
    );
    let (width, _) = rt.viewport();
    assert!(
        tx >= 0.0 && jx + jw <= width,
        "the inline pair stays inside the popover: title {title:?}, join {join:?}, width {width}"
    );
}

#[test]
fn beitreten_opens_the_meeting_the_hero_displays() {
    let mut rt = runtime(Surface::Agenda, true);
    rt.frame(0.0);
    let next = rt
        .state
        .next_event()
        .expect("the demo has a next meeting")
        .clone();
    let group: Vec<(String, String)> = rt
        .state
        .agenda()
        .into_iter()
        .filter(|event| event.start == next.start)
        .map(|event| (event.id.clone(), event.title.clone()))
        .collect();
    assert_eq!(
        group
            .iter()
            .map(|(_, title)| title.as_str())
            .collect::<Vec<_>>(),
        ["Designrunde", "Projektstart"],
        "the demo starts Designrunde and Projektstart together"
    );

    rt.click("next-switch-1");
    rt.frame(0.0);
    assert_eq!(
        hero_title(&rt),
        "Projektstart",
        "the chip moves the dial to the second meeting"
    );

    rt.click_by_role("button", "Beitreten");
    rt.frame(0.0);
    let opened: Vec<&str> = rt
        .state
        .effects
        .iter()
        .filter_map(|effect| match effect {
            meeting_shield::state::Effect::OpenMeeting { event_id, .. } => Some(event_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        opened,
        vec![group[1].0.as_str()],
        "Beitreten opens the meeting the hero displays"
    );
    assert!(
        !opened.contains(&group[0].0.as_str()),
        "and never the meeting it replaced"
    );
}

#[test]
fn a_join_press_cannot_follow_a_changed_hero_selection() {
    let mut rt = runtime(Surface::Agenda, true);
    rt.frame(0.0);
    let next = rt
        .state
        .next_event()
        .expect("the demo has a next meeting")
        .clone();
    let other = rt
        .state
        .agenda()
        .into_iter()
        .find(|event| event.start == next.start && event.id != next.id)
        .expect("the demo starts two meetings together")
        .id
        .clone();
    let (x, y) = rt.find("next-join").expect("Beitreten is mounted");
    rt.pointer_down(x, y);
    rt.update(|s, _| {
        s.dispatch(Action::SelectNext(other.clone()));
    });
    rt.frame(1. / 60.);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
    assert!(
        !rt.state.effects.iter().any(|effect| matches!(effect,
            meeting_shield::state::Effect::OpenMeeting { event_id, .. } if event_id == &other)),
        "a press that began on the displayed meeting cannot retarget to {other}: {:?}",
        rt.state.effects
    );
}

#[test]
fn joining_waits_for_a_browser_result_before_changing_any_alert() {
    let mut rt = runtime(Surface::Alert, true);
    rt.frame(0.0);
    let before = rt.state.derived.due.clone();
    assert!(before.len() > 1);
    rt.click("alert-join");
    rt.frame(0.0);
    rt.state.refresh();
    assert_eq!(rt.state.derived.due, before);
    assert!(
        !rt.state
            .effects
            .contains(&meeting_shield::state::Effect::SaveReminders)
    );
}

#[test]
fn muted_occurrence_survives_a_changed_title_without_suppressing_an_overlap() {
    let mut rt = runtime(Surface::Alert, true);
    rt.frame(0.0);
    let target = rt.state.alert.selected_reminder().unwrap().event.id.clone();
    let mut expected = rt.state.derived.due.clone();
    expected.retain(|id| id != &target);
    assert!(!expected.is_empty());
    rt.click("alert-mute");
    rt.frame(0.0);
    rt.state
        .events
        .iter_mut()
        .find(|e| e.id == target)
        .unwrap()
        .title
        .push_str(" changed");
    rt.state.refresh();
    assert_eq!(rt.state.derived.due, expected);
    assert!(!rt.state.can_alert_again(rt.state.event(&target).unwrap()));
}

#[test]
fn every_surface_paints_in_both_appearances() {
    for surface in Surface::ALL {
        for dark in [true, false] {
            let mut rt = runtime(surface, dark);
            rt.frame(0.0);
            assert!(
                rt.presented("surface").is_some(),
                "{surface:?} (dark: {dark}) rendered its root"
            );
            let painted = rt
                .elements()
                .into_iter()
                .filter(|element| element.rect[2] > 0.0 && element.rect[3] > 0.0)
                .count();
            assert!(
                painted > 3,
                "{surface:?} (dark: {dark}) painted {painted} elements"
            );
        }
    }
}

#[test]
fn the_alert_surface_shows_the_countdown_and_the_meeting() {
    let mut rt = runtime(Surface::Alert, true);
    rt.frame(0.0);
    let title = rt
        .find("alert-title")
        .or_else(|| rt.find("surface"))
        .expect("the alert has a laid-out tree");
    assert!(title.0 > 0.0 || title.1 > 0.0);
    let tree = rt.accessibility_tree();
    let labels: Vec<String> = tree
        .nodes
        .iter()
        .filter_map(|(_, node)| node.label().map(str::to_owned))
        .collect();
    assert!(
        labels.iter().any(|label| label.contains("Designrunde")),
        "the meeting title reaches the accessibility tree: {labels:?}"
    );
}

#[test]
fn the_settings_pane_switches_when_its_tab_is_clicked() {
    let mut rt = runtime(Surface::Settings, true);
    rt.frame(0.0);
    assert_eq!(rt.state.pane, SettingsPane::Calendars);
    rt.click_by_role("tab", "Erinnerungen");
    rt.frame(0.0);
    assert_eq!(rt.state.pane, SettingsPane::Alerts);
    rt.click_by_role("tab", "Allgemein");
    rt.frame(0.0);
    assert_eq!(rt.state.pane, SettingsPane::General);
}

#[test]
fn the_personal_calendar_details_keep_the_german_mode_and_lead_controls_readable() {
    let mut rt = runtime(Surface::Settings, true);
    rt.frame(0.0);
    assert_eq!(rt.state.pane, SettingsPane::Calendars);
    let personal = rt.state.calendar(demo::PERSONAL_CALENDAR).unwrap();
    assert_eq!(personal.account_id, demo::PERSONAL_ACCOUNT);
    let selector = rt.state.calendar_selector(personal);
    let options = format!("calendar-{selector}-options");
    assert!(
        rt.find(&options).is_some(),
        "the personal calendar needs its details control before its mode and lead choices are reachable"
    );
    rt.click(&options);
    rt.frame(0.0);

    let (pane_width, pane_height) = rt.viewport();
    for (suffix, label, minimum) in [
        ("mode-0", "Erinnerungen & Agenda", 110.0),
        ("mode-1", "Nur Agenda", 95.0),
        ("lead-0", "Standard", 65.0),
    ] {
        let key = format!("calendar-{selector}-{suffix}");
        let (rect, opacity) = rt.presented(&key).unwrap_or_else(|| {
            panic!("{key} is not painted behind the calendar's details control")
        });
        let [x, y, width, height] = rect;
        assert!(opacity > 0.0, "{key} is transparent");
        assert!(width > 0.0 && height > 0.0, "{key} is laid out: {rect:?}");
        assert!(
            width >= minimum,
            "{key} is {width} pt wide, below the {minimum} pt minimum"
        );
        assert!(
            x >= 0.0 && y >= 0.0 && x + width <= pane_width && y + height <= pane_height,
            "{key} leaves the settings pane: {rect:?} in {pane_width} pt"
        );
        let matches = rt.find_all_by_role("radio", label);
        assert_eq!(matches.len(), 1, "{label:?} must name exactly one choice");
        assert_eq!(matches[0].key.as_deref(), Some(key.as_str()));
        assert!(matches[0].focusable, "{key} must take keyboard focus");
    }
    assert_eq!(
        rt.find_all_by_role("radio", "Alerts & agenda").len(),
        0,
        "no English mode label survives"
    );
}

#[test]
fn the_agenda_opens_settings() {
    let mut rt = runtime(Surface::Agenda, true);
    rt.frame(0.0);
    assert_eq!(rt.state.surface, Surface::Agenda);
    rt.click_by_role("button", "Einstellungen");
    rt.frame(0.0);
    assert_eq!(rt.state.surface, Surface::Settings);
}

#[test]
fn snoozing_from_the_alert_goes_through_the_scheduler() {
    let mut rt = runtime(Surface::Alert, true);
    rt.frame(0.0);
    let default = meeting_shield::state::Settings::default().default_snooze;
    assert_eq!(default, 60);
    assert_eq!(rt.state.settings.default_snooze, default);
    assert!(
        rt.elements()
            .iter()
            .any(|e| { e.path.contains("/alert-snooze/") && e.text.as_deref() == Some("1 Min.") })
    );
    let before: Vec<String> = rt.state.derived.due.clone();
    assert!(!before.is_empty(), "the demo opens with a due meeting");
    let meeting = rt.state.due()[0].id.clone();

    rt.click_by_role("button", "Snooze");
    rt.frame(0.0);

    assert!(
        !rt.state.derived.due.contains(&meeting),
        "the scheduler no longer reports the snoozed meeting as due"
    );
    assert!(
        rt.state.derived.next_action_at.is_some(),
        "the scheduler armed the next wake"
    );
    let now = rt.state.now;
    rt.state.advance(now + Duration::seconds(59));
    assert!(!rt.state.derived.due.contains(&meeting));
    rt.state.advance(now + Duration::seconds(60));
    assert!(rt.state.derived.due.contains(&meeting));
}

#[test]
fn dismissing_from_the_alert_closes_it_and_closes_the_window() {
    let mut rt = runtime(Surface::Alert, true);
    rt.frame(0.0);
    let count = rt.state.alert.count();
    assert!(count > 0);

    for remaining in (1..=count).rev() {
        // A short pointer press cancels the hold. Accessibility activation asks first.
        rt.click_by_role("button", "Erinnerung stoppen");
        rt.frame(0.0);
        assert!(!rt.state.alert.confirming_dismiss);
        assert_eq!(rt.state.alert.count(), remaining);
        assert!(rt.accessibility_action(
            "alert-dismiss-hold",
            rune::rune_a11y::Action::Click,
            None
        ));
        rt.frame(0.0);
        assert!(rt.state.alert.confirming_dismiss);
        assert_eq!(rt.state.alert.count(), remaining);
        rt.click("dismissal-confirm");
        rt.frame(0.0);
        assert_eq!(rt.state.alert.count(), remaining - 1);
    }

    assert!(rt.state.alert.is_empty(), "every meeting was dismissed");
    assert_eq!(rt.state.surface, Surface::Agenda);
}

#[test]
fn a_snoozed_meeting_returns_when_the_snooze_expires() {
    let mut state = demo::state();
    state.settings.default_snooze = 120;
    let meeting = state.alert.selected_reminder().unwrap().event.clone();
    state.dispatch(Action::Snooze(None));
    assert!(!state.derived.due.contains(&meeting.id));

    // Two minutes on, the two-minute snooze is due again.
    state.advance(state.now + Duration::minutes(2) + Duration::seconds(1));
    assert!(
        state.derived.due.contains(&meeting.id),
        "the scheduler brings the meeting back at its snooze time"
    );
}

#[test]
fn a_dismissed_meeting_stays_gone_across_frames_and_minutes() {
    let mut state = demo::state();
    let meeting = state.alert.selected_reminder().unwrap().event.clone();
    state.dispatch(Action::RequestDismiss);
    state.dispatch(Action::ConfirmDismiss);
    assert!(!state.derived.due.contains(&meeting.id));

    for minute in 1..4 {
        state.advance(state.now + Duration::minutes(minute));
        assert!(
            !state.derived.due.contains(&meeting.id),
            "dismissal survives minute {minute}"
        );
    }
}

#[test]
fn the_fallback_strip_opens_the_meeting_again() {
    let mut rt = runtime(Surface::Fallback, true);
    rt.frame(0.0);
    assert_eq!(rt.state.fallbacks.len(), 1);
    rt.click_by_role("button", "Erneut öffnen");
    rt.frame(0.0);
    let last = rt.state.last_action().cloned();
    assert_eq!(last, Some(Action::FallbackOpenAgainAt(0)));
}

#[test]
fn the_engine_filters_a_calendar_out_of_the_agenda_from_settings() {
    let mut state = demo::state();
    let calendar = state.calendar_scope(&state.calendars[0]);
    let before = state.agenda().len();
    state.dispatch(Action::SetCalendarDisplay {
        calendar,
        mode: meeting_shield::state::DisplayMode::Off,
    });
    assert!(state.agenda().len() < before);
}
