//! One orange warning beside the month, and the German status panel behind it.
//!
//! The agenda has exactly one status control. It appears only while something needs attention:
//! an unhealthy protection level, a stale or incomplete calendar, a warning, a failed launch or
//! presentation mode. Opening it shows every risk in German with the remedy that fits. The
//! panel reproduces the health block the agenda used to show: the same copy control, the same
//! refresh, reconnect and settings actions, the same warning and coverage semantics.
//!
//! The panel reads [`State`] only. Its controls dispatch through [`Action`], so it can never
//! refresh, reconnect or relaunch on its own. The producer's diagnostic strings stay intact
//! for copying; the disclosure translates the known messages for display.

use rune::tok::{motion, type_};
use rune::{El, Icon, TextStyle, col, el, icon, row, text};

use crate::state::{Action, AgendaCoverage, HealthAction, HealthLevel, State};
use crate::ui;

use super::coverage::Coverage;

// ---------------------------------------------------------------------------------------------
// Icons (drawn as SVG, like the agenda's own set, so the panel needs no icon font).
// ---------------------------------------------------------------------------------------------

const WARNING: Icon = Icon {
    name: "status-warning",
    view: 24.0,
    body: r#"<path d="M12 4.5 21 20H3Z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/><path d="M12 9.8v4.6" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><circle cx="12" cy="17" r="0.9" fill="currentColor"/>"#,
};
const BELL_OFF: Icon = Icon {
    name: "status-bell-off",
    view: 24.0,
    body: r#"<path d="M7 9a5 5 0 0 1 8.6-3.5M18 10.5V16l1.6 2.2H8.4" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/><path d="M5 10.5v5.5L3.6 18.2h9" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/><path d="m3 3 18 18" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>"#,
};
const COPY: Icon = Icon {
    name: "status-copy",
    view: 24.0,
    body: r#"<rect x="9" y="9" width="11" height="11" rx="2" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M15 9V5.5A1.5 1.5 0 0 0 13.5 4H5.5A1.5 1.5 0 0 0 4 5.5v8A1.5 1.5 0 0 0 5.5 15H9" fill="none" stroke="currentColor" stroke-width="1.6"/>"#,
};

// ---------------------------------------------------------------------------------------------
// Risks
// ---------------------------------------------------------------------------------------------

/// Every distinct reason the agenda has to ask for attention.
///
/// One control covers all of them, so a second failure never adds a second orange mark. The
/// fields are also the panel's checklist: each one names its own German line and remedy.
#[derive(Clone, Copy, Debug, Default)]
struct Risk {
    /// The protection summary is not healthy.
    health: bool,
    /// Settings could not be read or saved.
    persistence: bool,
    /// Notifications are unavailable.
    notification: bool,
    /// A short error status, such as a failed refresh.
    error: bool,
    /// Visible meetings came from the local cache.
    cache: bool,
    /// The last complete fetch is older than the sync window allows.
    stale: bool,
    /// A refresh left some selected calendars or part of the day incomplete.
    coverage: bool,
    /// A Google sign-in is in progress. Informational; the panel still names it.
    connecting: bool,
    /// Full-screen alert overlays are hidden.
    presentation: bool,
    /// A launch failed and waits for a new, explicit choice.
    browser: bool,
}

impl Risk {
    fn of(state: &State) -> Self {
        let coverage = state.agenda_coverage();
        // A completion the clock has overtaken is a stale fetch, not partial calendar data.
        let stale = state.warnings.agenda_coverage == AgendaCoverage::Complete
            && coverage == AgendaCoverage::Partial;
        Self {
            health: state.health.level != HealthLevel::Healthy,
            persistence: state.warnings.persistence,
            notification: state.warnings.notification.is_some(),
            error: state.warnings.status.is_some(),
            cache: state.events.iter().any(|event| event.from_cache),
            stale,
            coverage: matches!(coverage, AgendaCoverage::Partial | AgendaCoverage::Unknown)
                && !stale,
            connecting: state.warnings.connecting,
            presentation: state.presentation_mode,
            browser: state.browser_failure().is_some(),
        }
    }

    /// The concrete problems, without the protection level itself.
    fn count(self) -> usize {
        [
            self.persistence,
            self.notification,
            self.error,
            self.cache,
            self.stale,
            self.coverage,
            self.connecting,
            self.presentation,
            self.browser,
        ]
        .iter()
        .filter(|raised| **raised)
        .count()
    }

    fn any(self) -> bool {
        self.health || self.count() > 0
    }
}

/// A one-line German summary for the warning's tooltip and accessible description.
fn summary(state: &State) -> String {
    let head = match state.health.level {
        HealthLevel::Healthy => "Schutz aktiv",
        HealthLevel::Partial => "Teilweise geschützt",
        HealthLevel::Unavailable => "Schutz nicht verfügbar",
    };
    match Risk::of(state).count() {
        0 => head.to_string(),
        1 => format!("{head} · 1 Hinweis"),
        count => format!("{head} · {count} Hinweise"),
    }
}

// ---------------------------------------------------------------------------------------------
// Warning
// ---------------------------------------------------------------------------------------------

/// The one orange status control, or `None` when nothing needs attention.
///
/// It reuses the existing [`State::health_expanded`] disclosure and [`Action::ToggleHealth`],
/// so the panel opens and closes exactly as before, from the month header.
pub(super) fn warning(state: &State) -> Option<El> {
    if !Risk::of(state).any() {
        return None;
    }
    let t = ui::theme(state);
    let summary = summary(state);
    Some(
        el().key("status-warning")
            .role("button")
            .label("Status und Hinweise")
            .description(summary.clone())
            .help(summary)
            .expanded(state.health_expanded)
            .focusable(true)
            .tab_always(true)
            .press_on_return()
            .size(28.0, 28.0)
            .center()
            .radius(5.0)
            .motion(motion::SNAPPY)
            .on_press(ui::on(Action::ToggleHealth))
            .child(icon(&WARNING, 16.0).color(t.warning)),
    )
}

// ---------------------------------------------------------------------------------------------
// Panel
// ---------------------------------------------------------------------------------------------

/// The detailed, actionable status panel.
///
/// Mount it only while [`State::health_expanded`] is set. It keeps the health block's controls
/// and adds one German line per risk from [`Risk`], each with the action that resolves it.
pub(super) fn details(state: &State) -> El {
    let t = ui::theme(state);
    let day = state.agenda_day.unwrap_or(state.month.today);
    let coverage = Coverage::new(state);

    let mut panel = col()
        .key("status-details")
        .w_full()
        .gap(7.0)
        .py(2.0)
        .child(heading(state, &t));

    // The old block claimed coverage only when the day was verified or nothing was connected.
    // Anything else is named by the risk lines below, so the panel never claims more than it knows.
    if state.health.level == HealthLevel::Unavailable {
        panel = panel.child(ui::caption(&t, german(&state.health.coverage)));
    } else if coverage.verified(day) {
        let count = state
            .agenda()
            .iter()
            .filter(|event| super::calendar::occurs(event, day))
            .count();
        let label = if count == 1 { "Termin" } else { "Termine" };
        panel = panel.child(ui::caption(
            &t,
            &format!("{count} {label} im angezeigten Zeitraum"),
        ));
    }
    let schedule = if state.health.schedule.starts_with("Alerts ") {
        format!(
            "Standardvorlauf: {}",
            ui::countdown(
                state.now + chrono::Duration::seconds(state.settings.default_lead),
                state.now
            )
        )
    } else {
        state
            .health
            .schedule
            .split_inclusive(". ")
            .map(|part| german(part.trim()))
            .collect::<Vec<_>>()
            .join(" ")
    };
    panel = panel.child(ui::caption(&t, &schedule));

    let risks = risk_lines(state, &t);
    if !risks.is_empty() {
        panel = panel.child(col().w_full().gap(5.0).children(risks));
    }
    if let Some(recovery) = recovery(state, &t) {
        panel = panel.child(recovery);
    }
    if !state.health.actions.is_empty() {
        panel = panel.child(actions(state, &t));
    }
    panel
}

fn heading(state: &State, t: &ui::Tok) -> El {
    row()
        .w_full()
        .items_center()
        .child(
            text(german(&state.health.title))
                .font(TextStyle::new(12.0, 500.0))
                .color(t.text)
                .wrap(),
        )
        .child(el().grow(1.0))
        .child(copy_button(t))
}

fn copy_button(t: &ui::Tok) -> El {
    el().key("health-copy")
        .role("button")
        .label("Schutzdetails kopieren")
        .help("Schutzdetails kopieren")
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .size(22.0, 22.0)
        .center()
        .radius(5.0)
        .motion(motion::SNAPPY)
        .on_press(ui::on(Action::CopyHealthSummary))
        .child(icon(&COPY, 12.0).color(t.text2))
}

/// One German line per raised risk, in the order the person should read them.
fn risk_lines(state: &State, t: &ui::Tok) -> Vec<El> {
    let risk = Risk::of(state);
    let mut lines = Vec::new();

    if risk.persistence {
        lines.push(
            el().key("persistence-warning-settings")
                .role("button")
                .label("Speicher prüfen")
                .focusable(true)
                .tab_always(true)
                .press_on_return()
                .on_press(ui::on(Action::OpenSettings))
                .child(
                    row()
                        .items_center()
                        .gap(5.0)
                        .child(icon(&WARNING, 12.0).color(t.warning))
                        .child(text("Speicher prüfen").font(type_::LABEL).color(t.warning)),
                ),
        );
    }
    if risk.notification
        && let Some(message) = &state.warnings.notification
    {
        lines.push(warning_line(t, "status-notification", message, &BELL_OFF));
    }
    if risk.error
        && let Some(message) = &state.warnings.status
    {
        lines.push(warning_line(t, "status-error", message, &WARNING));
    }
    if risk.cache {
        lines.push(warning_line(
            t,
            "status-cache",
            "Termine stammen aus dem Zwischenspeicher und können veraltet sein.",
            &WARNING,
        ));
    }
    if risk.stale {
        lines.push(warning_line(
            t,
            "status-stale",
            "Kalenderdaten sind veraltet.",
            &WARNING,
        ));
    }
    if state.agenda_coverage() == AgendaCoverage::Unknown {
        lines.push(warning_line(
            t,
            "status-unknown",
            "Kalenderdaten sind noch nicht bestätigt.",
            &WARNING,
        ));
    } else if risk.coverage {
        lines.push(warning_line(
            t,
            "status-partial",
            "Einige Termine fehlen möglicherweise.",
            &WARNING,
        ));
    }
    if risk.connecting {
        lines.push(
            row()
                .key("status-connecting")
                .items_center()
                .gap(5.0)
                .child(
                    text("Google Kalender wird verbunden …")
                        .font(type_::LABEL)
                        .color(t.text2),
                ),
        );
    }
    if risk.presentation {
        lines.push(warning_line(
            t,
            "status-presentation",
            "Präsentationsmodus: Vollbild-Hinweise sind ausgeblendet.",
            &WARNING,
        ));
        lines.push(text_action(
            t,
            "status-presentation-off",
            "Präsentation beenden",
            Action::TogglePresentation(false),
        ));
    }
    lines
}

fn warning_line(t: &ui::Tok, key: &str, message: &str, def: &'static Icon) -> El {
    row()
        .key(key.to_string())
        .w_full()
        .items_center()
        .gap(5.0)
        .child(icon(def, 12.0).color(t.warning))
        .child(
            text(german(message))
                .min_w(0.)
                .grow(1.)
                .font(type_::LABEL)
                .color(t.warning)
                .wrap(),
        )
}

// Keep unrecognised diagnostics visible, including the original cause of a failed launch.
fn german(message: &str) -> &str {
    match message {
        "Calendar not connected" => "Kein Kalender verbunden",
        "No calendar account is connected." => "Es ist kein Kalenderkonto verbunden.",
        "Meeting Shield cannot remind you about meetings until an account is connected." => {
            "Verbinde ein Konto, um Erinnerungen zu erhalten."
        }
        "Accounts are paused" => "Konten pausiert",
        "Every connected account is paused." => "Alle verbundenen Konten sind pausiert.",
        "Turn an account back on in Settings to protect its meetings." => {
            "Aktiviere ein Konto in den Einstellungen."
        }
        "Alerts are off" => "Erinnerungen deaktiviert",
        "No calendar has alerts turned on." => "Erinnerungen sind für alle Kalender deaktiviert.",
        "Turn alerts on for a calendar in Settings." => {
            "Aktiviere Erinnerungen für einen Kalender in den Einstellungen."
        }
        "Protection is healthy" => "Schutz aktiv",
        "Partly protected" => "Teilweise geschützt",
        "Some selected calendars could not be refreshed." => {
            "Einige ausgewählte Kalender konnten nicht aktualisiert werden."
        }
        "Reconnect Google Calendar in Settings to resume refreshes." => {
            "Google Kalender in den Einstellungen erneut verbinden."
        }
        "Calendar refresh is unavailable." => "Kalender können derzeit nicht aktualisiert werden.",
        "Meetings come from the local cache." => "Es werden lokal gespeicherte Termine angezeigt.",
        "Cached meetings may be out of date." => "Gespeicherte Termine können veraltet sein.",
        "Notifications are off, so reminders only appear in the app." => {
            "Mitteilungen sind aus. Erinnerungen erscheinen nur in der App."
        }
        "A reminder could not be delivered by notification." => {
            "Eine Erinnerung konnte nicht zugestellt werden."
        }
        "Local settings could not be read or saved." => {
            "Lokale Einstellungen konnten nicht gelesen oder gespeichert werden."
        }
        "One connected account is paused." => "Ein verbundenes Konto ist pausiert.",
        "Notifications are turned off for Meeting Shield in System Settings." => {
            "Aktiviere Mitteilungen für Meeting Shield in den Systemeinstellungen."
        }
        "Meeting Shield is not allowed to show notifications yet." => {
            "Meeting Shield darf noch keine Mitteilungen anzeigen."
        }
        "Notifications are currently unavailable." => "Mitteilungen sind derzeit nicht verfügbar.",
        "Notifications are not available for this copy of the app." => {
            "Diese App-Version kann keine Mitteilungen anzeigen."
        }
        "Calendar refresh stopped unexpectedly." => {
            "Die Kalenderaktualisierung wurde unerwartet beendet."
        }
        "Calendar refresh could not start." => "Die Kalenderaktualisierung konnte nicht starten.",
        "Cached meetings could not be saved." => "Termine konnten nicht lokal gespeichert werden.",
        "A calendar refresh failed. Saved meetings are shown where available." => {
            "Aktualisierung fehlgeschlagen. Falls vorhanden, werden gespeicherte Termine angezeigt."
        }
        "Google Calendar is unavailable. Check the client ID in Settings." => {
            "Google Kalender ist nicht verfügbar. Prüfe die Client-ID in den Einstellungen."
        }
        "Google sign-in cancelled." => "Google-Anmeldung abgebrochen.",
        "Google sign-in timed out. Try again." => {
            "Google-Anmeldung abgelaufen. Versuche es erneut."
        }
        "Choose the same Google account to reconnect." => {
            "Wähle zum erneuten Verbinden dasselbe Google-Konto."
        }
        "Account storage is unavailable. Check Keychain access and try again." => {
            "Kontospeicher nicht verfügbar. Prüfe den Schlüsselbundzugriff und versuche es erneut."
        }
        "An account operation is already in progress." => "Ein Kontovorgang läuft bereits.",
        "Reconnect the affected Google account in Settings." => {
            "Verbinde das betroffene Google-Konto in den Einstellungen erneut."
        }
        "Google could not complete the request. Try again." => {
            "Google konnte die Anfrage nicht abschließen. Versuche es erneut."
        }
        _ => message,
    }
}

/// A failed launch keeps its own scoped decision: retry, use the system browser once, or cancel.
///
/// The keys are separate from the native recovery dialog's, so the two surfaces can never mount
/// the same control twice. Every action carries the failure's instance, so a replaced failure
/// rejects a press meant for its predecessor.
fn recovery(state: &State, t: &ui::Tok) -> Option<El> {
    let instance = state.browser_failure()?.instance;
    Some(
        col()
            .key("status-browser")
            .w_full()
            .gap(4.0)
            .child(
                text("Meeting konnte nicht geöffnet werden")
                    .font(type_::LABEL)
                    .color(t.text)
                    .wrap(),
            )
            .child(ui::caption(
                t,
                "Wähle erneut, wie der Link geöffnet wird. Deine Einstellungen bleiben unverändert.",
            ))
            .child(
                ui::button(
                    t,
                    "status-browser-retry",
                    "Erneut versuchen",
                    ui::ButtonKind::Neutral,
                    Action::RetryBrowserAt(instance),
                )
                .tab_always(true)
                .press_on_return(),
            )
            .child(
                ui::button(
                    t,
                    "status-browser-system",
                    "Im Standardbrowser öffnen",
                    ui::ButtonKind::Neutral,
                    Action::UseSystemBrowserAt(instance),
                )
                .tab_always(true)
                .press_on_return(),
            )
            .child(
                ui::button(
                    t,
                    "status-browser-cancel",
                    "Abbrechen",
                    ui::ButtonKind::Quiet,
                    Action::CancelBrowserRetryAt(instance),
                )
                .tab_always(true)
                .press_on_return(),
            ),
    )
}

fn actions(state: &State, t: &ui::Tok) -> El {
    let mut actions = row().w_full().items_center().gap(12.0);
    for action in &state.health.actions {
        actions = actions.child(health_action_button(t, *action));
    }
    actions
}

/// The health block's own actions, with their German labels and their stable keys.
fn health_action_button(t: &ui::Tok, action: HealthAction) -> El {
    let label = match action {
        HealthAction::Refresh => "Aktualisieren",
        HealthAction::Reconnect => "Neu verbinden",
        HealthAction::OpenSettings => "Einstellungen",
    };
    el().key(format!(
        "health-{}",
        action.label().to_lowercase().replace(' ', "-")
    ))
    .role("button")
    .label(label)
    .focusable(true)
    .tab_always(true)
    .press_on_return()
    .px(2.0)
    .py(1.0)
    .radius(4.0)
    .motion(motion::SNAPPY)
    .on_press(ui::on(Action::PerformHealth(action)))
    .child(
        text(label)
            .font(TextStyle::new(12.0, 400.0))
            .color(t.accent),
    )
}

fn text_action(t: &ui::Tok, key: &str, label: &str, action: Action) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .px(2.0)
        .py(1.0)
        .radius(4.0)
        .motion(motion::SNAPPY)
        .on_press(ui::on(action))
        .child(
            text(label)
                .font(TextStyle::new(12.0, 400.0))
                .color(t.accent),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Effect, FallbackState};
    use rune::{Env, Runtime};

    /// The demo with a healthy, fresh, fully covered agenda.
    fn fresh() -> State {
        let mut state = crate::demo::state();
        state.surface = crate::state::Surface::Agenda;
        for event in &mut state.events {
            event.from_cache = false;
        }
        state.warnings.agenda_coverage = AgendaCoverage::Complete;
        state.warnings.fetched_at = Some(state.now.timestamp());
        state.warnings.fetch_window =
            shield_engine::sync::timing::local_day(state.now.date_naive(), &chrono::Local);
        state.health_expanded = false;
        state.refresh();
        state.effects.clear();
        state
    }

    /// A surface that mounts both the warning and the panel, as the agenda does.
    fn panel(state: State) -> Runtime<State> {
        fn view(state: &State, _cx: &mut rune::Cx<State>) -> El {
            col()
                .w_full()
                .child(warning(state).unwrap_or_else(col))
                .child(details(state))
        }
        Runtime::new(state, view, (340.0, 480.0), Env::new(true, 2.0))
    }

    fn texts(rt: &Runtime<State>) -> Vec<String> {
        rt.elements()
            .into_iter()
            .filter_map(|element| element.text)
            .collect()
    }

    #[test]
    fn unknown_coverage_cannot_disappear_behind_a_healthy_title() {
        let mut state = fresh();
        state.warnings.agenda_coverage = AgendaCoverage::Unknown;
        assert!(warning(&state).is_some());
        let mut rt = panel(state);
        rt.frame(0.);
        assert!(rt.find("status-unknown").is_some());
    }

    #[test]
    fn production_reasons_are_actionable_in_german() {
        let mut state = fresh();
        state.health.level = HealthLevel::Partial;
        state.health.title = "Partly protected".into();
        state.health.schedule="Some selected calendars could not be refreshed. Reconnect Google Calendar in Settings to resume refreshes.".into();
        state.warnings.status = Some("Calendar refresh stopped unexpectedly.".into());
        let mut rt = panel(state);
        rt.frame(0.);
        let copy = texts(&rt).join(" ");
        assert!(
            copy.contains("Teilweise geschützt")
                && copy.contains("erneut verbinden")
                && copy.contains("unerwartet"),
            "{copy}"
        );
        assert!(!copy.contains("refresh"));
    }

    #[test]
    fn a_clear_agenda_needs_no_warning() {
        let state = fresh();
        assert!(warning(&state).is_none(), "a protected agenda stays quiet");
        let mut rt = panel(state);
        rt.frame(0.0);
        assert!(rt.find("status-warning").is_none());
        assert!(
            rt.find("health-copy").is_some(),
            "the panel still explains itself"
        );
        assert!(rt.find("health-refresh").is_some());
    }

    #[test]
    fn one_control_covers_every_risk() {
        type RiskCase = (&'static str, fn(&mut State));
        let risks: [RiskCase; 10] = [
            ("health", |s| s.health.level = HealthLevel::Partial),
            ("persistence", |s| s.warnings.persistence = true),
            ("notification", |s| {
                s.warnings.notification = Some("Benachrichtigungen sind aus.".into())
            }),
            ("error", |s| {
                s.warnings.status = Some("Aktualisierung fehlgeschlagen.".into())
            }),
            ("cache", |s| s.events[0].from_cache = true),
            ("stale fetch", |s| {
                s.warnings.fetched_at =
                    Some(s.now.timestamp() - shield_engine::sync::timing::REFRESH_STALE_SECONDS - 1)
            }),
            ("coverage", |s| {
                s.warnings.agenda_coverage = AgendaCoverage::Partial
            }),
            ("connecting", |s| s.warnings.connecting = true),
            ("presentation", |s| s.presentation_mode = true),
            ("browser", |s| fail_launch(s)),
        ];
        for (name, apply) in risks {
            let mut state = fresh();
            apply(&mut state);
            state.refresh();
            assert!(
                warning(&state).is_some(),
                "{name} must raise the one warning"
            );
        }
    }

    #[test]
    fn the_warning_is_one_orange_accessible_disclosure() {
        let mut state = fresh();
        state.warnings.persistence = true;
        state.presentation_mode = true;
        let mut rt = panel(state);
        rt.frame(0.0);

        let nodes = rt.elements();
        let warning = nodes
            .iter()
            .find(|node| node.key.as_deref() == Some("status-warning"))
            .expect("one warning control");
        assert_eq!(warning.role, "button");
        assert_eq!(warning.label.as_deref(), Some("Status und Hinweise"));
        assert_eq!(warning.expanded, Some(false));
        assert!(
            warning
                .description
                .as_deref()
                .unwrap_or_default()
                .contains("Hinweise"),
            "the summary counts the risks: {:?}",
            warning.description
        );
        assert_eq!(
            nodes
                .iter()
                .filter(|node| node.key.as_deref() == Some("status-warning"))
                .count(),
            1,
            "one control, never one per risk"
        );

        let orange = ui::theme(&rt.state).warning;
        let scope = format!("{}/", warning.path);
        assert!(
            nodes
                .iter()
                .filter(|node| node.path == warning.path || node.path.starts_with(&scope))
                .any(|node| node.fill == orange
                    || node.effective_fill == Some(orange)
                    || node.text_color == Some(orange)),
            "the warning glyph uses the app's warning orange"
        );

        rt.click("status-warning");
        rt.frame(crate::testkit::FRAME);
        assert!(rt.state.health_expanded, "it uses the existing disclosure");
        assert_eq!(rt.state.last_action(), Some(&Action::ToggleHealth));

        let expanded = rt
            .elements()
            .into_iter()
            .find(|node| node.key.as_deref() == Some("status-warning"))
            .and_then(|node| node.expanded);
        assert_eq!(expanded, Some(true));
    }

    #[test]
    fn the_panel_keeps_its_health_controls() {
        let mut rt = panel(fresh());
        rt.frame(0.0);
        for key in ["health-copy", "health-refresh", "health-open-settings"] {
            assert!(rt.find(key).is_some(), "{key} stays reachable");
        }

        rt.click("health-copy");
        rt.frame(crate::testkit::FRAME);
        assert!(
            rt.state
                .effects
                .iter()
                .any(|effect| matches!(effect, Effect::CopyToClipboard(_))),
            "copy keeps working"
        );
        rt.state.effects.clear();

        rt.click("health-refresh");
        rt.frame(crate::testkit::FRAME);
        assert_eq!(rt.state.effects, vec![Effect::Refresh]);

        rt.click("health-open-settings");
        rt.frame(crate::testkit::FRAME);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::PerformHealth(HealthAction::OpenSettings))
        );
    }

    #[test]
    fn the_panel_offers_reconnect_for_a_disconnected_calendar() {
        let mut state = fresh();
        state.health.level = HealthLevel::Unavailable;
        state.health.title = "Kein Kalender verbunden".into();
        state.health.schedule = "Verbinde einen Kalender, um Erinnerungen zu erhalten.".into();
        state.health.actions = vec![HealthAction::Reconnect, HealthAction::OpenSettings];
        let mut rt = panel(state);
        rt.frame(0.0);
        assert!(rt.find("health-reconnect").is_some());
        rt.click("health-reconnect");
        rt.frame(crate::testkit::FRAME);
        assert!(
            rt.state
                .effects
                .iter()
                .any(|effect| matches!(effect, Effect::Reconnect)),
            "reconnect starts the one sign-in: {:?}",
            rt.state.effects
        );
    }

    #[test]
    fn the_panel_names_every_risk_in_german() {
        let mut state = fresh();
        state.warnings.persistence = true;
        state.warnings.notification = Some("Benachrichtigungen sind aus.".into());
        state.warnings.status = Some("Aktualisierung fehlgeschlagen.".into());
        state.events[0].from_cache = true;
        state.warnings.agenda_coverage = AgendaCoverage::Partial;
        state.presentation_mode = true;
        state.refresh();
        let mut rt = panel(state);
        rt.frame(0.0);
        let shown = texts(&rt);
        for expected in [
            "Speicher prüfen",
            "Benachrichtigungen sind aus.",
            "Aktualisierung fehlgeschlagen.",
            "Zwischenspeicher",
            "Einige Termine fehlen möglicherweise.",
            "Präsentationsmodus",
        ] {
            assert!(
                shown.iter().any(|text| text.contains(expected)),
                "missing {expected:?} in {shown:?}"
            );
        }
        assert!(
            !shown.iter().any(|text| text.contains("Calendar")
                || text.contains("Settings")
                || text.contains("Protection")),
            "no English chrome in the panel: {shown:?}"
        );

        rt.click("status-presentation-off");
        rt.frame(crate::testkit::FRAME);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::TogglePresentation(false))
        );
        assert!(!rt.state.presentation_mode);
    }

    #[test]
    fn a_stale_fetch_is_named_separately_from_cached_meetings() {
        let mut state = fresh();
        state.warnings.fetched_at =
            Some(state.now.timestamp() - shield_engine::sync::timing::REFRESH_STALE_SECONDS - 1);
        let mut rt = panel(state);
        rt.frame(0.0);
        let shown = texts(&rt);
        assert!(
            shown
                .iter()
                .any(|text| text.contains("Kalenderdaten sind veraltet")),
            "the stale refresh is named: {shown:?}"
        );
        assert!(!shown.iter().any(|text| text.contains("Zwischenspeicher")));
    }

    #[test]
    fn a_failed_launch_keeps_its_scoped_recovery_in_the_panel() {
        let mut state = fresh();
        let id = state.next_event().unwrap().id.clone();
        fail_launch(&mut state);
        let instance = state.browser_failure().unwrap().instance;
        let mut rt = panel(state);
        rt.frame(0.0);
        for key in [
            "status-browser-retry",
            "status-browser-system",
            "status-browser-cancel",
        ] {
            assert!(rt.find(key).is_some(), "{key} is offered");
        }
        let tree = rt.accessibility_json().to_string();
        for private in ["private-error", "private.invalid"] {
            assert!(!tree.contains(private), "recovery disclosed {private}");
        }

        rt.click("status-browser-retry");
        rt.frame(crate::testkit::FRAME);
        match rt.state.effects.as_slice() {
            [
                Effect::OpenMeeting {
                    event_id,
                    urgent: false,
                    ..
                },
            ] => assert_eq!(event_id, &id),
            other => panic!("expected one scoped relaunch, got {other:?}"),
        }
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::RetryBrowserAt(instance))
        );
    }

    /// Make the demo's next launch fail, as the native layer reports it.
    fn fail_launch(state: &mut State) {
        state.settings.ask_on_browser_failure = true;
        let Some(id) = state.next_event().map(|event| event.id.clone()) else {
            return;
        };
        state.dispatch(Action::OpenEvent(id));
        let Some(launch) = state
            .take_effects()
            .into_iter()
            .find(|effect| matches!(effect, Effect::OpenMeeting { .. }))
        else {
            return;
        };
        state.browser_result(
            &launch,
            &FallbackState {
                error: Some("private-error https://private.invalid/join".into()),
                ..Default::default()
            },
        );
    }
}
