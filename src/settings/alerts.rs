//! Alerts pane: when a meeting warns, and what it does — in the Orbit column.
//!
//! Two flat groups under their own headings: "Zeitpunkt" (lead time, snooze) and "Hinweise"
//! (sound, its repeat, presentation mode, the wake grace). Durations are native pickers over the
//! whole range the app schedules, so no chosen time is lost; the booleans stay one-press rows.
//! Every control dispatches one [`Action`].
//!
//! The pane is its own scroll page: the supplied column is 512 pt wide and about 434 pt tall, and
//! a banner (the notification warning) pushes the groups down instead of clipping them.

use rune::tok::{space, type_};
use rune::{El, col, text};

use crate::state::{Action, DURATION_STEP, LEAD_RANGE, SNOOZE_RANGE, State};

use super::controls::{Tok, card, picker, scroll_page, section, switch_row};

pub(crate) fn view(state: &State, p: Tok) -> El {
    let mut pane = col().key("alerts-pane").w_full().gap(space::S6);
    if let Some(warning) = &state.warnings.notification {
        pane = pane.child(
            text(warning.clone())
                .key("notification-warning")
                .font(type_::BODY)
                .color(p.accent)
                .wrap()
                .px(space::S3)
                .py(space::S2),
        );
    }
    pane = pane.child(timing(state, p)).child(hints(state, p));
    scroll_page([pane])
}

fn timing(state: &State, p: Tok) -> El {
    let (lead_value, lead_options) =
        duration_picker(LEAD_RANGE, state.settings.default_lead, Action::SetLead);
    let (snooze_value, snooze_options) = duration_picker(
        SNOOZE_RANGE,
        state.settings.default_snooze,
        Action::SetSnooze,
    );
    section(
        p,
        "timing",
        "Zeitpunkt",
        [card(
            p,
            "timing-card",
            [
                picker(p, "lead-picker", "Vorlauf", &lead_value, lead_options),
                picker(
                    p,
                    "snooze-picker",
                    "Aufschub",
                    &snooze_value,
                    snooze_options,
                ),
            ],
        )],
    )
}

fn hints(state: &State, p: Tok) -> El {
    let sound = state.settings.sound_enabled;
    let mut rows = vec![picker(
        p,
        "sound-picker",
        "Ton",
        if !sound {
            "Aus"
        } else if state.settings.sound_pulse {
            "Impuls"
        } else {
            "Glocke"
        },
        vec![
            ("Glocke".to_string(), Action::SetSoundPulse(false)),
            ("Impuls".to_string(), Action::SetSoundPulse(true)),
            ("Aus".to_string(), Action::SetSound(false)),
        ],
    )];
    if sound {
        // Without the sound there is no repeat to choose, so the row goes with the sound.
        rows.push(picker(
            p,
            "urgent-picker",
            "Wiederholung",
            match state.settings.sound_repeat_seconds {
                _ if !state.settings.urgent_repeat_sound => "Aus",
                Some(15) => "Alle 15 Sekunden",
                Some(30) => "Alle 30 Sekunden",
                _ => "Vor dem Start",
            },
            vec![
                ("Aus".to_string(), Action::SetUrgentRepeatSound(false)),
                (
                    "Alle 15 Sekunden".into(),
                    Action::SetSoundRepeatSeconds(Some(15)),
                ),
                (
                    "Alle 30 Sekunden".into(),
                    Action::SetSoundRepeatSeconds(Some(30)),
                ),
                (
                    "Vor dem Start".to_string(),
                    Action::SetSoundRepeatSeconds(None),
                ),
            ],
        ));
    }
    rows.push(switch_row(
        p,
        "presentation-switch",
        "Präsentationsmodus",
        None,
        state.settings.presentation_default,
        Action::SetPresentationDefault,
    ));
    rows.push(switch_row(
        p,
        "wake-switch",
        "Nach dem Aufwachen",
        None,
        state.settings.wake_grace,
        Action::SetWakeGrace,
    ));
    section(p, "hints", "Hinweise", [card(p, "hints-card", rows)])
}

/// A duration as the picker says it: "30 Sekunden", "1 Minute", "2 Minuten", "2 min 30 s".
fn duration(seconds: i64) -> String {
    if seconds < 60 {
        format!("{seconds} Sekunden")
    } else if seconds % 60 == 0 {
        let minutes = seconds / 60;
        if minutes == 1 {
            "1 Minute".to_string()
        } else {
            format!("{minutes} Minuten")
        }
    } else {
        format!("{} min {} s", seconds / 60, seconds % 60)
    }
}

/// The picker's current value and its options.
///
/// Every value the app can schedule is offered, in 30-second steps over the whole range, so the
/// picker replaces the old slider without losing a time. A stored value outside that grid (an
/// older build's data) is appended as its own option: the picker never hides the real setting.
fn duration_picker(
    range: (i64, i64),
    current: i64,
    action: fn(i64) -> Action,
) -> (String, Vec<(String, Action)>) {
    let (low, high) = range;
    let mut options: Vec<(String, Action)> = Vec::new();
    let mut seconds = low;
    while seconds <= high {
        options.push((duration(seconds), action(seconds)));
        seconds += DURATION_STEP;
    }
    let value = duration(current);
    if !options.iter().any(|(label, _)| *label == value) {
        options.push((value.clone(), action(current)));
    }
    (value, options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{SettingsPane, Surface};
    use rune::{ElementInfo, Env, PopupEntry, PopupMenu, Runtime};

    /// The window the design gives the settings sheet.
    const WINDOW: (f32, f32) = (800.0, 560.0);
    /// The column the shell supplies below the pane heading.
    const COLUMN: f32 = 512.0;
    const HEIGHT: f32 = 434.0;

    /// The German duration wording the pickers show, spelled out here so a test states the
    /// expected wording instead of repeating the view's helper.
    fn german(seconds: i64) -> String {
        if seconds < 60 {
            format!("{seconds} Sekunden")
        } else if seconds % 60 == 0 {
            let minutes = seconds / 60;
            if minutes == 1 {
                "1 Minute".to_string()
            } else {
                format!("{minutes} Minuten")
            }
        } else {
            format!("{} min {} s", seconds / 60, seconds % 60)
        }
    }

    fn runtime(state: State) -> Runtime<State> {
        let mut state = state;
        state.surface = Surface::Settings;
        state.pane = SettingsPane::Alerts;
        Runtime::new(state, crate::ui::app_view, WINDOW, Env::new(true, 1.0))
    }

    fn info(rt: &Runtime<State>, key: &str) -> ElementInfo {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element {key:?} is laid out"))
    }

    fn rect_of(rt: &Runtime<State>, key: &str) -> [f32; 4] {
        info(rt, key).rect
    }

    fn text_of(rt: &Runtime<State>, key: &str) -> Option<String> {
        info(rt, key).text
    }

    fn role_of(rt: &Runtime<State>, key: &str) -> &'static str {
        info(rt, key).role
    }

    /// Every text drawn inside `key`, in layout order.
    fn texts_within(rt: &Runtime<State>, key: &str) -> Vec<String> {
        let prefix = format!("{}/", info(rt, key).path);
        rt.elements()
            .into_iter()
            .filter(|element| element.path.starts_with(&prefix))
            .filter_map(|element| element.text)
            .collect()
    }

    fn menu_titles(menu: &PopupMenu) -> Vec<String> {
        menu.entries()
            .iter()
            .filter_map(|entry| match entry {
                PopupEntry::Item(item) => Some(item.title().to_string()),
                _ => None,
            })
            .collect()
    }

    /// Press a picker, answer its menu with the zero-based `index`, and settle the frame.
    fn pick(rt: &mut Runtime<State>, key: &str, index: usize) {
        crate::testkit::press(rt, key);
        rt.frame(0.0);
        assert!(rt.popup_menu().is_some(), "{key:?} opens a native picker");
        rt.resolve_popup(Some(&index.to_string()))
            .unwrap_or_else(|error| panic!("{key:?} answers option {index}: {error}"));
        rt.frame(0.0);
    }

    /// Press a picker and return the menu it asked for.
    fn open(rt: &mut Runtime<State>, key: &str) -> PopupMenu {
        crate::testkit::press(rt, key);
        rt.frame(0.0);
        rt.popup_menu()
            .unwrap_or_else(|| panic!("{key:?} opens a native picker"))
            .clone()
    }

    #[test]
    fn the_pane_fills_the_supplied_column_without_scrolling() {
        let mut rt = runtime(State::default());
        rt.frame(0.0);

        let scroll = rect_of(&rt, "settings-scroll");
        let pane = rect_of(&rt, "alerts-pane");
        assert!(
            (pane[2] - COLUMN).abs() <= 0.5,
            "the alerts pane fills the {COLUMN} pt column: {pane:?}"
        );
        assert!(
            pane[3] <= HEIGHT + 0.5,
            "the alerts pane fits the {HEIGHT} pt of body: {pane:?}"
        );
        assert!(
            (scroll[2] - COLUMN).abs() <= 0.5,
            "the pane scrolls in the same column: {scroll:?}"
        );
        assert!(
            info(&rt, "settings-scroll").path.len() < info(&rt, "alerts-pane").path.len(),
            "the pane is the scroll page's content"
        );

        let (_, viewport_h) = rt.viewport();
        for element in rt.elements() {
            if !element.path.contains("alerts-pane/")
                || element.rect[2] <= 0.0
                || element.rect[3] <= 0.0
            {
                continue;
            }
            let [x, y, w, h] = element.rect;
            assert!(
                x >= pane[0] - 0.5 && x + w <= pane[0] + COLUMN + 0.5,
                "{:?} escapes the column: {:?} in {pane:?}",
                element.key,
                element.rect
            );
            assert!(
                y + h <= pane[1] + HEIGHT + 0.5 && y + h <= viewport_h,
                "{:?} needs scrolling: {:?} below {:?}",
                element.key,
                element.rect,
                pane
            );
        }
    }

    #[test]
    fn the_sections_read_zeitpunkt_then_hinweise() {
        let mut rt = runtime(State::default());
        rt.frame(0.0);

        assert_eq!(
            text_of(&rt, "section-timing-title").as_deref(),
            Some("Zeitpunkt")
        );
        assert_eq!(
            text_of(&rt, "section-hints-title").as_deref(),
            Some("Hinweise")
        );

        let lead = rect_of(&rt, "lead-picker");
        assert_eq!(role_of(&rt, "lead-picker"), "combobox");
        assert_eq!(info(&rt, "lead-picker").label.as_deref(), Some("Vorlauf"));
        assert!(
            (lead[2] - 168.0).abs() <= 0.5 && (lead[3] - 32.0).abs() <= 0.5,
            "the lead picker is the real 168x32 selector: {lead:?}"
        );
        assert!(
            texts_within(&rt, "lead-picker")
                .iter()
                .any(|text| text == &german(120)),
            "the lead picker shows its value: {:?}",
            texts_within(&rt, "lead-picker")
        );

        for (key, label) in [("snooze-picker", "Aufschub"), ("sound-picker", "Ton")] {
            assert_eq!(role_of(&rt, key), "combobox", "{key} is a picker");
            assert_eq!(info(&rt, key).label.as_deref(), Some(label));
        }

        let order = [
            "lead-picker-row",
            "snooze-picker-row",
            "sound-picker-row",
            "presentation-switch",
            "wake-switch",
        ];
        for pair in order.windows(2) {
            let (above, below) = (rect_of(&rt, pair[0]), rect_of(&rt, pair[1]));
            assert!(
                above[1] + above[3] <= below[1] + 0.5,
                "{} sits above {}: {above:?} {below:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn the_lead_and_snooze_pickers_cover_the_whole_scheduling_range() {
        let mut rt = runtime(State::default());
        rt.frame(0.0);

        let lead = open(&mut rt, "lead-picker");
        let titles = menu_titles(&lead);
        assert_eq!(
            titles.len(),
            30,
            "30 s steps from 30 s to 900 s: {titles:?}"
        );
        assert_eq!(titles.first().map(String::as_str), Some("30 Sekunden"));
        assert_eq!(titles[3], "2 Minuten", "the default lead is third");
        assert_eq!(titles[4], "2 min 30 s", "150 s stays selectable");
        assert_eq!(titles.last().map(String::as_str), Some("15 Minuten"));
        assert!(
            lead.find("3").is_some_and(|item| item.is_checked()),
            "the current lead is checked"
        );
        rt.resolve_popup(Some("4")).expect("pick 2 min 30 s");
        rt.frame(0.0);
        assert_eq!(rt.state.settings.default_lead, 150);

        let snooze = open(&mut rt, "snooze-picker");
        let titles = menu_titles(&snooze);
        assert_eq!(titles.len(), 30, "the old range is kept: {titles:?}");
        assert_eq!(titles[4], "2 min 30 s");
        rt.resolve_popup(Some("29")).expect("pick 15 Minuten");
        rt.frame(0.0);
        assert_eq!(rt.state.settings.default_snooze, 900);
    }

    #[test]
    fn a_stored_value_outside_the_grid_is_still_honoured() {
        let mut state = State::default();
        state.settings.default_lead = 45;
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(
            texts_within(&rt, "lead-picker")
                .iter()
                .any(|text| text == "45 Sekunden"),
            "the saved lead time is shown: {:?}",
            texts_within(&rt, "lead-picker")
        );
        let lead = open(&mut rt, "lead-picker");
        let titles = menu_titles(&lead);
        assert_eq!(titles.last().map(String::as_str), Some("45 Sekunden"));
        assert!(
            lead.find(&(titles.len() - 1).to_string())
                .is_some_and(|item| item.is_checked()),
            "a value outside the grid is the checked option"
        );

        let mut state = State::default();
        state.settings.default_lead = 900;
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(
            texts_within(&rt, "lead-picker")
                .iter()
                .any(|text| text == "15 Minuten"),
            "the maximum lead time is shown"
        );
    }

    #[test]
    fn existing_urgent_sound_opens_as_legacy_without_saving() {
        let mut state = State::default();
        state.settings.sound_enabled = true;
        state.settings.urgent_repeat_sound = true;
        let mut rt = runtime(state);
        rt.frame(0.);
        for (key, value) in [
            ("sound-picker", "Glocke"),
            ("urgent-picker", "Vor dem Start"),
        ] {
            assert!(texts_within(&rt, key).iter().any(|text| text == value));
            open(&mut rt, key);
            rt.resolve_popup(None).unwrap();
            rt.frame(0.);
        }
        assert!(rt.state.effects.is_empty());
        assert!(rt.state.settings.urgent_repeat_sound);
        assert_eq!(rt.state.settings.sound_repeat_seconds, None);
    }

    #[test]
    fn turning_sound_back_on_does_not_display_a_disabled_interval() {
        let mut rt = runtime(State::default());
        rt.frame(0.);
        pick(&mut rt, "sound-picker", 1);
        pick(&mut rt, "urgent-picker", 2);
        assert!(
            texts_within(&rt, "urgent-picker")
                .iter()
                .any(|s| s == "Alle 30 Sekunden")
        );
        pick(&mut rt, "sound-picker", 2);
        pick(&mut rt, "sound-picker", 0);
        assert!(!rt.state.settings.urgent_repeat_sound);
        assert!(
            texts_within(&rt, "urgent-picker")
                .iter()
                .any(|s| s == "Aus")
        );
    }

    #[test]
    fn the_sound_picker_gates_the_repeat() {
        let mut rt = runtime(State::default());
        rt.frame(0.0);
        assert!(
            texts_within(&rt, "sound-picker")
                .iter()
                .any(|text| text == "Aus"),
            "sound is silent by default"
        );
        assert!(
            rt.find("urgent-picker").is_none(),
            "no repeat choice while the sound is off"
        );

        let sound = open(&mut rt, "sound-picker");
        assert_eq!(menu_titles(&sound), ["Glocke", "Impuls", "Aus"]);
        rt.resolve_popup(Some("0")).expect("pick Glocke");
        rt.frame(0.0);
        assert!(rt.state.settings.sound_enabled);
        assert!(
            rt.find("urgent-picker").is_some(),
            "the repeat choice appears once the sound is on"
        );

        pick(&mut rt, "urgent-picker", 3);
        assert!(rt.state.settings.urgent_repeat_sound);

        pick(&mut rt, "sound-picker", 2);
        assert!(!rt.state.settings.sound_enabled);
        assert!(!rt.state.settings.urgent_repeat_sound);
        assert!(
            rt.find("urgent-picker").is_none(),
            "the repeat choice goes with the sound"
        );
    }

    #[test]
    fn the_presentation_and_wake_switches_dispatch() {
        let mut rt = runtime(State::default());
        rt.frame(0.0);
        assert_eq!(role_of(&rt, "presentation-switch"), "switch");
        assert_eq!(
            info(&rt, "presentation-switch").label.as_deref(),
            Some("Präsentationsmodus")
        );
        crate::testkit::press(&mut rt, "presentation-switch");
        assert!(rt.state.settings.presentation_default);

        assert_eq!(role_of(&rt, "wake-switch"), "switch");
        assert!(rt.state.settings.wake_grace);
        crate::testkit::press(&mut rt, "wake-switch");
        assert!(!rt.state.settings.wake_grace);
    }

    #[test]
    fn a_notification_warning_leads_the_scroll_page() {
        let message = "Mitteilungen sind nicht erlaubt. Erlaube sie in den Systemeinstellungen, sonst bleiben nur Vollbild-Hinweise.";
        let mut state = State::default();
        state.warnings.notification = Some(message.to_string());
        let mut rt = runtime(state);
        rt.frame(0.0);

        let warning = info(&rt, "notification-warning");
        assert_eq!(warning.text.as_deref(), Some(message));
        assert!(
            warning
                .path
                .starts_with(&format!("{}/", info(&rt, "settings-scroll").path)),
            "the banner scrolls with the pane, never clipped by the page"
        );
        assert!(
            warning.rect[1] < rect_of(&rt, "section-timing")[1],
            "the warning leads the groups"
        );
        assert!(
            warning.rect[1] + warning.rect[3] <= warning.rect[1] + HEIGHT,
            "the banner sits above the fold"
        );
        let pane = rect_of(&rt, "alerts-pane");
        assert!(
            (pane[2] - COLUMN).abs() <= 0.5,
            "a banner keeps the column width: {pane:?}"
        );
    }
}
