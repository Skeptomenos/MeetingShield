//! Allgemein pane: the menu preferences, privacy and the explicit reset; plus the Browser pane.

use rune::tok::{space, type_};
use rune::{El, col, text};

use crate::state::{Action, BrowserKind, State};

use super::controls::{self, ButtonKind, Tok, caption, card, section, switch_row};

const GOOGLE_SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/calendar.events.readonly",
    "https://www.googleapis.com/auth/calendar.calendarlist.readonly",
];

/// The default choice in the Chrome profile picker; profiles may not reuse it as a label.
const DEFAULT_PROFILE_LABEL: &str = "Browserstandard";
const MISSING_PROFILE_LABEL: &str = "Nicht verfügbar";

/// The Allgemein pane: every menu preference, then privacy and the one reset.
pub(crate) fn view(state: &State, p: Tok) -> El {
    controls::scroll_page([
        super::export::section(state, p),
        menu_preferences(state, p),
        super::menu_bar::window(state, p),
        privacy(p),
        reset(p),
    ])
}

/// The Browser pane, as its own scrolling region below the pane heading.
pub(crate) fn browser(state: &State, p: Tok) -> El {
    controls::scroll_page([browser_section(state, p)])
}

fn menu_preferences(state: &State, p: Tok) -> El {
    section(
        p,
        "meeting-shield",
        "Meeting Shield",
        [card(
            p,
            "meeting-shield-card",
            [startup(state, p), privat(state, p), notifications(state, p)],
        )],
    )
}

fn startup(state: &State, p: Tok) -> El {
    switch_row(
        p,
        "launch-switch",
        "Beim Anmelden starten",
        None,
        state.settings.launch_at_login,
        Action::SetLaunchAtLogin,
    )
}

/// The design's "Privat"/"Termintitel verbergen" switch is the inverse of the stored flag.
fn privat(state: &State, p: Tok) -> El {
    switch_row(
        p,
        "titles-switch",
        "Privat",
        Some("Termintitel verbergen"),
        !state.settings.show_event_titles,
        |privat| Action::SetShowEventTitles(!privat),
    )
}

/// Only macOS can grant permission. Keep the warning visible beside the shortcut.
fn notifications(state: &State, p: Tok) -> El {
    let shortcut = controls::value_row(
        p,
        "notifications-row",
        "Mitteilungen erlauben",
        "Systemeinstellungen öffnen…",
    )
    .role("button")
    .label("Mitteilungen erlauben: Systemeinstellungen öffnen")
    .focusable(true)
    .hover(p.track)
    .on_press(|s: &mut State| {
        s.dispatch(Action::OpenNotificationSettings);
    });
    match &state.warnings.notification {
        Some(warning) => col().w_full().child(shortcut).child(
            text(crate::agenda::german_status(warning))
                .key("notifications-status")
                .w_full()
                .font(type_::LABEL)
                .color(p.warning)
                .wrap(),
        ),
        None => shortcut,
    }
}

fn browser_section(state: &State, p: Tok) -> El {
    let current = state.settings.browser.browser;
    let browser_options = BrowserKind::ALL
        .iter()
        .map(|browser| {
            (
                browser_name(*browser).to_string(),
                Action::SetBrowser(*browser),
            )
        })
        .collect();
    let mut rows: Vec<El> = vec![controls::picker(
        p,
        "browser-picker",
        "Browser",
        browser_name(current),
        browser_options,
    )];
    // The design offers a profile only for Chrome, not for every profile-capable browser.
    if current == BrowserKind::Chrome {
        let profiles = chrome_profiles(state);
        let mut options = vec![(
            DEFAULT_PROFILE_LABEL.to_string(),
            Action::SetBrowserProfile(None),
        )];
        for (id, label) in &profiles {
            options.push((label.clone(), Action::SetBrowserProfile(Some(id.clone()))));
        }
        let value = match &state.settings.browser.profile {
            None => DEFAULT_PROFILE_LABEL,
            Some(id) => profiles
                .iter()
                .find(|(key, _)| key == id)
                .map_or(MISSING_PROFILE_LABEL, |(_, label)| label.as_str()),
        };
        rows.push(controls::picker(
            p,
            "browser-profile-picker",
            "Browserprofil",
            value,
            options,
        ));
        if value == MISSING_PROFILE_LABEL {
            rows.push(caption(
                p,
                "profile-unavailable",
                "Wähle ein anderes Profil oder den Browserstandard. Das Profil wechselt nicht automatisch.",
            ));
        }
    }
    rows.push(switch_row(
        p,
        "ask-on-browser-failure",
        "Bei Fehler nachfragen",
        None,
        state.settings.ask_on_browser_failure,
        Action::SetAskOnBrowserFailure,
    ));
    section(
        p,
        "opening",
        "Links öffnen",
        [card(p, "browser-card", rows)],
    )
}

/// Chrome profiles as `(id, label)`. Labels are unique and never a raw filesystem path.
fn chrome_profiles(state: &State) -> Vec<(String, String)> {
    let mut used = vec![
        DEFAULT_PROFILE_LABEL.to_string(),
        MISSING_PROFILE_LABEL.to_string(),
    ];
    state
        .settings
        .profiles
        .iter()
        .filter(|profile| profile.browser == BrowserKind::Chrome)
        .map(|profile| {
            (
                profile.id.clone(),
                super::unique_label(profile_name(&profile.display_name), &mut used),
            )
        })
        .collect()
}

/// Keep a readable name; never surface the directory part of a profile path.
fn profile_name(display_name: &str) -> String {
    let name = display_name
        .split(['/', '\\'])
        .next_back()
        .unwrap_or(display_name)
        .trim();
    if name.is_empty() {
        "Profil".to_string()
    } else {
        name.to_string()
    }
}

/// The German display name of a browser. The stored labels stay English.
fn browser_name(browser: BrowserKind) -> &'static str {
    match browser {
        BrowserKind::SystemDefault => "Systemstandard",
        BrowserKind::Safari => "Safari",
        BrowserKind::Chrome => "Google Chrome",
        BrowserKind::Arc => "Arc",
        BrowserKind::Chromium => "Chromium",
    }
}

fn privacy(p: Tok) -> El {
    let mut body = col()
        .key("privacy-body")
        .w_full()
        .px(space::S3)
        .py(space::S2)
        .gap(space::S2);
    for (index, line) in [
        "Nur Lesezugriff auf Kalender. Meeting Shield erstellt, ändert oder löscht keine Termine.",
        "Der macOS-Schlüsselbund speichert die Google-Zugangsdaten pro Client. Kalenderdaten bleiben auf diesem Mac.",
        "Termintitel, Beschreibungen, Teilnehmer und Links werden standardmäßig nicht protokolliert.",
    ]
    .into_iter()
    .enumerate()
    {
        body = body.child(
            text(line)
                .key(format!("privacy-{index}"))
                .font(type_::BODY)
                .color(p.text)
                .wrap(),
        );
    }
    body = body.child(
        text("Angefragte Google-Berechtigungen")
            .key("scopes-label")
            .font(type_::LABEL)
            .color(p.text2),
    );
    for scope in GOOGLE_SCOPES {
        body = body.child(
            text(scope)
                .key(format!("scope-{scope}"))
                .font(type_::LABEL)
                .color(p.text2)
                .wrap(),
        );
    }
    section(
        p,
        "privacy",
        "Datenschutz",
        [card(p, "privacy-card", [body])],
    )
}

fn reset(p: Tok) -> El {
    section(
        p,
        "reset",
        "Zurücksetzen",
        [card(
            p,
            "reset-card",
            [col()
                .key("reset-body")
                .w_full()
                .px(space::S3)
                .py(space::S2)
                .gap(space::S2)
                .child(
                    text("Auf Standard zurücksetzen")
                        .font(type_::BODY)
                        .color(p.text),
                )
                .child(caption(
                    p,
                    "reset-hint",
                    "Ersetzt jede globale Einstellung und jeden Kalenderfilter. Konten und ihre Kalender bleiben verbunden. Dies ist kein erneuter Speicherversuch.",
                ))
                .child(controls::button(
                    p,
                    "restore-defaults",
                    "Auf Standard zurücksetzen",
                    |s: &mut State| {
                        s.dispatch(Action::RestoreDefaults);
                    },
                    ButtonKind::Destructive,
                ))],
        )],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{BrowserProfile, VisibilityKind};
    use crate::testkit::press;
    use rune::{Cx, Env, Runtime};

    fn general_view(state: &State, _: &mut Cx<State>) -> El {
        view(state, crate::ui::theme(state))
    }

    fn browser_view(state: &State, _: &mut Cx<State>) -> El {
        browser(state, crate::ui::theme(state))
    }

    fn general_runtime(state: State) -> Runtime<State> {
        Runtime::new(state, general_view, (512.0, 434.0), Env::new(false, 1.0))
    }

    fn browser_runtime(state: State) -> Runtime<State> {
        Runtime::new(state, browser_view, (512.0, 434.0), Env::new(false, 1.0))
    }

    fn texts(rt: &Runtime<State>) -> Vec<String> {
        rt.elements()
            .into_iter()
            .filter_map(|element| element.text)
            .collect()
    }

    fn menu_titles(rt: &Runtime<State>) -> Vec<String> {
        rt.popup_menu()
            .expect("a picker menu is open")
            .entries
            .iter()
            .filter_map(|entry| match entry {
                rune::PopupEntry::Item(item) => Some(item.title.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn allgemein_speaks_german_and_carries_every_menu_preference() {
        let mut rt = general_runtime(State::default());
        rt.frame(0.0);
        let texts = texts(&rt);
        for needle in [
            "Meeting Shield",
            "Beim Anmelden starten",
            "Privat",
            "Termintitel verbergen",
            "Mitteilungen erlauben",
        ] {
            assert!(
                texts.iter().any(|text| text.contains(needle)),
                "{needle} is missing from the Allgemein pane: {texts:?}"
            );
        }
        assert!(rt.find("launch-switch").is_some());
        assert!(rt.find("titles-switch").is_some());
        assert!(
            rt.find("visibility-picker").is_some(),
            "Allgemein carries every menu preference, including the visible window"
        );
    }

    #[test]
    fn the_menu_switches_change_the_saved_settings() {
        let mut rt = general_runtime(State::default());
        rt.frame(0.0);

        let launch = !rt.state.settings.launch_at_login;
        press(&mut rt, "launch-switch");
        assert_eq!(rt.state.settings.launch_at_login, launch);

        let titles = rt.state.settings.show_event_titles;
        press(&mut rt, "titles-switch");
        assert_eq!(
            rt.state.settings.show_event_titles, !titles,
            "Privat stores the inverse of Show event titles"
        );
    }

    #[test]
    fn browser_offers_a_picker_and_only_chrome_offers_a_profile() {
        let mut rt = browser_runtime(State::default());
        rt.frame(0.0);
        assert!(rt.find("browser-picker").is_some());
        assert!(
            rt.find("browser-profile-picker").is_none(),
            "the system default has no profile"
        );

        rt.update(|s, _| s.settings.browser.browser = BrowserKind::Chrome);
        rt.frame(0.0);
        assert!(
            rt.find("browser-profile-picker").is_some(),
            "Chrome offers its profiles"
        );

        rt.update(|s, _| s.settings.browser.browser = BrowserKind::Arc);
        rt.frame(0.0);
        assert!(
            rt.find("browser-profile-picker").is_none(),
            "Arc is profile-capable, but the pane is Chrome-only"
        );
    }

    #[test]
    fn the_browser_picker_selects_chrome() {
        let mut rt = browser_runtime(State::default());
        rt.frame(0.0);
        press(&mut rt, "browser-picker");
        assert!(rt.popup_menu().is_some(), "the picker opens its menu");
        // BrowserKind::ALL: Systemstandard, Safari, Google Chrome, Arc, Chromium.
        rt.resolve_popup(Some("2")).unwrap();
        rt.frame(0.0);
        assert_eq!(rt.state.settings.browser.browser, BrowserKind::Chrome);
    }

    #[test]
    fn missing_profile_requires_an_explicit_choice_of_browser_default() {
        for ask in [true, false] {
            let mut state = State::default();
            state.settings.browser.browser = BrowserKind::Chrome;
            state.settings.browser.profile = Some("missing".into());
            state.settings.ask_on_browser_failure = ask;
            let mut rt = browser_runtime(state);
            rt.frame(0.);
            let texts = || {
                rt.elements()
                    .into_iter()
                    .filter_map(|e| e.text)
                    .collect::<Vec<_>>()
            };
            assert!(texts().iter().any(|s| s == "Nicht verfügbar"));
            assert!(texts().iter().any(|s| s == "Wähle ein anderes Profil oder den Browserstandard. Das Profil wechselt nicht automatisch."));
            press(&mut rt, "browser-profile-picker");
            rt.resolve_popup(None).unwrap();
            rt.frame(0.);
            assert_eq!(
                rt.state.settings.browser.profile.as_deref(),
                Some("missing")
            );
            assert!(rt.state.effects.is_empty());
            press(&mut rt, "browser-profile-picker");
            rt.resolve_popup(Some("0")).unwrap();
            rt.frame(0.);
            assert!(rt.state.settings.browser.profile.is_none());
            assert!(rt.find("profile-unavailable").is_none());
        }
    }

    #[test]
    fn the_chrome_profile_picker_sets_and_clears_the_profile() {
        let mut state = State::default();
        state.settings.browser.browser = BrowserKind::Chrome;
        state.settings.profiles = vec![BrowserProfile {
            id: "p1".to_string(),
            display_name: "Studio".to_string(),
            browser: BrowserKind::Chrome,
        }];
        let mut rt = browser_runtime(state);
        rt.frame(0.0);

        press(&mut rt, "browser-profile-picker");
        rt.resolve_popup(Some("1")).unwrap();
        rt.frame(0.0);
        assert_eq!(rt.state.settings.browser.profile.as_deref(), Some("p1"));

        press(&mut rt, "browser-profile-picker");
        rt.resolve_popup(Some("0")).unwrap();
        rt.frame(0.0);
        assert_eq!(rt.state.settings.browser.profile, None);
    }

    #[test]
    fn chrome_profiles_get_distinct_labels_and_never_show_a_path() {
        let mut state = State::default();
        state.settings.browser.browser = BrowserKind::Chrome;
        state.settings.profiles = vec![
            BrowserProfile {
                id: "/Users/david/Chrome/Profile 3".to_string(),
                display_name: "/Users/david/Chrome/Profile 3".to_string(),
                browser: BrowserKind::Chrome,
            },
            BrowserProfile {
                id: "p2".to_string(),
                display_name: "Studio".to_string(),
                browser: BrowserKind::Chrome,
            },
            BrowserProfile {
                id: "p3".to_string(),
                display_name: "Studio".to_string(),
                browser: BrowserKind::Chrome,
            },
            BrowserProfile {
                id: "p4".to_string(),
                display_name: DEFAULT_PROFILE_LABEL.to_string(),
                browser: BrowserKind::Chrome,
            },
        ];
        let mut rt = browser_runtime(state);
        rt.frame(0.0);

        press(&mut rt, "browser-profile-picker");
        let titles = menu_titles(&rt);
        assert_eq!(
            titles,
            vec![
                "Browserstandard".to_string(),
                "Profile 3".to_string(),
                "Studio".to_string(),
                "Studio (2)".to_string(),
                "Browserstandard (2)".to_string(),
            ],
            "duplicate names and the default choice stay distinguishable"
        );
        assert!(
            titles.iter().all(|title| !title.contains('/')),
            "no raw profile path in a menu label: {titles:?}"
        );

        rt.resolve_popup(Some("1")).unwrap();
        rt.frame(0.0);
        assert_eq!(
            rt.state.settings.browser.profile.as_deref(),
            Some("/Users/david/Chrome/Profile 3")
        );
        let shown = texts(&rt);
        assert!(shown.iter().any(|text| text == "Profile 3"));
        assert!(
            !shown.iter().any(|text| text.contains("/Users/")),
            "the pane never prints the profile path: {shown:?}"
        );
    }

    #[test]
    fn allgemein_window_picker_steps_from_today_to_days() {
        let mut rt = general_runtime(State::default());
        rt.frame(0.0);
        assert_eq!(rt.state.settings.visibility.kind, VisibilityKind::Today);

        press(&mut rt, "visibility-picker");
        // VisibilityKind::ALL: Nächster Termin, Nächste Stunden, Heute, Nächste Tage.
        rt.resolve_popup(Some("3")).unwrap();
        rt.frame(0.0);
        assert_eq!(rt.state.settings.visibility.kind, VisibilityKind::NextDays);
        assert!(rt.find("days-picker").is_some());

        press(&mut rt, "days-picker");
        // 1 ... 7 days; index 1 is two days.
        rt.resolve_popup(Some("1")).unwrap();
        rt.frame(0.0);
        assert_eq!(rt.state.settings.visibility.days, 2);
    }
}
