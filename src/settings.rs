//! Settings window, in the Orbit language.
//!
//! The sidebar and heading stay in place as the selected pane scrolls.

mod alerts;
mod calendars;
mod controls;
mod export;
pub use export::install_diagnostic_export;
mod general;
mod menu_bar;

use rune::tok::{space, type_};
use rune::{Color, El, col, el, row, text};

use crate::state::{Action, SettingsPane, State, size};
use crate::ui::{self, ButtonKind, Tok};

fn ivory() -> Tok {
    let c = |s| rune::hex(s).unwrap_or(Color::BLACK);
    Tok {
        dark: false,
        bg: c("#fbf8f3"),
        panel: c("#fffefa"),
        card: c("#fbf8f3"),
        sidebar: c("#f1ede5"),
        border: c("#ded9d1"),
        card_border: c("#ded9d1"),
        separator: Color::TRANSPARENT,
        text: c("#29251f"),
        text2: c("#706960"),
        accent: c("#ae542a"),
        on_accent: Color::WHITE,
        warning: c("#994514"),
        success: c("#356953"),
        danger: c("#a22e22"),
        control_off: c("#d4d0c9"),
        track: c("#eee9e1"),
    }
}

pub fn view(state: &State) -> El {
    let t = ivory();
    let card = row()
        .key("settings-card")
        .w_full()
        .h_full()
        .child(sidebar(state, t))
        .child(page(state, &t));
    // Whatever lies on top is the only thing that can be reached.
    let overlay = if state.preview.is_alert() {
        Some(preview_overlay(state))
    } else {
        dialogs(state, t)
    };
    row()
        .key("settings")
        .w_full()
        .h_full()
        .fill(t.bg)
        .center()
        .child(if overlay.is_some() {
            card.inert()
        } else {
            card
        })
        .children(overlay)
}

fn pane_key(pane: SettingsPane) -> String {
    match pane {
        SettingsPane::Calendars => "pane-calendars",
        SettingsPane::Alerts => "pane-alerts",
        SettingsPane::MenuBar => "pane-menu bar",
        SettingsPane::General => "pane-general",
    }
    .into()
}

fn tab_name(pane: SettingsPane) -> &'static str {
    match pane {
        SettingsPane::Calendars => "Kalender",
        SettingsPane::Alerts => "Erinnerungen",
        SettingsPane::MenuBar => "Browser",
        SettingsPane::General => "Allgemein",
    }
}

const ICONS: [rune::Icon; 4] = [
    rune::Icon {
        name: "settings-calendar",
        view: 18.,
        body: r#"<path d="M2 4h14v12H2zM2 8h14M5 2v4M13 2v4" fill="none" stroke="currentColor"/>"#,
    },
    rune::Icon {
        name: "settings-bell",
        view: 18.,
        body: r#"<path d="M3 13q1.5-2 1.5-5a4.5 4.5 0 0 1 9 0q0 3 1.5 5zM7 15q2 3 4 0" fill="none" stroke="currentColor"/>"#,
    },
    rune::Icon {
        name: "settings-browser",
        view: 18.,
        body: r#"<path d="M1.5 3.5h15v11h-15zM2 7h14M3 5h1M5 5h1" fill="none" stroke="currentColor"/>"#,
    },
    rune::Icon {
        name: "settings-general",
        view: 18.,
        body: r#"<path d="M2 4h14M2 9h14M2 14h14M6 2v4M12 7v4M7 12v4" stroke="currentColor"/>"#,
    },
];

fn sidebar(state: &State, t: Tok) -> El {
    col()
        .key("sidebar")
        .w(208.)
        .h_full()
        .fill(t.sidebar)
        .px(12.)
        .pt(65.)
        .pb(20.)
        .child(
            row().h(24.).items_center().px(12.).child(
                text("Meeting Shield")
                    .key("settings-title")
                    .font(rune::TextStyle::new(17., 550.).tracking(-0.5))
                    .color(t.text),
            ),
        )
        .child(el().h(24.))
        .child(tab_strip(state, &t))
        .child(el().grow(1.))
        .child(
            row()
                .key("settings-done")
                .w_full()
                .h(36.)
                .px(12.)
                .items_center()
                .gap(8.)
                .role("button")
                .label("Agenda")
                .focusable(true)
                .radius(7.)
                .hover(t.track)
                .on_press(ui::on(Action::CloseSettings))
                .child(rune::icon(&ICONS[0], 18.).color(t.accent).a11y_hidden())
                .child(
                    text("Agenda")
                        .font(rune::TextStyle::new(14., 400.))
                        .color(t.accent)
                        .a11y_hidden(),
                ),
        )
}

fn tab_strip(state: &State, t: &Tok) -> El {
    let mut strip = col()
        .key("settings-tabs")
        .w_full()
        .gap(4.0)
        .role("tablist")
        .label("Einstellungen");
    for (index, pane) in SettingsPane::ALL.into_iter().enumerate() {
        let selected = state.pane == pane;
        let ink = if selected {
            rune::hex("#4a3022").unwrap_or(t.text)
        } else {
            rune::hex("#575148").unwrap_or(t.text)
        };
        strip = strip.child(
            row()
                .key(pane_key(pane))
                .role("tab")
                .label(tab_name(pane))
                .checked(selected)
                .focusable(true)
                .w_full()
                .px(12.)
                .gap(12.)
                .h(36.0)
                .items_center()
                .radius(7.0)
                .fill(if selected {
                    rune::hex("#f7ddc7").unwrap_or(t.track)
                } else {
                    Color::TRANSPARENT
                })
                .hover(t.accent.alpha(0.1))
                .on_press(ui::on(Action::SelectPane(pane)))
                .child(rune::icon(&ICONS[index], 18.).color(ink).a11y_hidden())
                .child(
                    text(tab_name(pane))
                        .key("label")
                        .font(rune::TextStyle::new(
                            14.,
                            if selected { 600. } else { 400. },
                        ))
                        .color(ink)
                        .a11y_hidden(),
                ),
        );
    }
    strip
}

fn page(state: &State, t: &Tok) -> El {
    let mut page = col()
        .key("settings-page")
        .h_full()
        .grow(1.)
        .min_w(0.)
        .px(40.)
        .py(32.)
        .gap(16.0)
        .child(heading(state, *t));
    if state.warnings.persistence {
        page = page.child(recovery(*t));
    }
    if let Some(status) = &state.warnings.status
        && !(state.pane == SettingsPane::Calendars && explained_by_accounts(state, status))
    {
        page = page.child(connect_warning(*t, &sync_status(status)));
    }
    page.child(match state.pane {
        SettingsPane::Calendars => calendars::view(state, *t),
        SettingsPane::Alerts => alerts::view(state, *t),
        SettingsPane::MenuBar => general::browser(state, *t),
        SettingsPane::General => general::view(state, *t),
    })
}

fn heading(state: &State, t: Tok) -> El {
    let pane = state.pane;
    let labels = col()
        .key("heading-labels")
        .gap(3.0)
        .grow(1.0)
        .min_w(0.0)
        .child(
            text(tab_name(pane))
                .key("pane-title")
                .font(rune::TextStyle::new(22.0, 600.0).tracking(-0.6))
                .color(t.text),
        );
    let mut head = row()
        .key("heading")
        .h(36.)
        .w_full()
        .items_center()
        .justify_between()
        .gap(space::S2)
        .child(labels);
    match pane {
        SettingsPane::Calendars => {
            head = head.child(
                controls::button(
                    t,
                    "add-toggle",
                    "Hinzufügen",
                    calendars::toggle_add,
                    ButtonKind::Quiet,
                )
                .expanded(state.edit.manual_client_open),
            );
        }
        SettingsPane::Alerts => {
            head = head.child(controls::button(
                t,
                "preview-alert",
                "Vorschau",
                |s: &mut State| {
                    s.dispatch(Action::PreviewAlert);
                },
                ButtonKind::Quiet,
            ));
        }
        SettingsPane::MenuBar | SettingsPane::General => {}
    }
    head
}

/// A connection problem, kept visible on every pane: it explains why no calendar can be
/// fetched and which control starts a new sign-in.
fn sync_status(message: &str) -> String {
    match crate::agenda::failed_accounts(message) {
        Some(1) => return "1 Konto nicht aktuell. Öffne „Kalender“.".into(),
        Some(count) => return format!("{count} Konten nicht aktuell. Öffne „Kalender“."),
        None => {}
    }
    match message {
        "A calendar refresh failed. Saved meetings are shown where available."
        | "Calendar refresh is unavailable."
        | "Calendar sync is not available in this build."
        | "Some selected calendars could not be refreshed." => {
            "Kalender nicht aktuell. Öffne „Kalender“.".into()
        }
        _ => crate::agenda::german_status(message).to_owned(),
    }
}

/// Whether the account rows below already name this problem and its fix.
fn explained_by_accounts(state: &State, status: &str) -> bool {
    // A status without a count speaks for one account. Fewer explained rows than failures
    // means one is still unexplained, so the banner stays.
    let failed = crate::agenda::failed_accounts(status).unwrap_or(1);
    let explained = state
        .accounts
        .iter()
        .filter(|account| account.enabled && state.diagnostics.failure(&account.id).is_some())
        .count();
    crate::agenda::settings_remedy(status) && explained >= failed.max(1)
}

fn connect_warning(t: Tok, message: &str) -> El {
    col()
        .key("connect-warning")
        .w_full()
        .max_h(96.)
        .scroll(rune::ScrollSpec::default())
        .px(space::S3)
        .py(space::S2)
        .radius(7.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .child(
            text(message)
                .key("message")
                .w_full()
                .font(type_::LABEL)
                .color(t.warning)
                .wrap(),
        )
}

fn recovery(t: Tok) -> El {
    controls::group(
        t,
        "recovery",
        [controls::row_with(
            t,
            "recovery-row",
            "Änderungen sind nicht gespeichert.",
            controls::button(
                t,
                "retry-persistence",
                "Erneut speichern",
                ui::on(Action::RetryPersistence),
                ButtonKind::Neutral,
            ),
        )],
    )
}

/// Separate equal visible names without exposing provider or browser identifiers.
fn unique_label(base: String, used: &mut Vec<String>) -> String {
    let mut label = base.clone();
    let mut serial = 2;
    while used.contains(&label) {
        label = format!("{base} ({serial})");
        serial += 1;
    }
    used.push(label.clone());
    label
}

/// A provider may put its opaque account ID in the display-name slot.
/// Keep the same safe title on the account row and its removal dialog.
fn account_title(state: &State, account: &crate::state::Account, identity: &str) -> String {
    let name = account.shown_name(&state.settings).trim();
    if name.is_empty() || name == account.id || name.chars().any(char::is_control) {
        identity.to_string()
    } else {
        name.to_string()
    }
}

/// A press belongs to one removal target, even when two dialogs look identical.
fn dialogs(state: &State, t: Tok) -> Option<El> {
    if state.edit.pending_defaults {
        return Some(dialog(
            t,
            "reset-actions".into(),
            "Einstellungen zurücksetzen?",
            "Auch alle Kalenderfilter. Deine Konten bleiben verbunden.".into(),
            "Zurücksetzen",
            |s| s.edit.pending_defaults = false,
            |s| {
                s.edit.pending_defaults = false;
                s.dispatch(Action::RestoreDefaults);
            },
        ));
    }
    let (key, title, details, confirm_label, cancel, confirm) =
        if let Some(id) = state.pending_client_removal() {
            let client = state.google_clients().into_iter().find(|c| c.id == id)?;
            let name = calendars::client_title(&client);
            (
                format!("remove-client-actions-{}", client.instance),
                "Client entfernen?",
                format!("„{name}“ wird aus Meeting Shield entfernt."),
                "Client entfernen",
                Action::CancelRemoveGoogleClient,
                Action::ConfirmRemoveGoogleClient {
                    client: client.id,
                    instance: client.instance,
                },
            )
        } else {
            let account_id = state.pending_removal.as_ref()?;
            let account = state.account(account_id)?;
            let identity = account.display_identity();
            let name = account_title(state, account, &identity);
            let name = if identity == name || identity.starts_with(&format!("{name} · ")) {
                identity
            } else {
                format!("{name} ({identity})")
            };
            let details = format!(
                "Keine Erinnerungen mehr für {name}. Deine Google-Kalender bleiben unverändert."
            );
            (
                format!("remove-actions-{account_id}"),
                "Konto entfernen?",
                details,
                "Konto entfernen",
                Action::CancelRemoveAccount,
                Action::ConfirmRemoveAccount,
            )
        };
    Some(dialog(
        t,
        key,
        title,
        details,
        confirm_label,
        ui::on(cancel),
        ui::on(confirm),
    ))
}

fn dialog(
    t: Tok,
    key: String,
    title: &str,
    details: String,
    confirm_label: &str,
    cancel: impl Fn(&mut State) + 'static,
    confirm: impl Fn(&mut State) + 'static,
) -> El {
    let (w, h) = size::SETTINGS;
    el().key("removal-scrim")
        .absolute(0.0, 0.0)
        .size(w, h)
        .fill(rune::Color::BLACK.alpha(0.48))
        .center()
        .child(
            col()
                .key("removal-dialog")
                .role("alertdialog")
                .label(title)
                .w(400.0)
                .gap(space::S3)
                .padding(space::S6)
                .fill(t.panel)
                .radius(18.0)
                .border(1.0, t.border)
                .shadow(14.0, 40.0, Color::BLACK.alpha(0.5))
                .child(
                    text(title)
                        .font(rune::TextStyle::new(16.0, 600.0))
                        .color(t.text),
                )
                .child(
                    col()
                        .key("removal-details")
                        .w_full()
                        .max_h(180.)
                        .scroll(rune::ScrollSpec::default())
                        .child(
                            text(details)
                                .w_full()
                                .font(type_::BODY)
                                .color(t.text2)
                                .wrap(),
                        ),
                )
                .child(
                    row()
                        .key(key)
                        .w_full()
                        .justify_end()
                        .gap(space::S2)
                        .child(controls::button(
                            t,
                            "cancel-remove",
                            "Abbrechen",
                            cancel,
                            ButtonKind::Neutral,
                        ))
                        .child(controls::button(
                            t,
                            "confirm-remove",
                            confirm_label,
                            confirm,
                            ButtonKind::Destructive,
                        )),
                ),
        )
}

fn preview_overlay(state: &State) -> El {
    let (width, height) = rune::memo::window_size().unwrap_or(size::SETTINGS);
    el().key("preview-sheet")
        .transition(rune::Transition::none())
        .absolute(0.0, 0.0)
        .size(width, height)
        .fill(rune::Color::BLACK.alpha(0.55))
        .center()
        .child(
            crate::alerts::preview(state, (width - 32., height - 32.), "close-preview")
                .key("preview-card")
                .role("dialog")
                .label("Erinnerungsvorschau")
                .shadow(16.0, 42.0, Color::BLACK.alpha(0.5)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        Account, BrowserKind, Calendar, DisplayMode, Settings, State, VisibilityKind,
    };
    use rune::{Env, Runtime};

    fn runtime(state: State) -> Runtime<State> {
        Runtime::new(
            state,
            runtime_view,
            (size::SETTINGS.0, 2400.0),
            Env::new(true, 1.0),
        )
    }

    fn runtime_view(state: &State, _: &mut rune::Cx<State>) -> El {
        view(state)
    }

    fn press(rt: &mut Runtime<State>, key: &str) {
        crate::testkit::press(rt, key);
    }

    fn choose(rt: &mut Runtime<State>, key: &str, title: &str) {
        press(rt, key);
        let id = rt
            .popup_menu()
            .expect("selector must open a native menu")
            .entries()
            .iter()
            .find_map(|entry| match entry {
                rune::PopupEntry::Item(item) if item.title() == title => Some(item.id().to_owned()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{title} missing from {key}"));
        rt.resolve_popup(Some(&id)).unwrap();
        rt.frame(0.);
    }

    #[test]
    fn every_selector_keeps_its_size_and_cancelling_preserves_preferences() {
        for pane in SettingsPane::ALL {
            let mut s = crate::demo::state();
            s.pane = pane;
            let mut rt = Runtime::new(s, runtime_view, (800., 560.), Env::new(false, 1.));
            rt.frame(0.);
            for field in rt
                .elements()
                .into_iter()
                .filter(|e| e.role == "combobox" && !e.disabled)
            {
                let [x, y, w, h] = field.rect;
                assert_eq!([w, h], [168., 32.]);
                assert!(x >= 248. && x + w <= 760.5);
                if y + h <= 528. && y >= 92. {
                    let before = format!("{:?}", rt.state.settings);
                    press(&mut rt, field.key.as_deref().unwrap());
                    rt.resolve_popup(None).unwrap();
                    rt.frame(0.);
                    assert_eq!(format!("{:?}", rt.state.settings), before);
                }
            }
        }
    }

    fn rect_of(rt: &Runtime<State>, key: &str) -> [f32; 4] {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element {key:?} is laid out"))
            .rect
    }

    fn role_of(rt: &Runtime<State>, key: &str) -> String {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element {key:?} is laid out"))
            .role
            .to_string()
    }

    fn text_of(rt: &Runtime<State>, key: &str) -> Option<String> {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .and_then(|element| element.text)
    }

    fn card_rect(rt: &Runtime<State>) -> [f32; 4] {
        rect_of(rt, "settings-card")
    }

    fn inside(rect: [f32; 4], container: [f32; 4]) -> bool {
        rect[0] >= container[0] - 0.5
            && rect[1] >= container[1] - 0.5
            && rect[0] + rect[2] <= container[0] + container[2] + 0.5
            && rect[1] + rect[3] <= container[1] + container[3] + 0.5
    }

    #[test]
    fn orbit_sidebar_and_content_fill_the_native_window() {
        let mut rt = Runtime::new(
            State::default(),
            runtime_view,
            (800., 560.),
            Env::new(true, 1.),
        );
        rt.frame(0.0);
        let (width, height) = rt.viewport();

        let card = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("settings-card"))
            .expect("the Orbit settings window is one card");
        let [x, y, w, h] = card.rect;
        assert_eq!([x, y, w, h], [0., 0., width, height]);
        assert_eq!(card.radius, 0.);
        let sidebar = rect_of(&rt, "sidebar");
        assert_eq!(sidebar, [0., 0., 208., height]);
        assert_eq!(
            text_of(&rt, "settings-title").as_deref(),
            Some("Meeting Shield")
        );
        assert_eq!(text_of(&rt, "pane-title").as_deref(), Some("Kalender"));
        let done = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("settings-done"))
            .expect("the header carries Done");
        assert_eq!(done.role, "button");
        assert_eq!(done.label.as_deref(), Some("Agenda"));
        assert!(inside(done.rect, sidebar));

        let title = rect_of(&rt, "settings-title");
        let tab = rect_of(&rt, "pane-calendars");
        let pane_title = rect_of(&rt, "pane-title");
        assert_eq!(role_of(&rt, "pane-calendars"), "tab");
        assert!(
            title[1] + title[3] <= tab[1],
            "the tab strip sits under the title"
        );
        assert_eq!(pane_title[0], 248.);
        for (i, pane) in SettingsPane::ALL.into_iter().enumerate() {
            let rect = rect_of(&rt, &pane_key(pane));
            assert!(inside(rect, sidebar), "{pane:?}");
            assert_eq!(rect, [12., 113. + 40. * i as f32, 184., 36.]);
            assert_eq!(
                rt.find_all_by_role(
                    "tab",
                    ["Kalender", "Erinnerungen", "Browser", "Allgemein"][i]
                )
                .len(),
                1
            );
        }
    }

    #[test]
    fn the_sidebar_agenda_action_returns_to_the_agenda() {
        let mut rt = runtime(State::default());
        rt.frame(0.0);
        press(&mut rt, "settings-done");
        assert_eq!(rt.state.surface, crate::state::Surface::Agenda);
    }

    /// What the isolated window check expects to see without scrolling, at the real
    /// settings size. Advanced options are checked after opening their disclosure.
    #[test]
    fn the_calendars_first_paint_keeps_the_checked_controls_on_screen() {
        let mut state = crate::demo::state();
        state.seed_google_clients_for_test(
            &["studio"],
            &[
                (crate::demo::WORK_ACCOUNT, "studio"),
                (crate::demo::PERSONAL_ACCOUNT, "studio"),
            ],
        );
        let add = format!("client-{}-add", state.google_clients()[0].instance);
        state.surface = crate::state::Surface::Settings;
        state.pane = SettingsPane::Calendars;
        let mut rt = Runtime::new(state, runtime_view, size::SETTINGS, Env::new(true, 1.0));
        rt.frame(0.0);
        let (width, height) = rt.viewport();
        let personal = calendar_key(
            &rt.state,
            crate::demo::PERSONAL_ACCOUNT,
            crate::demo::PERSONAL_CALENDAR,
        );
        let work = calendar_key(
            &rt.state,
            crate::demo::WORK_ACCOUNT,
            crate::demo::WORK_CALENDAR,
        );
        for key in [
            "pane-title",
            "pane-alerts",
            "add-toggle",
            &format!("{personal}-enabled"),
            &format!("{personal}-options"),
            &format!("{work}-enabled"),
        ] {
            let rect = rect_of(&rt, key);
            assert!(
                rect[0] >= 0.0
                    && rect[1] >= 0.0
                    && rect[0] + rect[2] <= width
                    && rect[1] + rect[3] <= height,
                "{key} is below the fold on first paint: {rect:?} in {width}x{height}"
            );
        }
        press(&mut rt, "add-toggle");
        for key in [add.as_str(), "import-desktop-json", "save-client-id"] {
            assert!(inside(rect_of(&rt, key), [248., 0., 512., height]), "{key}");
        }
        press(&mut rt, "add-toggle");
        press(&mut rt, &format!("{personal}-options"));
        for suffix in ["mode-0", "mode-1", "lead-0"] {
            let key = &format!("{personal}-{suffix}");
            crate::testkit::reveal(&mut rt, key);
            assert!(inside(rect_of(&rt, key), [0., 0., width, height]));
        }
    }

    #[test]
    fn orbit_content_never_escapes_the_card_horizontally() {
        let mut rt = runtime(State::default());
        for pane in SettingsPane::ALL {
            rt.update(|s, _| s.pane = pane);
            rt.frame(0.0);
            let card = card_rect(&rt);
            for element in rt.elements() {
                if !element.path.contains("/settings-card/")
                    || element.rect[2] <= 0.0
                    || element.rect[3] <= 0.0
                {
                    continue;
                }
                assert!(
                    element.rect[0] >= card[0] - 0.5
                        && element.rect[0] + element.rect[2] <= card[0] + card[2] + 0.5,
                    "{pane:?}: {:?} escapes the card horizontally: {:?} outside {:?}",
                    element.key,
                    element.rect,
                    card
                );
            }
            for key in ["pane-title", "heading"] {
                assert!(
                    inside(rect_of(&rt, key), card),
                    "{pane:?}: {key} is clipped by the card"
                );
            }
        }
    }

    fn account(id: &str) -> Account {
        Account {
            id: id.to_string(),
            display_name: id.to_string(),
            email: format!("{id}@example.test"),
            enabled: true,
        }
    }

    fn calendar(id: &str, account_id: &str) -> Calendar {
        Calendar {
            id: id.to_string(),
            account_id: account_id.to_string(),
            display_name: id.to_string(),
            primary: false,
            selected: true,
            alert_enabled: true,
            lead_override: None,
            color: None,
            access: crate::state::CalendarAccess::Full,
            options: crate::state::CalendarOptions::default(),
        }
    }

    fn calendar_key(state: &State, account: &str, id: &str) -> String {
        let calendar = state
            .calendars
            .iter()
            .find(|c| c.account_id == account && c.id == id)
            .unwrap();
        format!("calendar-{}", state.calendar_selector(calendar))
    }

    #[test]
    fn alert_preview_uses_the_production_shield_and_only_allows_exit() {
        let mut state = crate::demo::state();
        state.surface = crate::state::Surface::Settings;
        state.events[0].title = "Private live title".into();
        state.refresh();
        let mut rt = Runtime::new(state, runtime_view, size::SETTINGS, Env::new(true, 1.));
        rt.update(|s, _| s.pane = SettingsPane::Alerts);
        rt.frame(0.0);
        let before = format!("{:?}", rt.state.alert);

        press(&mut rt, "preview-alert");
        assert_eq!(rt.state.preview, crate::state::Preview::Alert);
        assert!(rt.find("preview-banner").is_some());
        assert_eq!(
            rt.state.take_effects(),
            vec![crate::state::Effect::Log("alertPreview")]
        );
        for key in [
            "alert-day-panel",
            "day-now",
            "orbit",
            "alert-title",
            "alert-join",
            "alert-snooze",
            "alert-dismiss-hold",
            "day-parallel-1",
        ] {
            assert!(
                rt.elements()
                    .iter()
                    .any(|e| e.key.as_deref() == Some(key) && e.path.contains("preview-body")),
                "production element missing: {key}"
            );
        }

        for info in rt.elements() {
            if info.path.contains("preview-body")
                && matches!(
                    info.role,
                    "button" | "switch" | "checkbox" | "radio" | "slider"
                )
            {
                assert!(info.inert, "active preview control: {:?}", info.key);
            }
        }

        let tree = rt.elements();
        assert!(
            tree.iter().any(|e| e.key.as_deref() == Some("alert-title")
                && e.text.as_deref() == Some("Designrunde"))
        );
        assert!(
            !tree.iter().any(|e| e.path.contains("preview-body")
                && e.text.as_deref() == Some("Private live title"))
        );
        assert!(!rt.state.alert.is_empty());
        for key in [
            "alert-join",
            "alert-snooze",
            "day-parallel-1",
            "alert-dismiss-hold",
        ] {
            let (x, y) = rt.find(key).unwrap();
            assert!(x > 16. && x < 784. && y > 64. && y < 544., "{key}: {x},{y}");
            rt.pointer_down(x, y);
            if key == "alert-dismiss-hold" {
                for _ in 0..195 {
                    rt.frame(1. / 60.);
                }
            }
            rt.pointer_up(x, y);
            rt.frame(1. / 60.);
            assert!(!rt.accessibility_action(key, rune::rune_a11y::Action::Click, None));
            rt.update(move |_, tx| tx.focus(key, true));
            rt.frame(0.);
            assert!(
                !rt.elements()
                    .iter()
                    .any(|e| e.focused && e.path.contains("preview-body"))
            );
            rt.key(rune::KeyEvent {
                key: rune::Key::Text(" ".into()),
                mods: Default::default(),
            });
            rt.frame(0.);
            assert_eq!(rt.state.preview, crate::state::Preview::Alert);
            assert!(rt.state.effects.is_empty());
        }
        rt.state.dispatch(Action::Join);
        assert_eq!(format!("{:?}", rt.state.alert), before);
        assert!(!rt.state.effects.iter().any(|effect| matches!(
            effect,
            crate::state::Effect::OpenUrl { .. } | crate::state::Effect::OpenMeeting { .. }
        )));

        press(&mut rt, "close-preview");
        assert_eq!(rt.state.preview, crate::state::Preview::Off);
        assert!(rt.state.effects.is_empty());
        assert!(
            !rt.state
                .effects
                .contains(&crate::state::Effect::Close(crate::state::Surface::Alert))
        );
    }

    #[test]
    fn global_settings_actions_never_mutate_protected_state() {
        let mut state = crate::demo::state();
        let snapshot = |s: &State| {
            format!(
                "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
                s.accounts, s.calendars, s.events, s.alert, s.fallbacks, s.surface
            )
        };
        let before = snapshot(&state);
        for action in [
            Action::SelectPane(SettingsPane::General),
            Action::SetLead(300),
            Action::SetSnooze(60),
            Action::SetVisibilityKind(VisibilityKind::NextDays),
            Action::SetVisibilityHours(6),
            Action::SetVisibilityDays(3),
            Action::SetShowEventTitles(false),
            Action::SetSound(true),
            Action::SetUrgentRepeatSound(true),
            Action::SetPresentationDefault(true),
            Action::SetLaunchAtLogin(true),
            Action::SetWakeGrace(false),
            Action::SetBrowser(BrowserKind::Chrome),
            Action::SetBrowserProfile(Some("profile-1".to_string())),
            Action::SetGoogleClientId("synthetic-client".to_string()),
        ] {
            state.dispatch(action);
        }
        assert_eq!(before, snapshot(&state));
    }

    #[test]
    fn every_settings_control_has_an_accessible_name() {
        use rune::a11y::Role;

        let mut rt = runtime(State::default());
        for pane in SettingsPane::ALL {
            rt.update(|s, _| s.pane = pane);
            rt.frame(0.0);
            let tree = rt.accessibility_tree();
            for (_, node) in &tree.nodes {
                if matches!(
                    node.role(),
                    Role::Button
                        | Role::DefaultButton
                        | Role::Switch
                        | Role::CheckBox
                        | Role::RadioButton
                        | Role::TextInput
                        | Role::MultilineTextInput
                        | Role::Slider
                        | Role::ComboBox
                        | Role::Tab
                ) {
                    let name = node.label().unwrap_or_default();
                    assert!(
                        !name.trim().is_empty(),
                        "{pane:?}: {:?} has role {:?} but no accessible name",
                        node.author_id(),
                        node.role()
                    );
                }
            }
        }
    }

    #[test]
    fn every_pane_is_reachable_from_the_tab_strip() {
        let mut rt = runtime(State::default());
        rt.frame(0.0);
        for pane in SettingsPane::ALL {
            press(&mut rt, &pane_key(pane));
            assert_eq!(rt.state.pane, pane);
        }
    }

    #[test]
    fn lead_time_steps_by_thirty_seconds_and_clamps() {
        let mut rt = runtime(State::default());
        rt.update(|s, _| s.pane = SettingsPane::Alerts);
        rt.frame(0.0);
        choose(&mut rt, "lead-picker", "2 min 30 s");
        assert_eq!(rt.state.settings.default_lead, 150);
        choose(&mut rt, "lead-picker", "2 Minuten");
        assert_eq!(rt.state.settings.default_lead, 120);
        choose(&mut rt, "lead-picker", "15 Minuten");
        rt.state.dispatch(Action::SetLead(930));
        assert_eq!(rt.state.settings.default_lead, 900);
    }

    #[test]
    fn snooze_picker_sets_exact_durations() {
        let mut rt = runtime(State::default());
        rt.update(|s, _| s.pane = SettingsPane::Alerts);
        rt.frame(0.0);
        choose(&mut rt, "snooze-picker", "5 Minuten");
        assert_eq!(rt.state.settings.default_snooze, 300);
    }

    #[test]
    fn menu_visibility_switches_and_day_picker_respects_the_limit() {
        let mut rt = runtime(State::default());
        rt.update(|s, _| s.pane = SettingsPane::General);
        rt.frame(0.0);
        choose(&mut rt, "visibility-picker", "Nächste Tage");
        assert_eq!(rt.state.settings.visibility.kind, VisibilityKind::NextDays);
        choose(&mut rt, "days-picker", "2 Tage");
        assert_eq!(rt.state.settings.visibility.days, 2);
        choose(&mut rt, "days-picker", "7 Tage");
        rt.state.dispatch(Action::SetVisibilityDays(8));
        assert_eq!(rt.state.settings.visibility.days, 7);
    }

    #[test]
    fn pulse_and_timed_repeat_can_return_to_legacy_sound() {
        let mut rt = runtime(State::default());
        rt.update(|s, _| s.pane = SettingsPane::Alerts);
        rt.frame(0.);
        choose(&mut rt, "sound-picker", "Impuls");
        assert!(rt.state.settings.sound_enabled && rt.state.settings.sound_pulse);
        for seconds in [15, 30] {
            choose(
                &mut rt,
                "urgent-picker",
                &format!("Alle {seconds} Sekunden"),
            );
            assert_eq!(rt.state.settings.sound_repeat_seconds, Some(seconds));
            choose(&mut rt, "sound-picker", "Glocke");
            assert!(rt.state.settings.sound_enabled && !rt.state.settings.sound_pulse);
            choose(&mut rt, "sound-picker", "Impuls");
            assert_eq!(rt.state.settings.sound_repeat_seconds, Some(seconds));
        }
        choose(&mut rt, "urgent-picker", "Vor dem Start");
        assert_eq!(rt.state.settings.sound_repeat_seconds, None);
        assert!(rt.state.settings.urgent_repeat_sound);
        choose(&mut rt, "urgent-picker", "Alle 15 Sekunden");
        choose(&mut rt, "urgent-picker", "Aus");
        assert_eq!(rt.state.settings.sound_repeat_seconds, None);
        assert!(!rt.state.settings.urgent_repeat_sound);
    }

    #[test]
    fn browser_failure_choice_is_available_without_chrome() {
        let mut rt = runtime(State::default());
        rt.update(|s, _| s.pane = SettingsPane::MenuBar);
        rt.frame(0.);
        let before = rt.state.settings.ask_on_browser_failure;
        press(&mut rt, "ask-on-browser-failure");
        assert_eq!(rt.state.settings.ask_on_browser_failure, !before);
        choose(&mut rt, "browser-picker", "Google Chrome");
        assert_eq!(rt.state.settings.ask_on_browser_failure, !before);
        press(&mut rt, "ask-on-browser-failure");
        assert_eq!(rt.state.settings.ask_on_browser_failure, before);
    }

    #[test]
    fn notification_settings_require_an_explicit_press_even_with_a_warning() {
        for warning in [None, Some("Keine Berechtigung".to_string())] {
            let mut rt = runtime(State::default());
            rt.update(|s, _| {
                s.pane = SettingsPane::General;
                s.warnings.notification = warning;
            });
            rt.frame(0.);
            assert!(rt.state.effects.is_empty());
            press(&mut rt, "notifications-open");
            assert_eq!(
                rt.state.effects,
                vec![crate::state::Effect::OpenNotificationSettings]
            );
        }
    }

    #[test]
    fn sound_picker_gates_the_urgent_repeat() {
        let mut rt = runtime(State::default());
        rt.update(|s, _| s.pane = SettingsPane::Alerts);
        rt.frame(0.0);
        choose(&mut rt, "sound-picker", "Glocke");
        assert!(rt.state.settings.sound_enabled);
        rt.frame(0.0);
        choose(&mut rt, "urgent-picker", "Vor dem Start");
        assert!(rt.state.settings.urgent_repeat_sound);
        rt.frame(0.0);
        choose(&mut rt, "sound-picker", "Aus");
        assert!(!rt.state.settings.sound_enabled);
        assert!(!rt.state.settings.urgent_repeat_sound);
    }

    #[test]
    fn a_profile_menu_cannot_apply_a_stale_choice_after_the_browser_changes() {
        let mut state = crate::demo::state();
        state.pane = SettingsPane::MenuBar;
        state.surface = crate::state::Surface::Settings;
        let mut rt = runtime(state);
        rt.frame(0.);
        press(&mut rt, "browser-profile-picker");
        rt.update(|s, _| {
            s.dispatch(Action::SetBrowser(BrowserKind::Safari));
        });
        rt.resolve_popup(Some("1")).unwrap();
        assert_eq!(rt.state.settings.browser.browser, BrowserKind::Safari);
        assert_eq!(rt.state.settings.browser.profile, None);
    }

    #[test]
    fn browser_choice_drops_an_incompatible_profile() {
        let mut rt = runtime(State::default());
        rt.update(|s, _| s.pane = SettingsPane::MenuBar);
        rt.frame(0.0);
        choose(&mut rt, "browser-picker", "Google Chrome");
        assert_eq!(rt.state.settings.browser.browser, BrowserKind::Chrome);
        rt.update(|s, _| s.settings.browser.profile = Some("p1".to_string()));
        rt.frame(0.0);
        choose(&mut rt, "browser-picker", "Safari");
        assert_eq!(rt.state.settings.browser.browser, BrowserKind::Safari);
        assert_eq!(rt.state.settings.browser.profile, None);
    }

    #[test]
    fn disclosed_calendar_and_account_controls_fit_the_content_column() {
        let mut state = crate::demo::state();
        state.pane = SettingsPane::Calendars;
        let mut rt = Runtime::new(state, runtime_view, (800., 560.), Env::new(false, 1.));
        rt.frame(0.);
        press(&mut rt, "account-acct-work-options");
        let work = calendar_key(
            &rt.state,
            crate::demo::WORK_ACCOUNT,
            crate::demo::WORK_CALENDAR,
        );
        press(&mut rt, &format!("{work}-options"));
        assert!(rt.find("alias-field").is_some() && rt.find("nickname-field").is_some());
        for field in rt
            .elements()
            .into_iter()
            .filter(|e| e.focusable && e.path.contains("calendars-pane"))
        {
            let [x, _, w, _] = field.rect;
            assert!(
                x >= 247.5 && x + w <= 760.5,
                "{:?} outside column: {:?}",
                field.key,
                field.rect
            );
        }
    }

    #[test]
    fn calendar_display_mode_edits_selection_and_alert_flag() {
        let mut state = State::default();
        state.accounts.push(account("a"));
        state.calendars.push(calendar("c", "a"));
        let mut rt = runtime(state);
        rt.frame(0.0);
        let key = calendar_key(&rt.state, "a", "c");
        press(&mut rt, &format!("{key}-options"));
        press(&mut rt, &format!("{key}-mode-1"));
        let row = rt.state.calendar("c").unwrap();
        assert!(row.selected);
        assert!(!row.alert_enabled);
        assert_eq!(row.display_mode(), DisplayMode::AgendaOnly);
        rt.frame(0.0);
        press(&mut rt, &format!("{key}-mode-2"));
        let row = rt.state.calendar("c").unwrap();
        assert!(!row.selected);
        assert_eq!(row.display_mode(), DisplayMode::Off);
    }

    #[test]
    fn pausing_an_account_keeps_its_calendar_choices() {
        let mut state = State::default();
        state.accounts.push(account("a"));
        state.calendars.push(calendar("c", "a"));
        let mut rt = runtime(state);
        rt.frame(0.0);
        press(&mut rt, "account-a-options");
        press(&mut rt, "account-a-enabled");
        assert!(!rt.state.account("a").unwrap().enabled);
        assert!(rt.state.calendar("c").unwrap().selected);
    }

    #[test]
    fn a_long_account_name_keeps_removal_actions_visible_and_bound_to_the_account() {
        let mut state = State::default();
        let mut long = account("first");
        long.display_name = "Studio mit sehr langem Namen ".repeat(120);
        let mut second = account("second");
        second.display_name = long.display_name.clone();
        state.accounts.extend([long, second]);
        state.pending_removal = Some("first".into());
        let mut rt = Runtime::new(state, runtime_view, size::SETTINGS, Env::new(false, 1.));
        rt.frame(0.);
        let (w, h) = rt.viewport();
        let dialog = rect_of(&rt, "removal-dialog");
        assert!(inside(dialog, [0., 0., w, h]), "{dialog:?}");
        for key in ["cancel-remove", "confirm-remove"] {
            assert!(inside(rect_of(&rt, key), dialog));
        }
        let (x, y) = rt.find("confirm-remove").unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| s.pending_removal = Some("second".into()));
        rt.frame(1. / 60.);
        rt.pointer_up(x, y);
        assert!(rt.state.effects.is_empty());
        assert_eq!(rt.state.pending_removal.as_deref(), Some("second"));
    }

    #[test]
    fn removal_needs_the_confirmation_dialog() {
        let mut state = State::default();
        state.accounts.push(account("a"));
        state.calendars.push(calendar("c", "a"));
        state.seed_google_clients_for_test(&["studio"], &[("a", "studio")]);
        let mut rt = runtime(state);
        rt.frame(0.0);
        press(&mut rt, "account-a-options");
        press(&mut rt, "remove-account-a");
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::RemoveClientAccount {
                client: "studio".into(),
                instance: rt.state.google_clients()[0].instance,
                account: "a".into()
            })
        );
        assert_eq!(rt.state.pending_removal.as_deref(), Some("a"));
        assert!(rt.find("confirm-remove").is_some());
        press(&mut rt, "confirm-remove");
        assert_eq!(rt.state.last_action(), Some(&Action::ConfirmRemoveAccount));
        assert!(rt.state.pending_removal.is_none());
        assert_eq!(
            rt.state.effects,
            vec![crate::state::Effect::RemoveAccount("a".into())]
        );
        assert_eq!(rt.state.account_client_id("a"), Some("studio"));
        assert!(
            rt.state.account("a").is_some() && rt.state.calendar("c").is_some(),
            "the account stays until the session confirms the removal"
        );
    }

    #[test]
    fn only_an_empty_client_can_be_removed_after_explicit_confirmation() {
        let mut state = State::default();
        state.accounts.push(account("first"));
        state.calendars.push(calendar("primary", "first"));
        state.seed_google_clients_for_test(&["studio", "spare"], &[("first", "studio")]);
        let clients = state.google_clients();
        let remove = format!("client-{}-remove", clients[1].instance);
        let mut rt = Runtime::new(state, runtime_view, size::SETTINGS, Env::new(false, 1.));
        rt.frame(0.);
        assert!(
            rt.find(&format!("client-{}-remove", clients[0].instance))
                .is_none()
        );
        press(&mut rt, &remove);
        assert_eq!(rt.state.pending_client_removal(), Some("spare"));
        assert!(rt.state.effects.is_empty());
        let name = calendars::client_title(&clients[1]);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.path.contains("removal-details")
                    && e.text.as_ref().is_some_and(|s| s.contains(&name)))
        );
        press(&mut rt, "cancel-remove");
        assert!(rt.state.pending_client_removal().is_none());
        assert_eq!(rt.state.google_clients(), clients);
        press(&mut rt, &remove);
        press(&mut rt, "confirm-remove");
        assert!(rt.state.pending_client_removal().is_none());
        assert_eq!(rt.state.google_clients(), clients[..1]);
        assert_eq!(rt.state.account_client_id("first"), Some("studio"));
        assert!(rt.state.calendars[0].selected);
    }

    #[test]
    fn client_hints_distinguish_same_project_and_reject_non_identifiers() {
        let ids = [
            "1234567890-abcd.apps.googleusercontent.com",
            "1234567890-wxyz.apps.googleusercontent.com",
            "/private/example.json",
        ];
        let mut state = State::default();
        state.seed_google_clients_for_test(&ids, &[]);
        let clients = state.google_clients();
        let mut rt = runtime(state);
        rt.frame(0.);
        // Only the removal dialog needs to tell clients apart beyond their name.
        let title = |i: usize| calendars::client_title(&clients[i]);
        assert!(title(0).contains("1234…"), "{}", title(0));
        assert_ne!(
            title(0).split_once('(').unwrap().1,
            title(1).split_once('(').unwrap().1
        );
        assert!(!title(2).contains("private"));
        assert!(
            rt.elements().iter().all(|e| !e
                .text
                .as_deref()
                .unwrap_or_default()
                .contains("/private"))
        );
    }

    #[test]
    fn unbound_accounts_cannot_request_provider_removal() {
        let mut state = State::default();
        state.accounts.push(account("orphan"));
        state.seed_google_clients_for_test(&["studio"], &[]);
        let mut rt = runtime(state);
        rt.frame(0.);
        press(&mut rt, "account-orphan-options");
        for key in ["reconnect-account-orphan", "remove-account-orphan"] {
            if rt.find(key).is_some() {
                press(&mut rt, key);
            }
            assert!(rt.state.pending_removal.is_none());
            assert!(rt.state.effects.is_empty());
            assert!(rt.state.take_client_commands().is_empty());
        }
    }

    #[test]
    fn multiclient_scene_places_interleaved_accounts_inside_their_own_client() {
        let state = crate::demo::multiclient();
        let clients = state.google_clients();
        assert_eq!(clients.len(), 2);
        let mut rt = Runtime::new(state, runtime_view, size::SETTINGS, Env::new(false, 1.));
        rt.frame(0.);
        let elements = rt.elements();
        for (client, accounts) in clients.iter().zip([
            [crate::demo::WORK_ACCOUNT, "acct-team"],
            [crate::demo::PERSONAL_ACCOUNT, "acct-club"],
        ]) {
            let key = format!("client-{}", client.instance);
            let group = elements
                .iter()
                .find(|e| e.key.as_deref() == Some(key.as_str()))
                .unwrap();
            let prefix = format!("{}/", group.path);
            let nested: Vec<_> = elements
                .iter()
                .filter(|e| e.path.starts_with(&prefix))
                .filter_map(|e| e.key.as_deref()?.strip_prefix("account-group-"))
                .collect();
            assert_eq!(nested, accounts);
            for switch in elements
                .iter()
                .filter(|e| e.path.starts_with(&prefix) && e.role == "switch")
            {
                let [x, _, w, _] = switch.rect;
                let right_inset = group.rect[0] + group.rect[2] - x - w;
                assert!(
                    (right_inset - 12.).abs() < 0.5,
                    "switch inset: {right_inset}"
                );
            }
        }
        assert!(rt.state.effects.is_empty());
    }

    #[test]
    fn the_add_panel_opens_in_view_from_the_end_of_a_long_list() {
        let mut state = State::default();
        state.seed_google_clients_for_test(&["1", "2", "3", "4", "5", "6", "7", "8"], &[]);
        let clients = state.google_clients();
        let last = format!("client-{}-renew", clients[7].instance);
        let mut rt = Runtime::new(state, runtime_view, (800., 400.), Env::new(false, 1.));
        rt.frame(0.);
        let list = [248., 80., 512., 288.];
        assert!(!inside(rect_of(&rt, &last), list));
        rt.wheel(490., 225., -1200.);
        rt.frame(crate::testkit::FRAME);
        rt.frame(0.5);
        assert!(inside(rect_of(&rt, &last), list));
        press(&mut rt, "add-toggle");
        rt.frame(0.5);
        for key in [
            "import-desktop-json",
            "google-client-field",
            "save-client-id",
        ] {
            assert!(
                inside(rect_of(&rt, key), list),
                "{key}: {:?}",
                rect_of(&rt, key)
            );
        }
        press(&mut rt, "add-toggle");
        press(&mut rt, &last);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::ReimportGoogleClientJson {
                client: "8".into(),
                instance: clients[7].instance,
            })
        );
        assert_eq!(rt.state.google_clients().len(), clients.len());
        assert!(rt.state.google_clients().iter().all(|c| !c.connecting));
    }

    #[test]
    fn resetting_the_settings_asks_first_and_cancelling_changes_nothing() {
        let mut state = crate::demo::state();
        state.pane = SettingsPane::General;
        state.settings.default_lead = 300;
        state.effects.clear();
        let accounts = state.accounts.len();
        let mut rt = Runtime::new(state, runtime_view, size::SETTINGS, Env::new(false, 1.));
        rt.frame(0.);
        press(&mut rt, "restore-defaults");
        assert_eq!(role_of(&rt, "removal-dialog"), "alertdialog");
        assert_eq!(rt.state.settings.default_lead, 300);
        press(&mut rt, "cancel-remove");
        assert!(rt.find("confirm-remove").is_none());
        assert_eq!(rt.state.settings.default_lead, 300);
        assert!(rt.state.effects.is_empty());
        press(&mut rt, "restore-defaults");
        press(&mut rt, "confirm-remove");
        assert_eq!(rt.state.settings.default_lead, 120);
        assert_eq!(rt.state.accounts.len(), accounts);
        assert!(!rt.state.edit.pending_defaults);
    }

    #[test]
    fn only_one_confirmation_is_open_and_the_page_behind_it_is_out_of_reach() {
        let mut state = shared_calendar_id();
        state.seed_google_clients_for_test(&["studio", "empty"], &[("work", "studio")]);
        let empty = state.google_clients()[1].clone();
        let mut rt = runtime(state);
        let open = |s: &State| {
            [
                s.edit.pending_defaults,
                s.pending_removal.is_some(),
                s.pending_client_removal().is_some(),
            ]
        };
        let asks: [&dyn Fn(&mut State); 3] = [
            &|s| s.ask_to_restore_defaults(),
            &|s| {
                s.dispatch(Action::RemoveAccount("work".into()));
            },
            &|s| {
                s.dispatch(Action::RemoveGoogleClient {
                    client: empty.id.clone(),
                    instance: empty.instance,
                });
            },
        ];
        for first in 0..3 {
            for second in 0..3 {
                rt.update(|s, _| {
                    asks[first](s);
                    asks[second](s);
                });
                let mut only = [false; 3];
                only[second] = true;
                assert_eq!(open(&rt.state), only, "{first} then {second}");
                rt.frame(0.5);
                press(&mut rt, "cancel-remove");
                rt.frame(0.5);
                assert_eq!(open(&rt.state), [false; 3], "nothing waits underneath");
                assert!(rt.find("confirm-remove").is_none());
            }
        }

        let focusable = |rt: &Runtime<State>, key: &str| {
            rt.elements()
                .into_iter()
                .any(|e| e.key.as_deref() == Some(key) && e.focusable)
        };
        assert!(focusable(&rt, "add-toggle"));
        rt.update(|s, _| s.ask_to_restore_defaults());
        rt.frame(0.5);
        assert!(!focusable(&rt, "add-toggle"), "the page is inert");
        assert!(focusable(&rt, "cancel-remove"));
    }

    #[test]
    fn renewal_targets_only_the_chosen_client_and_replacement_invalidates_a_held_press() {
        let mut state = shared_calendar_id();
        state.seed_google_clients_for_test(
            &["studio", "private"],
            &[("work", "studio"), ("personal", "private")],
        );
        let clients = state.google_clients();
        let target = &clients[1];
        let key = format!("client-{}-renew", target.instance);
        let mut rt = runtime(state);
        rt.frame(0.);
        press(&mut rt, "account-personal-options");
        press(&mut rt, &key);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::ReimportGoogleClientJson {
                client: target.id.clone(),
                instance: target.instance,
            })
        );
        assert_eq!(rt.state.google_clients(), clients);
        assert_eq!(rt.state.take_client_commands().len(), 1);
        let (x, y) = rt.find(&key).unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            s.replace_google_client(&target.id).unwrap();
        });
        rt.frame(crate::testkit::FRAME);
        rt.pointer_up(x, y);
        rt.frame(crate::testkit::FRAME);
        assert!(rt.state.take_client_commands().is_empty());
        assert_ne!(rt.state.google_clients()[1].instance, target.instance);
        assert_eq!(rt.state.google_clients()[0], clients[0]);
        assert_eq!(rt.state.account_client_id("personal"), Some("private"));
        assert!(rt.state.calendars.iter().all(|c| c.selected));
    }

    #[test]
    fn a_held_cancel_cannot_cancel_a_later_attempt_on_the_same_client() {
        let mut state = State::default();
        state.seed_google_clients_for_test(&["studio"], &[]);
        let instance = state.google_clients()[0].instance;
        let mut rt = runtime(state);
        rt.frame(0.);
        press(&mut rt, &format!("client-{instance}-add"));
        let old = rt.state.google_clients()[0].attempt.unwrap();
        let (x, y) = rt.find(&format!("client-{instance}-cancel")).unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            s.google_client_mut("studio").unwrap().attempt = Some(old + 1);
        });
        rt.frame(crate::testkit::FRAME);
        rt.pointer_up(x, y);
        rt.frame(crate::testkit::FRAME);
        assert_eq!(rt.state.google_clients()[0].attempt, Some(old + 1));
    }

    #[test]
    fn held_add_account_does_not_follow_the_next_client_into_the_same_row() {
        let mut state = State::default();
        state.seed_google_clients_for_test(&["first", "second"], &[]);
        let clients = state.google_clients();
        let mut rt = runtime(state);
        rt.frame(0.);
        let (x, y) = rt
            .find(&format!("client-{}-add", clients[0].instance))
            .unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            s.dispatch(Action::RemoveGoogleClient {
                client: clients[0].id.clone(),
                instance: clients[0].instance,
            });
            s.dispatch(Action::ConfirmRemoveGoogleClient {
                client: clients[0].id.clone(),
                instance: clients[0].instance,
            });
        });
        rt.frame(crate::testkit::FRAME);
        let remaining = rt.state.google_clients();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "second");
        rt.state.take_effects();
        rt.pointer_up(x, y);
        rt.frame(crate::testkit::FRAME);
        assert!(rt.state.effects.is_empty());
        assert_eq!(rt.state.google_clients(), remaining);
    }

    #[test]
    fn a_held_confirmation_cannot_transfer_to_a_different_client() {
        let mut state = State::default();
        state.seed_google_clients_for_test(&["studio", "spare"], &[]);
        let clients = state.google_clients();
        let mut rt = runtime(state);
        rt.frame(0.);
        press(&mut rt, &format!("client-{}-remove", clients[0].instance));
        let (x, y) = rt.find("confirm-remove").unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            s.dispatch(Action::CancelRemoveGoogleClient);
            s.dispatch(Action::RemoveGoogleClient {
                client: clients[1].id.clone(),
                instance: clients[1].instance,
            });
        });
        rt.frame(1. / 60.);
        rt.pointer_up(x, y);
        rt.frame(1. / 60.);
        assert_eq!(rt.state.pending_client_removal(), Some("spare"));
        assert_eq!(rt.state.google_clients(), clients);
        assert!(rt.state.effects.is_empty());
    }

    #[test]
    fn client_import_is_available_before_configuration_without_global_sign_in() {
        let mut rt = runtime(State::default());
        rt.frame(0.);
        assert_eq!(rt.find_all_by_role("button", "JSON-Datei wählen…").len(), 1);
        assert!(rt.find("add-account").is_none());
        assert!(rt.state.effects.is_empty());
    }

    #[test]
    fn connected_calendars_heading_adds_json_without_starting_sign_in() {
        let mut state = State::default();
        state.settings.has_client_configuration = true;
        state.accounts.push(account("first"));
        state.calendars.push(calendar("primary", "first"));
        state.seed_google_clients_for_test(&["studio"], &[("first", "studio")]);
        let mut rt = Runtime::new(state, runtime_view, size::SETTINGS, Env::new(true, 1.0));
        rt.frame(0.0);
        let (width, height) = rt.viewport();
        press(&mut rt, "add-toggle");
        let buttons = rt.find_all_by_role("button", "JSON-Datei wählen…");
        assert_eq!(buttons.len(), 1);
        let [x, y, w, h] = buttons[0].rect;
        assert!(
            x >= 0. && y >= 0. && w > 0. && h > 0. && x + w <= width && y + h <= height,
            "JSON import clipped: {x},{y} {w}x{h} in {width}x{height}"
        );
        assert!(
            y >= rect_of(&rt, "heading")[1] + rect_of(&rt, "heading")[3],
            "the panel opens below the heading"
        );
        let before = rt.state.google_clients();
        press(&mut rt, "import-desktop-json");
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::ImportGoogleClientJson)
        );
        assert_eq!(
            rt.state.take_effects(),
            vec![crate::state::Effect::ImportDesktopJson]
        );
        assert_eq!(rt.state.google_clients(), before);
        assert!(rt.state.account("first").is_some());
        assert_eq!(rt.state.account_client_id("first"), Some("studio"));
    }

    #[test]
    fn a_long_account_name_keeps_every_account_control_inside_the_window() {
        let mut state = State::default();
        state.settings.has_client_configuration = true;
        let mut long = account("a");
        long.display_name =
            "A very long synthetic account display name that fills the whole header row".into();
        state.accounts.push(long);
        state.calendars.push(calendar("c", "a"));
        state.seed_google_clients_for_test(&["studio"], &[("a", "studio")]);
        let mut rt = runtime(state);
        rt.frame(0.0);
        let (width, _) = rt.viewport();
        press(&mut rt, "account-a-options");
        for key in [
            "reconnect-account-a",
            "nickname-field",
            "remove-account-a",
            "account-a-enabled",
        ] {
            crate::testkit::reveal(&mut rt, key);
            let rect = rt
                .elements()
                .into_iter()
                .find(|element| element.key.as_deref() == Some(key))
                .map(|element| element.rect)
                .unwrap();
            assert!(
                rect[0] >= 0.0 && rect[0] + rect[2] <= width,
                "{key} is outside the {width}pt window: {rect:?}"
            );
        }
    }

    #[test]
    fn an_account_without_an_email_shows_a_safe_identity() {
        let mut state = State::default();
        state.settings.has_client_configuration = true;
        let mut fresh = account("a");
        fresh.email = String::new();
        let identity = fresh.display_identity();
        state.accounts.push(fresh);
        let mut rt = runtime(state);
        rt.frame(0.0);
        let subtitles: Vec<String> = rt
            .elements()
            .into_iter()
            .filter(|element| element.path.contains("account-a-options"))
            .filter_map(|element| element.text)
            .filter(|text| text.contains("Aktiv") || text.contains('·'))
            .collect();
        assert_eq!(subtitles, vec![identity], "a fresh account has an identity");
    }

    #[test]
    fn the_add_only_client_id_field_reopens_empty_beside_saved_clients() {
        let mut state = State::default();
        state.seed_google_clients_for_test(&["saved-client.apps.googleusercontent.com"], &[]);
        // What a load does once the file has been read.
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        press(&mut rt, "add-toggle");
        let field = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("google-client-field"))
            .expect("the developer setup carries the client id field");
        assert!(field.text.as_deref().unwrap_or_default().is_empty());
        assert!(rt.state.edit.google_client_id.text.is_empty());
        assert_eq!(
            rt.state.google_clients()[0].id,
            "saved-client.apps.googleusercontent.com"
        );
    }

    #[test]
    fn an_unsaved_client_id_edit_survives_an_unrelated_change() {
        let mut state = State::default();
        state.settings.google_client_id = "saved-client".into();
        state.settings.has_client_configuration = true;
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        press(&mut rt, "add-toggle");
        rt.update(|s, _| {
            s.edit.google_client_id = rune::TextEdit::new(String::from("typed-by-hand"))
        });
        rt.state.dispatch(Action::SetLead(300));
        rt.frame(0.0);
        assert_eq!(rt.state.edit.google_client_id.text, "typed-by-hand");
        assert_eq!(rt.state.settings.google_client_id, "saved-client");
    }

    #[test]
    fn applying_an_untouched_field_keeps_the_saved_client_id() {
        let mut state = State::default();
        state.seed_google_clients_for_test(&["saved-client"], &[]);
        let before = state.google_clients();
        state.refresh();
        let mut rt = runtime(state);
        rt.frame(0.0);
        press(&mut rt, "add-toggle");
        press(&mut rt, "save-client-id");
        assert_eq!(rt.state.google_clients(), before);
        assert!(rt.state.effects.is_empty());
    }

    #[test]
    fn manual_add_preserves_the_original_binding_and_ignores_blank_and_duplicate_ids() {
        let mut state = State::default();
        state.accounts.push(account("first"));
        state.seed_google_clients_for_test(&["saved-client"], &[("first", "saved-client")]);
        let original = state.google_clients().remove(0);
        let mut rt = runtime(state);
        rt.frame(0.0);
        press(&mut rt, "add-toggle");
        for (input, count) in [
            ("  ", 1),
            (" saved-client ", 1),
            (" second-client ", 2),
            ("second-client", 2),
        ] {
            rt.update(|s, _| s.edit.google_client_id = rune::TextEdit::new(input.to_owned()));
            rt.frame(0.);
            press(&mut rt, "save-client-id");
            let clients = rt.state.google_clients();
            assert_eq!(clients.len(), count);
            assert_eq!(clients[0].instance, original.instance);
            assert!(clients[0].ready);
            assert!(clients.iter().all(|c| !c.connecting));
            assert_eq!(rt.state.account_client_id("first"), Some("saved-client"));
        }
        assert_eq!(rt.state.google_clients()[1].id, "second-client");
    }

    #[test]
    fn the_developer_setup_says_the_client_id_is_manual() {
        let mut rt = runtime(State::default());
        rt.frame(0.0);
        assert!(rt.find("google-client-field").is_none());
        press(&mut rt, "add-toggle");
        let texts: Vec<String> = rt
            .elements()
            .into_iter()
            .filter_map(|element| element.text)
            .collect();
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("included with the app")),
            "nothing is bundled: {texts:?}"
        );
        assert!(
            rt.find_all_by_role("textbox", "OAuth-Desktop-Client-ID hinzufügen")
                .len()
                == 1,
            "{texts:?}"
        );
        assert!(
            rt.find_all_by_role("button", "Client hinzufügen").len() == 1,
            "the manual entry explicitly adds a client: {texts:?}"
        );
    }

    #[test]
    fn add_account_is_disabled_without_a_client_id() {
        let mut rt = runtime(State::default());
        rt.frame(0.0);
        assert!(rt.find_all_by_role("button", "Konto hinzufügen").is_empty());
        assert!(
            !rt.state.warnings.connecting && rt.state.effects.is_empty(),
            "no client configuration can start a sign-in"
        );
    }

    /// Two accounts that both report a calendar with the raw id `primary`.
    fn shared_calendar_id() -> State {
        let mut state = State::default();
        state.settings.has_client_configuration = true;
        state.accounts.push(account("work"));
        state.accounts.push(account("personal"));
        state.calendars.push(calendar("primary", "work"));
        state.calendars.push(calendar("primary", "personal"));
        state
    }

    #[test]
    fn new_google_accounts_identify_equal_calendar_names_without_a_saved_email() {
        let mut state = State::default();
        for id in ["studio@example.com", "privat@example.com"] {
            state.accounts.push(Account {
                id: id.into(),
                display_name: "Team".into(),
                email: String::new(),
                enabled: true,
            });
            let mut item = calendar("primary", id);
            item.display_name = "Team".into();
            state.calendars.push(item);
        }
        let mut rt = runtime(state);
        rt.frame(0.);
        for id in ["studio@example.com", "privat@example.com"] {
            assert_eq!(
                text_of(&rt, &format!("account-{id}-email")).as_deref(),
                Some(id)
            );
            let label = format!("Team · {id}");
            assert_eq!(rt.find_all_by_role("switch", &label).len(), 1, "{label}");
            assert_eq!(
                rt.find_all_by_role("button", &format!("{label}, Kalenderoptionen"))
                    .len(),
                1
            );
        }
        rt.click_by_role("switch", "Team · privat@example.com");
        rt.frame(0.);
        assert!(rt.state.calendars[0].selected);
        assert!(!rt.state.calendars[1].selected);
    }

    #[test]
    fn opaque_account_ids_never_reach_visible_names_or_removal_copy() {
        let mut state = State::default();
        let ids = ["opaque-0001", "opaque-0002"];
        for id in ids {
            state.accounts.push(Account {
                id: id.into(),
                display_name: id.into(),
                email: String::new(),
                enabled: true,
            });
            let mut item = calendar("primary", id);
            item.display_name = "Team".into();
            state.calendars.push(item);
        }
        state.seed_google_clients_for_test(&["studio"], &[(ids[0], "studio"), (ids[1], "studio")]);
        let mut rt = runtime(state);
        rt.frame(0.);
        for account in &rt.state.accounts {
            let identity = account.display_identity();
            assert_eq!(
                rt.find_all_by_role("switch", &format!("Team · {identity}"))
                    .len(),
                1
            );
        }
        press(&mut rt, "account-opaque-0002-options");
        press(&mut rt, "remove-account-opaque-0002");
        let copy = rt
            .elements()
            .into_iter()
            .flat_map(|e| [e.text, e.label])
            .flatten()
            .collect::<Vec<_>>()
            .join("\n");
        for id in ids {
            assert!(!copy.contains(id), "exposed account identifier {id}");
        }
        assert!(copy.contains(&format!(
            "Keine Erinnerungen mehr für {}",
            rt.state.accounts[1].display_identity()
        )));
    }

    #[test]
    fn a_unique_calendar_stays_scoped_when_another_account_takes_its_raw_id() {
        let mut state = shared_calendar_id();
        let replacement = state.calendars.pop().unwrap();
        let original = state.calendars[0].clone();
        let selector = state.calendar_selector(&original);
        assert_eq!(selector, state.calendar_scope(&original));
        let mut rt = runtime(state);
        rt.frame(0.);
        press(&mut rt, &format!("calendar-{selector}-options"));
        let key = format!("calendar-{selector}-enabled");
        let (x, y) = rt.find(&key).unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            s.calendars = vec![replacement.clone()];
            s.refresh();
        });
        rt.frame(1. / 60.);
        rt.pointer_up(x, y);
        rt.frame(1. / 60.);
        assert!(rt.find(&key).is_none());
        assert!(rt.find("alias-field").is_none());
        assert!(
            rt.state.calendars[0].selected,
            "the in-flight press must be cancelled"
        );
        let current = calendar_key(&rt.state, "personal", "primary");
        assert!(rt.find(&format!("{current}-enabled")).is_some());
        rt.state.dispatch(Action::SetCalendarSelected {
            calendar: selector,
            selected: false,
        });
        assert!(rt.state.calendars[0].selected);
    }

    #[test]
    fn a_shared_calendar_id_gets_one_reachable_control_per_account() {
        let mut rt = runtime(shared_calendar_id());
        rt.frame(0.0);
        let mut seen = std::collections::BTreeSet::new();
        for element in rt.elements() {
            let interactive = matches!(
                element.role,
                "button" | "switch" | "checkbox" | "radio" | "slider" | "combobox" | "text_input"
            );
            if let Some(key) = element.key.clone()
                && interactive
            {
                assert!(seen.insert(key.clone()), "duplicate control key {key}");
            }
        }

        let personal_key = calendar_key(&rt.state, "personal", "primary");
        let work_key = calendar_key(&rt.state, "work", "primary");
        press(&mut rt, &format!("{personal_key}-options"));
        press(&mut rt, &format!("{personal_key}-mode-2"));
        let personal = rt
            .state
            .calendars
            .iter()
            .find(|calendar| calendar.account_id == "personal")
            .unwrap();
        let work = rt
            .state
            .calendars
            .iter()
            .find(|calendar| calendar.account_id == "work")
            .unwrap();
        assert_eq!(personal.display_mode(), DisplayMode::Off);
        assert_eq!(work.display_mode(), DisplayMode::AlertsAndAgenda);

        rt.frame(0.0);
        press(&mut rt, &format!("{work_key}-options"));
        press(&mut rt, &format!("{work_key}-type-Birthday"));
        let work = rt
            .state
            .calendars
            .iter()
            .find(|calendar| calendar.account_id == "work")
            .unwrap();
        let personal = rt
            .state
            .calendars
            .iter()
            .find(|calendar| calendar.account_id == "personal")
            .unwrap();
        assert!(
            work.options
                .includes_type(crate::state::EventType::Birthday)
        );
        assert!(
            !personal
                .options
                .includes_type(crate::state::EventType::Birthday)
        );
    }

    #[test]
    fn an_account_row_restarts_its_own_sign_in() {
        let mut state = State::default();
        state.settings.has_client_configuration = true;
        state.accounts.push(account("a"));
        state.accounts.push(account("b"));
        state
            .seed_google_clients_for_test(&["first", "second"], &[("a", "first"), ("b", "second")]);
        let mut rt = runtime(state);
        rt.frame(0.0);
        press(&mut rt, "account-b-options");
        press(&mut rt, "reconnect-account-b");
        let clients = rt.state.google_clients();
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::ReconnectClientAccount {
                client: "second".into(),
                instance: clients[1].instance,
                account: "b".into()
            })
        );
        assert!(!clients[0].connecting && clients[1].connecting);
        assert!(clients[1].attempt.is_some());
        assert_eq!(rt.state.account_client_id("b"), Some("second"));
    }

    #[test]
    fn a_sign_in_in_progress_can_be_cancelled_from_settings() {
        let mut state = State::default();
        state.seed_google_clients_for_test(&["first", "second"], &[]);
        let clients = state.google_clients();
        let key = format!("client-{}", clients[1].instance);
        let mut rt = runtime(state);
        rt.frame(0.0);
        press(&mut rt, &format!("{key}-add"));
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::AddAccountForClient {
                client: "second".into(),
                instance: clients[1].instance
            })
        );
        let attempt = rt.state.google_clients()[1].attempt.unwrap();
        assert!(
            rt.find(&format!("client-{}-cancel", clients[0].instance))
                .is_none()
        );
        press(&mut rt, &format!("{key}-cancel"));
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::CancelClientConnect {
                client: "second".into(),
                instance: clients[1].instance,
                attempt
            })
        );
        assert!(rt.state.google_clients()[1].attempt.is_none());
        assert_eq!(rt.state.google_clients()[0], clients[0]);
    }

    #[test]
    fn the_calendars_pane_drops_the_banner_its_account_rows_already_explain() {
        let mut state = crate::demo::multiclient();
        state.diagnostics = Default::default();
        state.pane = SettingsPane::Calendars;
        state.warnings.status = Some(
            "2 calendar accounts could not be refreshed. Saved meetings are shown where available."
                .into(),
        );
        let accounts = [state.accounts[0].id.clone(), state.accounts[1].id.clone()];
        let mut rt = runtime(state);
        for account in accounts {
            rt.frame(0.);
            assert!(
                rt.find("connect-warning").is_some(),
                "a failed account has no explanation yet"
            );
            rt.update(|s, _| {
                s.diagnostics.record(
                    &account,
                    None,
                    Some(shield_engine::sync::Failure::Reconnect),
                    1,
                    None,
                );
            });
        }
        rt.frame(0.);
        assert!(rt.find("connect-warning").is_none());
        rt.update(|s, _| s.pane = SettingsPane::General);
        rt.frame(0.);
        assert_eq!(
            text_of(&rt, "message").as_deref(),
            Some("2 Konten nicht aktuell. Öffne „Kalender“.")
        );
    }

    #[test]
    fn sync_warning_is_actionable_in_german_instead_of_the_generic_failure() {
        assert!(sync_status("2 calendar accounts could not be refreshed. Saved meetings are shown where available.").contains("Konten"));
        let mut state = State::default();
        let english = "A calendar refresh failed. Saved meetings are shown where available.";
        state.warnings.status = Some(english.into());
        let mut rt = runtime(state);
        rt.frame(0.);
        let message = text_of(&rt, "message").unwrap();
        assert!(!message.contains(english));
        assert!(
            message.contains("nicht aktuell") && message.contains("Kalender"),
            "{message}"
        );
    }

    #[test]
    fn the_general_pane_offers_anonymous_export_without_opening_a_picker_on_render() {
        let state = State {
            pane: SettingsPane::General,
            ..State::default()
        };
        let mut rt = Runtime::new(state, runtime_view, size::SETTINGS, Env::new(true, 1.0));
        rt.frame(0.);
        let [x, y, w, h] = rect_of(&rt, "export-diagnostics");
        assert!(x >= 248. && x + w <= 760.5 && y >= 92. && y + h <= 528.);
        assert!(rt.file_dialog().is_none());
        assert!(rt.state.effects.is_empty());
        press(&mut rt, "export-diagnostics");
        assert!(
            rt.file_dialog().is_none(),
            "a demo cannot open a native picker"
        );
        assert!(rt.state.effects.is_empty());
        assert!(
            rt.state
                .edit
                .diagnostic_export_status
                .as_deref()
                .is_some_and(|s| s.contains("Demomodus"))
        );
    }

    #[test]
    fn the_connect_status_is_visible_from_every_pane() {
        let mut rt = runtime(State::default());
        for pane in SettingsPane::ALL {
            rt.update(|s, _| {
                s.pane = pane;
                s.warnings.status = Some("Calendar sync is not available in this build.".into());
            });
            rt.frame(0.0);
            assert!(rt.find("connect-warning").is_some(), "{pane:?}");
        }
    }

    #[test]
    fn recovery_and_a_long_sync_message_keep_pane_controls_reachable() {
        let mut state = crate::demo::state();
        state.pane = SettingsPane::Alerts;
        state.warnings.persistence = true;
        state.warnings.status = Some("Kalender konnte nicht aktualisiert werden. ".repeat(70));
        let mut rt = Runtime::new(state, runtime_view, (800., 560.), Env::new(false, 1.));
        rt.frame(0.);
        let warning = rect_of(&rt, "connect-warning");
        assert!(
            warning[3] > 0. && warning[3] <= 96.,
            "warning must have a bounded viewport: {warning:?}"
        );
        let before = rect_of(&rt, "message");
        assert!(before[2] <= warning[2]);
        rt.wheel(warning[0] + 12., warning[1] + 10., -80.);
        rt.frame(1. / 60.);
        assert!(
            rect_of(&rt, "message")[1] < before[1],
            "the entire warning must scroll: {before:?}"
        );
        assert!(inside(rect_of(&rt, "lead-picker"), [0., 0., 800., 560.]));
        choose(&mut rt, "lead-picker", "5 Minuten");
        assert_eq!(rt.state.settings.default_lead, 300);
        press(&mut rt, "retry-persistence");
        assert!(!rt.state.warnings.persistence);
    }

    #[test]
    fn retry_is_reachable_from_any_pane_and_clears_the_banner() {
        let mut rt = runtime(State::default());
        rt.update(|s, _| s.warnings.persistence = true);
        for pane in SettingsPane::ALL {
            rt.update(|s, _| s.pane = pane);
            rt.frame(0.0);
            assert!(rt.find("retry-persistence").is_some(), "{pane:?}");
        }
        press(&mut rt, "retry-persistence");
        assert!(!rt.state.warnings.persistence);
    }

    #[test]
    fn settings_edits_do_not_touch_other_calendar_overrides() {
        let mut state = State::default();
        state.accounts.push(account("a"));
        state.calendars.push(calendar("c", "a"));
        state.calendars.push(calendar("d", "a"));
        state.calendar_mut("d").unwrap().lead_override = Some(300);
        let mut rt = runtime(state);
        rt.frame(0.0);
        let key = calendar_key(&rt.state, "a", "c");
        press(&mut rt, &format!("{key}-options"));
        press(&mut rt, &format!("{key}-lead-4"));
        assert_eq!(rt.state.calendar("c").unwrap().lead_override, Some(900));
        assert_eq!(rt.state.calendar("d").unwrap().lead_override, Some(300));
    }

    #[test]
    fn defaults_keep_only_the_client_configuration() {
        let mut state = State {
            settings: Settings {
                google_client_id: "client".into(),
                has_client_configuration: true,
                ..Settings::default()
            },
            ..State::default()
        };
        state.dispatch(Action::RestoreDefaults);
        assert_eq!(state.settings.google_client_id, "client");
        assert!(state.settings.has_client_configuration);
        assert_eq!(state.settings.default_lead, 120);
    }
}
