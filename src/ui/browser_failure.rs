//! A failed launch waits for a new, explicit decision. Replace the underlying
//! controls so an old join, snooze or dismissal cannot take input behind it.
use super::{ButtonKind, button, on, theme};
use crate::state::{Action, State};
use rune::{El, TextStyle, col, row, text};

/// Native close requests have no mounted button to supply the failure ID.
pub fn cancel_browser_recovery(state: &mut State) -> bool {
    let Some(failure) = state.browser_failure() else {
        return false;
    };
    state.dispatch(Action::CancelBrowserRetryAt(failure.instance));
    true
}

/// Shared by the main view and the native windows, which can have different
/// dimensions even when they are displaying the same state.
pub fn browser_recovery(state: &State, strip: bool) -> Option<El> {
    let failure = state.browser_failure()?;
    // Remount all three controls even when the same launch fails again.
    let scope = failure.instance;
    let t = theme(state);
    let title = "Meeting konnte nicht geöffnet werden";
    let cancel = button(
        &t,
        "browser-cancel",
        "Abbrechen",
        ButtonKind::Quiet,
        Action::CancelBrowserRetryAt(scope),
    )
    .default_button();
    let retry = button(
        &t,
        "browser-retry",
        "Erneut versuchen",
        ButtonKind::Primary,
        Action::RetryBrowserAt(scope),
    );
    let system = button(
        &t,
        "browser-system-once",
        "Einmal im Standardbrowser öffnen",
        ButtonKind::Neutral,
        Action::UseSystemBrowserAt(scope),
    );
    let heading = text(title)
        .font(TextStyle::new(if strip { 14. } else { 16. }, 600.))
        .color(t.text)
        .wrap();
    // Neither raw browser errors nor calendar, profile or link data belong in
    // the dialog, its accessibility labels, or the renderer's element paths.
    let prompt = col()
        .key(format!("browser-choice-{scope}"))
        .role("dialog")
        .label(title)
        .modal::<State>(false, on(Action::CancelBrowserRetryAt(scope)))
        .items_center()
        .gap(10.);
    let prompt = if strip {
        prompt
            .w_full()
            .child(heading)
            .child(row().gap(8.).child(cancel).child(system).child(retry))
    } else {
        prompt.w(336.).max_w_full().padding(16.).radius(14.)
            .fill(t.panel).border(1., t.border)
            .child(heading)
            .child(super::caption(&t, "Im Standardbrowser kann ein anderes Konto angemeldet sein. Deine Einstellungen bleiben unverändert."))
            .child(retry.w_full().h(34.))
            .child(system.w_full().h(34.))
            .child(cancel)
    };
    Some(col().w_full().h_full().center().fill(t.bg).child(prompt))
}

#[cfg(test)]
mod tests {
    use crate::state::{
        Action, BrowserKind, Effect, FallbackState, LaunchIntent, State, Surface, size,
    };
    use crate::{demo, ui};
    use rune::{Env, Runtime};

    fn fail(s: &mut State, action: Action) {
        s.dispatch(action);
        let launch = s
            .take_effects()
            .into_iter()
            .find(|e| matches!(e, Effect::OpenMeeting { .. }))
            .unwrap();
        s.browser_result(
            &launch,
            &FallbackState {
                error: Some("private-error https://private.invalid/join".into()),
                ..Default::default()
            },
        );
        assert!(s.browser_failure().is_some());
    }

    fn failed(surface: Surface, compact: bool) -> State {
        let mut s = demo::state();
        s.settings.ask_on_browser_failure = true;
        s.settings.show_event_titles = false;
        s.settings.browser.browser = BrowserKind::Chrome;
        s.settings.browser.profile = Some("private-profile".into());
        if compact {
            s.dispatch(Action::ToggleCompact);
        }
        let action = if surface == Surface::Agenda {
            Action::OpenEvent(s.next_event().unwrap().id.clone())
        } else {
            Action::Join
        };
        fail(&mut s, action);
        s.surface = surface;
        s
    }

    fn mounted(s: State, size: (f32, f32)) -> Runtime<State> {
        let mut rt = Runtime::new(s, ui::app_view, size, Env::new(true, 2.));
        rt.frame(0.);
        rt
    }

    #[test]
    fn mounted_recovery_requires_consent_on_every_surface() {
        for (surface, size) in [
            (Surface::Agenda, size::AGENDA),
            (Surface::Alert, size::ALERT),
            (Surface::Alert, size::COMPACT),
            (Surface::Fallback, size::FALLBACK),
            (Surface::Settings, size::SETTINGS),
        ] {
            let s = failed(surface, size == size::COMPACT);
            let original = s.browser_failure().unwrap().event_id.clone();
            let due = s.derived.due.clone();
            for key in ["browser-retry", "browser-system-once", "browser-cancel"] {
                let mut rt = mounted(s.clone(), size);
                assert!(rt.find(key).is_some(), "{surface:?} {size:?} lacks {key}");
                let tree = rt.accessibility_json().to_string();
                for private in [
                    "private-error",
                    "private.invalid",
                    "private-profile",
                    &original,
                    &s.browser_failure().unwrap().title,
                ] {
                    assert!(!tree.contains(private), "recovery disclosed {private}");
                }
                assert!(rt.state.effects.is_empty());
                let instance = s.browser_failure().unwrap().instance;
                let expected = match key {
                    "browser-retry" => Action::RetryBrowserAt(instance),
                    "browser-system-once" => Action::UseSystemBrowserAt(instance),
                    _ => Action::CancelBrowserRetryAt(instance),
                };
                rt.click(key);
                assert_eq!(rt.state.last_action(), Some(&expected));
                assert!(rt.state.browser_failure().is_none());
                assert_eq!(rt.state.derived.due, due);
                assert_eq!(rt.state.settings.browser.browser, BrowserKind::Chrome);
                if key == "browser-cancel" {
                    assert!(rt.state.effects.is_empty());
                    continue;
                }
                let [
                    Effect::OpenMeeting {
                        event_id,
                        browser,
                        profile,
                        intent,
                        urgent,
                        ..
                    },
                ] = rt.state.effects.as_slice()
                else {
                    panic!("expected one launch from {key}");
                };
                assert_eq!(event_id, &original);
                assert!(!urgent);
                assert_eq!(
                    matches!(intent, LaunchIntent::AgendaAt(_)),
                    surface == Surface::Agenda
                );
                if key == "browser-system-once" {
                    assert_eq!(*browser, BrowserKind::SystemDefault);
                    assert!(profile.is_none());
                } else {
                    assert_eq!(*browser, BrowserKind::Chrome);
                    assert_eq!(profile.as_deref(), Some("private-profile"));
                }
            }
        }
    }

    #[test]
    fn escape_cancels_only_the_mounted_failure() {
        let mut rt = mounted(failed(Surface::Fallback, false), size::FALLBACK);
        let instance = rt.state.browser_failure().unwrap().instance;
        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: Default::default(),
        });
        rt.frame(0.);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::CancelBrowserRetryAt(instance))
        );
        assert!(rt.state.effects.is_empty());
        assert!(rt.state.browser_failure().is_none());
    }

    #[test]
    fn a_held_recovery_press_cannot_authorize_or_cancel_a_replacement() {
        for key in ["browser-retry", "browser-system-once", "browser-cancel"] {
            let mut rt = mounted(failed(Surface::Alert, true), size::COMPACT);
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.update(|s, _| {
                s.dispatch(Action::SelectAlert(1));
                fail(s, Action::Join);
            });
            rt.frame(1. / 60.);
            rt.pointer_up(x, y);
            rt.frame(1. / 60.);
            assert!(rt.state.effects.is_empty());
            assert!(rt.state.browser_failure().is_some());
        }
    }

    #[test]
    fn a_replacement_failure_for_the_same_menu_slot_needs_fresh_consent() {
        let mut rt = mounted(failed(Surface::Agenda, false), size::AGENDA);
        let (x, y) = rt.find("browser-system-once").unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            let id = s.browser_failure().unwrap().event_id.clone();
            s.settings.browser.profile = Some("different-profile".into());
            fail(s, Action::OpenEvent(id));
        });
        rt.frame(1. / 60.);
        rt.pointer_up(x, y);
        rt.frame(1. / 60.);
        assert!(rt.state.effects.is_empty());
        assert!(rt.state.browser_failure().is_some());
    }

    #[test]
    fn replacement_of_the_same_failure_requires_a_new_press() {
        let mut rt = mounted(failed(Surface::Agenda, false), size::AGENDA);
        let original = rt.state.browser_failure().unwrap().instance;
        let (x, y) = rt.find("browser-system-once").unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            let id = s.browser_failure().unwrap().event_id.clone();
            fail(s, Action::OpenEvent(id));
        });
        rt.frame(1. / 60.);
        rt.pointer_up(x, y);
        rt.frame(1. / 60.);
        assert!(rt.state.effects.is_empty());
        assert_ne!(rt.state.browser_failure().unwrap().instance, original);
        rt.click("browser-system-once");
        assert!(matches!(
            rt.state.effects.as_slice(),
            [Effect::OpenMeeting {
                browser: BrowserKind::SystemDefault,
                profile: None,
                ..
            }]
        ));
    }

    #[test]
    fn a_changed_occurrence_drops_the_prompt_before_release() {
        let mut rt = mounted(failed(Surface::Agenda, false), size::AGENDA);
        let (x, y) = rt.find("browser-retry").unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            let id = s.browser_failure().unwrap().event_id.clone();
            let event = s.events.iter_mut().find(|e| e.id == id).unwrap();
            event.room = Some("anderer Raum".into());
            s.refresh();
        });
        rt.frame(1. / 60.);
        rt.pointer_up(x, y);
        rt.frame(1. / 60.);
        assert!(rt.state.effects.is_empty());
        assert!(rt.find("browser-retry").is_none());
    }
}
