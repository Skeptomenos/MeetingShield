//! Menüleiste preferences: the visible-window block Allgemein carries.

use rune::El;

use crate::state::{Action, State, VisibilityKind};

use super::controls::{self, Tok, card, section};

/// The visible-window block: which meetings the menu lists, and for how long.
pub(crate) fn window(state: &State, p: Tok) -> El {
    section(
        p,
        "visible-meetings",
        "Sichtbare Termine",
        [card(p, "visible-card", window_rows(state, p))],
    )
}

fn window_rows(state: &State, p: Tok) -> Vec<El> {
    let window = &state.settings.visibility;
    let kind = window.kind;
    let kind_options = VisibilityKind::ALL
        .iter()
        .map(|kind| {
            (
                visibility_name(*kind).to_string(),
                Action::SetVisibilityKind(*kind),
            )
        })
        .collect();
    let mut rows: Vec<El> = vec![controls::picker(
        p,
        "visibility-picker",
        "Termine anzeigen",
        visibility_name(kind),
        kind_options,
    )];
    match kind {
        VisibilityKind::NextHours => {
            rows.push(controls::picker(
                p,
                "hours-picker",
                "Zeitfenster",
                &hours_name(window.hours),
                (1..=12)
                    .map(|hours| (hours_name(hours), Action::SetVisibilityHours(hours)))
                    .collect(),
            ));
        }
        VisibilityKind::NextDays => {
            rows.push(controls::picker(
                p,
                "days-picker",
                "Zeitfenster",
                &days_name(window.days),
                (1..=7)
                    .map(|days| (days_name(days), Action::SetVisibilityDays(days)))
                    .collect(),
            ));
        }
        VisibilityKind::NextMeetingOnly | VisibilityKind::Today => {}
    }
    rows
}

fn visibility_name(kind: VisibilityKind) -> &'static str {
    match kind {
        VisibilityKind::NextMeetingOnly => "Nächster Termin",
        VisibilityKind::NextHours => "Nächste Stunden",
        VisibilityKind::Today => "Heute",
        VisibilityKind::NextDays => "Nächste Tage",
    }
}

fn hours_name(hours: i32) -> String {
    if hours == 1 {
        "1 Stunde".to_string()
    } else {
        format!("{hours} Stunden")
    }
}

fn days_name(days: i32) -> String {
    if days == 1 {
        "1 Tag".to_string()
    } else {
        format!("{days} Tage")
    }
}
