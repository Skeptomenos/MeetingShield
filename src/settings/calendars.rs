//! Calendars pane: the Google desktop clients, the accounts they own, their calendars, and the
//! manual client ID entry.
//!
//! The pane is the content area under the settings heading: one compact ivory group per desktop
//! client, one identity row per account inside the group that owns it, one switch per calendar,
//! and — last — the manual client ID as an add-only entry. The heading owns the global JSON
//! import and the client-removal dialog; the pane only starts their actions.
//!
//! Every provider control is scoped to the client row it appears in. The control path carries
//! that client's opaque `instance`, so a replaced or removed client cannot receive a press meant
//! for another row. Account and calendar rows keep their existing keys underneath their group.
//! An account whose binding names no rendered client is shown separately as “Zuordnung fehlt”;
//! its provider actions are disabled and its local actions still work.
//!
//! View state for the disclosures is the existing session-only [`crate::state::EditBuffers`]:
//! `nickname_target` holds the account whose options are open, `alias_target` the calendar's
//! account scope. Opening seeds that editor's buffer from the saved value; closing only drops
//! the target, so collapsing the disclosure never saves, clears or resets anything. The pane
//! mutates those two fields directly: they are view state, not persisted settings, and no
//! [`Action`] exists for a disclosure that changes nothing else. Reported as a contract gap.

use rune::tok::{motion, radius, space, type_};
use rune::{El, col, el, row, text, text_input};

use crate::state::{Action, Busy, Calendar, DisplayMode, EventType, GoogleClient, Rsvp, State};
use crate::ui::on;

use super::controls::{
    self, ButtonKind, Tok, caption, chip_row, chip_toggle, segmented_block, switch_visual,
};

/// The width the disclosed option strips take inside the content area.
const STRIP_WIDTH: f32 = 440.0;
/// One calendar row, as in the reference list.
const ROW_HEIGHT: f32 = 44.0;
/// The corner radius of one client's grouped rows.
const GROUP_RADIUS: f32 = 10.0;

pub(crate) fn view(state: &State, p: Tok) -> El {
    let mut blocks: Vec<El> = Vec::new();
    if let Some(message) = state.warnings.oauth_import.as_deref() {
        // The session's safe result of the last import. Inline and first, so it is read without
        // scrolling and cannot hide the pane behind a scrim.
        blocks.push(import_feedback(p, message));
    }
    let clients = state.google_clients();
    let unbound = unbound_accounts(state, &clients);
    if clients.is_empty() && unbound.is_empty() {
        blocks.push(empty(p));
    }
    for client in &clients {
        blocks.push(client_group(state, p, client));
    }
    if !unbound.is_empty() {
        blocks.push(unbound_group(state, p, &unbound));
    }
    // The manual entry stays last and add-only: it never edits or clears an existing client.
    blocks.push(manual(state, p));
    // The page hands the pane the height left under the heading. The pane scrolls inside it.
    col()
        .key("calendars-pane")
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .child(controls::scroll_page([col()
            .key("calendars-body")
            .w_full()
            .gap(space::S3)
            .children(blocks)]))
}

/// What the session last reported about a desktop OAuth JSON import.
fn import_feedback(p: Tok, message: &str) -> El {
    row()
        .key("oauth-import-status")
        .w_full()
        .px(space::S3)
        .py(space::S2)
        .radius(7.0)
        .fill(p.track)
        .child(
            text(message)
                .key("oauth-import-message")
                .w_full()
                .font(type_::LABEL)
                .color(p.text)
                .wrap(),
        )
}

/// A pane with no client and no account yet: what appears here, and what to do first.
fn empty(p: Tok) -> El {
    col()
        .key("no-accounts")
        .w_full()
        .pt(space::S6)
        .pb(space::S6)
        .gap(space::S2)
        .child(
            text("Deine Kalender erscheinen hier")
                .key("no-accounts-title")
                .font(rune::TextStyle::new(15.0, 550.0))
                .color(p.text)
                .wrap(),
        )
        .child(caption(
            p,
            "no-accounts-hint",
            "Wähle die JSON-Datei der Google-Desktop-App. Verbinde dann dein Konto über „+ Konto“.",
        ))
        .child(caption(
            p,
            "client-privacy",
            "Meeting Shield speichert die Zugangsdaten pro Client im macOS-Schlüsselbund. Für bestehende Clients ohne gespeicherte Zugangsdaten wähle einmal „JSON erneuern“.",
        ))
}

/// Accounts whose binding names no rendered client, including a removed or replaced one.
fn unbound_accounts<'a>(
    state: &'a State,
    clients: &[GoogleClient],
) -> Vec<&'a crate::state::Account> {
    state
        .accounts
        .iter()
        .filter(|account| match state.account_client_id(&account.id) {
            Some(bound) => !clients.iter().any(|client| client.id.as_str() == bound),
            None => true,
        })
        .collect()
}

/// One desktop client, its own accounts and calendars, and the actions scoped to it.
fn client_group(state: &State, p: Tok, client: &GoogleClient) -> El {
    let instance = client.instance;
    let accounts: Vec<&crate::state::Account> = state
        .accounts
        .iter()
        .filter(|account| state.account_client_id(&account.id) == Some(client.id.as_str()))
        .collect();
    let mut rows: Vec<El> = vec![client_header(p, client)];
    if let Some(status) = client_status(client) {
        rows.push(client_status_row(p, client, status));
    }
    if accounts.is_empty() {
        rows.push(client_empty_hint(p, client));
    } else {
        rows.extend(
            accounts
                .iter()
                .map(|account| account_group(state, p, account, Some(client))),
        );
    }
    rows.push(client_actions(p, client, accounts.is_empty()));
    col()
        .key(format!("client-{instance}"))
        .w_full()
        .gap(0.0)
        .py(space::S2)
        .fill(p.panel)
        .border(1.0, p.border)
        .radius(GROUP_RADIUS)
        .children(rows)
}

/// The client's name, with a short public hint that tells two clients apart.
fn client_header(p: Tok, client: &GoogleClient) -> El {
    let instance = client.instance;
    let hint = client_hint(&client.id);
    let mut labels = row().center_y().gap(space::S2).grow(1.0).min_w(0.0).child(
        text(visible_name(client))
            .key(format!("client-{instance}-name"))
            .font(rune::TextStyle::new(15.0, 600.0))
            .color(p.text)
            .truncate(),
    );
    if !hint.is_empty() {
        // The public client ID is not a secret, but it is never a key or a full string here.
        labels = labels.child(
            text(hint)
                .key(format!("client-{instance}-id"))
                .font(type_::LABEL)
                .color(p.text2)
                .truncate(),
        );
    }
    row()
        .key(format!("client-{instance}-header"))
        .w_full()
        .px(space::S3)
        .pt(space::S2)
        .pb(space::S2)
        .center_y()
        .gap(space::S3)
        .child(labels)
}

/// The safe feedback this client's own attempt produced, while it is recent.
fn client_status(client: &GoogleClient) -> Option<String> {
    match client.status.as_deref() {
        Some(status) if !status.trim().is_empty() => Some(status.to_string()),
        _ if client.connecting => Some("Warte auf die Google-Anmeldung…".to_string()),
        _ if !client.ready => Some("Noch nicht bereit. Fehlen die Zugangsdaten im Schlüsselbund, wähle einmal „JSON erneuern“.".into()),
        _ => None,
    }
}

fn client_status_row(p: Tok, client: &GoogleClient, status: String) -> El {
    text(status)
        .key(format!("client-{}-status", client.instance))
        .w_full()
        .px(space::S3)
        .pb(space::S1)
        .font(type_::LABEL)
        .color(p.text2)
        .wrap()
}

fn client_empty_hint(p: Tok, client: &GoogleClient) -> El {
    caption(
        p,
        &format!("client-{}-empty", client.instance),
        "Noch kein Konto verbunden.",
    )
    .px(space::S3)
    .pb(space::S1)
}

/// The provider actions of exactly one client. Another client's work never disables them.
fn client_actions(p: Tok, client: &GoogleClient, empty: bool) -> El {
    let instance = client.instance;
    let mut actions = row()
        .key(format!("client-{instance}-actions"))
        .w_full()
        .px(space::S3)
        .pb(space::S1)
        .gap(space::S3)
        .center_y()
        // Long German labels wrap instead of pushing a control past the group's edge.
        .flex_wrap();
    // Keep the full action name for assistive technology.
    let add = {
        let id = client.id.clone();
        controls::button(
            p,
            &format!("client-{instance}-add"),
            "+ Konto",
            move |s: &mut State| {
                s.dispatch(Action::AddAccountForClient {
                    client: id.clone(),
                    instance,
                });
            },
            ButtonKind::Quiet,
        )
        .label("Konto hinzufügen")
    };
    actions = actions.child(if client.ready && !client.connecting {
        add
    } else {
        add.disabled(true)
    });
    let renew = {
        let id = client.id.clone();
        controls::button(
            p,
            &format!("client-{instance}-renew"),
            "JSON erneuern",
            move |s: &mut State| {
                s.dispatch(Action::ReimportGoogleClientJson {
                    client: id.clone(),
                    instance,
                });
            },
            ButtonKind::Quiet,
        )
    };
    actions = actions.child(if client.connecting {
        renew.disabled(true)
    } else {
        renew
    });
    if let Some(attempt) = client.attempt {
        let id = client.id.clone();
        // A new attempt may replace the old one between pointer down and release.
        actions = actions.child(
            row()
                .key(format!("attempt-{attempt}"))
                .child(controls::button(
                    p,
                    &format!("client-{instance}-cancel"),
                    "Anmeldung abbrechen",
                    move |s: &mut State| {
                        s.dispatch(Action::CancelClientConnect {
                            client: id.clone(),
                            instance,
                            attempt,
                        });
                    },
                    ButtonKind::Quiet,
                )),
        );
    }
    // Only an empty client without pending work can be removed, and never by cascade.
    if empty && !client.connecting && client.attempt.is_none() {
        let id = client.id.clone();
        actions = actions.child(controls::button(
            p,
            &format!("client-{instance}-remove"),
            "Client entfernen",
            move |s: &mut State| {
                s.dispatch(Action::RemoveGoogleClient {
                    client: id.clone(),
                    instance,
                });
            },
            ButtonKind::Destructive,
        ));
    }
    actions
}

/// The visible name of one desktop client, for its removal dialog.
pub(super) fn client_title(client: &GoogleClient) -> String {
    let name = visible_name(client);
    let hint = client_hint(&client.id);
    if hint.is_empty() {
        name
    } else {
        format!("{name} ({hint})")
    }
}

/// The client's label as shown, with the provider's own text never reaching the screen raw.
fn visible_name(client: &GoogleClient) -> String {
    let label = client.label.trim();
    if label.is_empty() || label.chars().any(char::is_control) {
        "Google-Client".to_string()
    } else {
        label.to_string()
    }
}

/// A short, stable public hint for a desktop client ID.
///
/// The public client ID is not a secret, but the pane never prints it in full or uses it as a
/// control key: the stem before the vendor suffix tells the rows apart.
fn client_hint(id: &str) -> String {
    let id = id.trim();
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return String::new();
    }
    let stem = id.strip_suffix(".apps.googleusercontent.com").unwrap_or(id);
    if stem.len() > 11 {
        format!("{}…{}", &stem[..4], &stem[stem.len() - 6..])
    } else {
        stem.to_owned()
    }
}

/// Accounts without a usable binding, kept visible and locally editable.
fn unbound_group(state: &State, p: Tok, accounts: &[&crate::state::Account]) -> El {
    let mut rows: Vec<El> = vec![
        col()
            .key("unbound-header")
            .w_full()
            .px(space::S3)
            .pt(space::S2)
            .pb(space::S1)
            .gap(2.0)
            .child(
                text("Zuordnung fehlt")
                    .key("unbound-title")
                    .font(rune::TextStyle::new(15.0, 600.0))
                    .color(p.text),
            )
            .child(caption(
                p,
                "unbound-hint",
                "Ohne Client ist keine Anmeldung möglich.",
            )),
    ];
    rows.extend(
        accounts
            .iter()
            .map(|account| account_group(state, p, account, None)),
    );
    col()
        .key("unbound")
        .w_full()
        .gap(0.0)
        .py(space::S2)
        .fill(p.panel)
        .border(1.0, p.border)
        .radius(GROUP_RADIUS)
        .children(rows)
}

/// One account inside the group that owns it.
fn account_group(
    state: &State,
    p: Tok,
    account: &crate::state::Account,
    client: Option<&GoogleClient>,
) -> El {
    let id = account.id.clone();
    let mut rows: Vec<El> = vec![account_identity(state, p, account)];
    let diagnosis = crate::diagnostics::account_lines(state, &id);
    if !diagnosis.is_empty() {
        let failed = state.diagnostics.failure(&id).is_some();
        rows.push(
            col()
                .key(format!("account-{id}-diagnosis"))
                .w_full()
                .px(space::S3)
                .pb(space::S1)
                .gap(2.)
                .children(diagnosis.into_iter().enumerate().map(|(index, line)| {
                    text(line)
                        .key(format!("account-{id}-diagnosis-{index}"))
                        .w_full()
                        .font(type_::LABEL)
                        .color(if failed { p.warning } else { p.text2 })
                        .wrap()
                })),
        );
    }
    if state.edit.nickname_target.as_deref() == Some(id.as_str()) {
        rows.push(account_options(state, p, account, client));
    }
    // Provider order, so a row never moves when its name or primary flag changes.
    let calendars: Vec<&Calendar> = state
        .calendars
        .iter()
        .filter(|calendar| calendar.account_id == id)
        .collect();
    if calendars.is_empty() {
        rows.push(
            caption(p, "no-calendars", "Keine Kalender verfügbar.")
                .px(space::S3)
                .py(space::S1),
        );
    }
    let mut used = Vec::new();
    for calendar in calendars {
        let shown = super::unique_label(state.calendar_display_name(calendar), &mut used);
        rows.push(calendar_row(state, p, calendar, account, shown));
        let scope = state.calendar_scope(calendar);
        if state.edit.alias_target.as_deref() == Some(scope.as_str()) {
            rows.push(calendar_options(
                state,
                p,
                calendar,
                &state.calendar_selector(calendar),
            ));
        }
    }
    col()
        .key(format!("account-group-{id}"))
        .w_full()
        .gap(0.0)
        .children(rows)
}

/// The account's identity line, which discloses its options.
fn account_identity(state: &State, p: Tok, account: &crate::state::Account) -> El {
    let id = account.id.clone();
    let identity = account.display_identity();
    let name = super::account_title(state, account, &identity);
    let open = state.edit.nickname_target.as_deref() == Some(id.as_str());
    let mut labels = row()
        .key("identity")
        .gap(space::S3)
        .center_y()
        .grow(1.0)
        .min_w(0.0)
        .child(
            text(name.clone())
                .key(format!("account-{id}-name"))
                .font(rune::TextStyle::new(16., 600.0).tracking(-0.3))
                .color(p.text)
                .truncate(),
        );
    if identity != name {
        labels = labels.child(
            text(identity.clone())
                .key(format!("account-{id}-email"))
                .font(type_::BODY)
                .color(p.text2)
                .truncate(),
        );
    }
    if account.email.trim().is_empty() || !account.enabled {
        labels = labels.child(
            text(if account.enabled {
                "Aktiv"
            } else {
                "Konto pausiert"
            })
            .key(format!("account-{id}-status"))
            .font(type_::LABEL)
            .color(p.text2),
        );
    }
    let label = if identity == name {
        format!("{name}, Kontooptionen")
    } else {
        format!("{name} · {identity}, Kontooptionen")
    };
    row()
        .key(format!("account-{id}-options"))
        .role("button")
        .label(label)
        .expanded(open)
        .focusable(true)
        .w_full()
        .h(34.)
        .pb(7.)
        .px(space::S3)
        .gap(space::S2)
        .center_y()
        .radius(radius::MD)
        .hover(p.track)
        .motion(motion::SNAPPY)
        .on_press(move |s: &mut State| toggle_account(s, &id))
        .child(labels)
        .child(disclosure(p, open))
}

/// One calendar: its swatch and name disclose its options; its switch includes it.
fn calendar_row(
    state: &State,
    p: Tok,
    calendar: &Calendar,
    account: &crate::state::Account,
    shown: String,
) -> El {
    let selector = state.calendar_selector(calendar);
    let scope = state.calendar_scope(calendar);
    let open = state.edit.alias_target.as_deref() == Some(scope.as_str());
    let selected = calendar.selected;
    let switch_label = format!("{shown} · {}", account.display_identity());
    let label = format!("{switch_label}, Kalenderoptionen");
    let target = selector.clone();
    let trigger = row()
        .key(format!("calendar-{selector}-options"))
        .role("button")
        .label(label)
        .expanded(open)
        .focusable(true)
        .grow(1.0)
        .min_w(0.0)
        .min_h(ROW_HEIGHT)
        .center_y()
        .gap(12.)
        .px(space::S3)
        .radius(radius::MD)
        .hover(p.track)
        .motion(motion::SNAPPY)
        .on_press(move |s: &mut State| toggle_calendar(s, &target))
        .child(swatch(p, calendar.color.as_deref()))
        .child(
            text(shown)
                .key(format!("calendar-{selector}-name"))
                .font(rune::TextStyle::new(14.0, 400.0))
                .color(p.text)
                .truncate(),
        )
        .child(disclosure(p, open));
    let calendar_id = selector.clone();
    row()
        .key(format!("calendar-{selector}-row"))
        .w_full()
        .pr(space::S3)
        .min_h(ROW_HEIGHT)
        .center_y()
        .child(trigger)
        .child(
            el().key(format!("calendar-{selector}-enabled"))
                .role("switch")
                .label(switch_label)
                .checked(selected)
                .focusable(true)
                .center()
                .motion(motion::SNAPPY)
                .on_press(move |s: &mut State| {
                    s.dispatch(Action::SetCalendarSelected {
                        calendar: calendar_id.clone(),
                        selected: !selected,
                    });
                })
                .child(switch_visual(p, selected).a11y_hidden()),
        )
}

/// The account's disclosed options: the switch, its name editor and the two account actions.
fn account_options(
    state: &State,
    p: Tok,
    account: &crate::state::Account,
    client: Option<&GoogleClient>,
) -> El {
    let id = account.id.clone();
    let enabled = account.enabled;
    let account_id = id.clone();
    let toggle = controls::switch_row(
        p,
        &format!("account-{id}-enabled"),
        "Dieses Konto verwenden",
        Some("Pausieren behält die Kalenderauswahl für später."),
        enabled,
        move |on| Action::SetAccountEnabled {
            account: account_id.clone(),
            enabled: on,
        },
    );
    let local = col()
        .key(format!("account-{id}-advanced"))
        .w_full()
        .pb(space::S2)
        .gap(0.0)
        .child(toggle)
        .child(name_editor(state, p));
    let Some(client) = client else {
        return local;
    };
    let reconnect = controls::button(
        p,
        &format!("reconnect-account-{id}"),
        "Erneut verbinden",
        crate::ui::on(Action::ReconnectClientAccount {
            client: client.id.clone(),
            instance: client.instance,
            account: id.clone(),
        }),
        ButtonKind::Quiet,
    )
    .disabled(!client.ready || client.connecting);
    local
        .child(
            row()
                .key("account-actions")
                .w_full()
                .px(space::S3)
                .py(space::S1)
                .gap(space::S2)
                .center_y()
                .child(reconnect)
                .child(controls::button(
                    p,
                    &format!("remove-account-{id}"),
                    "Konto entfernen…",
                    crate::ui::on(Action::RemoveClientAccount {
                        client: client.id.clone(),
                        instance: client.instance,
                        account: id.clone(),
                    }),
                    ButtonKind::Quiet,
                )),
        )
        .child(
            caption(
                p,
                "account-actions-hint",
                "Wenn du das Konto entfernst, bleiben deine Google-Kalender unverändert.",
            )
            .px(space::S3),
        )
}

fn name_editor(state: &State, p: Tok) -> El {
    row()
        .key("nickname-editor")
        .w_full()
        .px(space::S3)
        .py(space::S1)
        .gap(space::S2)
        .center_y()
        .child(
            text("Kontoname")
                .key("label")
                .font(type_::LABEL)
                .color(p.text2),
        )
        .child(
            text_input(&state.edit.account_nickname, type_::BODY)
                .key("nickname-field")
                .label("Kontoname")
                .h(28.0)
                .w(180.0)
                .px(space::S2)
                .fill(p.panel)
                .border(1.0, p.border)
                .radius(6.0)
                .on_edit(|s: &mut State| &mut s.edit.account_nickname)
                .on_submit(|s: &mut State, _| {
                    let value = s.edit.account_nickname.text.clone();
                    s.dispatch(Action::CommitNickname(value));
                }),
        )
        .child(controls::button(
            p,
            "save-nickname",
            "Speichern",
            |s: &mut State| {
                let value = s.edit.account_nickname.text.clone();
                s.dispatch(Action::CommitNickname(value));
            },
            ButtonKind::Primary,
        ))
        .child(controls::button(
            p,
            "clear-nickname",
            "Zurücksetzen",
            on(Action::ClearNickname),
            ButtonKind::Quiet,
        ))
}

/// The calendar's disclosed options: every per-calendar setting and its display name.
fn calendar_options(state: &State, p: Tok, calendar: &Calendar, selector: &str) -> El {
    let id = selector.to_string();
    let mode = mode_control(p, calendar, selector);
    let lead = lead_override(p, calendar, selector);
    let mut body = col()
        .key(format!("calendar-{selector}-advanced"))
        .w_full()
        .pb(space::S2)
        .gap(0.0)
        .child(mode)
        .child(lead)
        .child(controls::check_row(
            p,
            &format!("calendar-{selector}-all-day"),
            "Ganztägige Termine einbeziehen",
            calendar.options.include_all_day,
            {
                let id = id.clone();
                move |include| Action::SetCalendarIncludeAllDay {
                    calendar: id.clone(),
                    include,
                }
            },
        ))
        .child(filter_group(
            p,
            selector,
            "Terminarten",
            EventType::ALL
                .iter()
                .map(|kind| {
                    (
                        event_type_label(*kind),
                        calendar.options.includes_type(*kind),
                        *kind,
                    )
                })
                .collect(),
        ))
        .child(filter_group_rsvp(p, calendar, selector))
        .child(filter_group_busy(p, calendar, selector));
    if let Some(warning) = calendar.access.warning() {
        body = body.child(
            text(warning)
                .key("access-warning")
                .font(type_::LABEL)
                .color(p.accent)
                .wrap()
                .px(space::S3),
        );
    }
    body.child(
        caption(
            p,
            "calendar-kind",
            if calendar.primary {
                "Primärer Kalender"
            } else {
                "Kalender"
            },
        )
        .px(space::S3),
    )
    .child(alias_editor(state, p))
}

fn alias_editor(state: &State, p: Tok) -> El {
    row()
        .key("alias-editor")
        .w_full()
        .px(space::S3)
        .py(space::S1)
        .gap(space::S2)
        .center_y()
        .child(
            text("Anzeigename")
                .key("label")
                .font(type_::LABEL)
                .color(p.text2),
        )
        .child(
            text_input(&state.edit.calendar_alias, type_::BODY)
                .key("alias-field")
                .label("Anzeigename")
                .h(28.0)
                .w(180.0)
                .px(space::S2)
                .fill(p.panel)
                .border(1.0, p.border)
                .radius(6.0)
                .on_edit(|s: &mut State| &mut s.edit.calendar_alias)
                .on_submit(|s: &mut State, _| {
                    let value = s.edit.calendar_alias.text.clone();
                    s.dispatch(Action::CommitCalendarAlias(value));
                }),
        )
        .child(controls::button(
            p,
            "save-alias",
            "Speichern",
            |s: &mut State| {
                let value = s.edit.calendar_alias.text.clone();
                s.dispatch(Action::CommitCalendarAlias(value));
            },
            ButtonKind::Primary,
        ))
        .child(controls::button(
            p,
            "clear-alias",
            "Zurücksetzen",
            on(Action::ClearCalendarAlias),
            ButtonKind::Quiet,
        ))
}

fn mode_control(p: Tok, calendar: &Calendar, selector: &str) -> El {
    let selected = DisplayMode::ALL
        .iter()
        .position(|mode| *mode == calendar.display_mode())
        .unwrap_or(0);
    let options = DisplayMode::ALL
        .iter()
        .map(|mode| {
            let mode = *mode;
            let id = selector.to_string();
            (
                mode_label(mode),
                Action::SetCalendarDisplay { calendar: id, mode },
            )
        })
        .collect();
    segmented_block(
        p,
        &format!("calendar-{selector}-mode"),
        "Modus",
        None,
        options,
        selected,
        STRIP_WIDTH,
    )
}

fn mode_label(mode: DisplayMode) -> &'static str {
    match mode {
        DisplayMode::AlertsAndAgenda => "Erinnerungen & Agenda",
        DisplayMode::AgendaOnly => "Nur Agenda",
        DisplayMode::Off => "Aus",
    }
}

fn lead_override(p: Tok, calendar: &Calendar, selector: &str) -> El {
    let presets: [(Option<i64>, &'static str); 5] = [
        (None, "Standard"),
        (Some(60), "1 Min"),
        (Some(120), "2 Min"),
        (Some(300), "5 Min"),
        (Some(900), "15 Min"),
    ];
    let selected = presets
        .iter()
        .position(|(seconds, _)| *seconds == calendar.lead_override)
        .unwrap_or(0);
    let options = presets
        .iter()
        .map(|(seconds, label)| {
            let seconds = *seconds;
            let id = selector.to_string();
            (
                *label,
                Action::SetCalendarLeadOverride {
                    calendar: id,
                    seconds,
                },
            )
        })
        .collect();
    segmented_block(
        p,
        &format!("calendar-{selector}-lead"),
        "Erinnern vor",
        Some("Überschreibt die Vorlaufzeit für diesen Kalender."),
        options,
        selected,
        STRIP_WIDTH,
    )
}

fn filter_group(
    p: Tok,
    selector: &str,
    title: &str,
    options: Vec<(&'static str, bool, EventType)>,
) -> El {
    let chips = options.into_iter().map(|(label, on, kind)| {
        let id = selector.to_string();
        chip_toggle(
            p,
            &format!("calendar-{selector}-type-{}", kind.label()),
            label.to_string(),
            on,
            Action::SetCalendarEventType {
                calendar: id,
                kind,
                included: !on,
            },
        )
    });
    filter_block(p, selector, "types", title, chips)
}

fn filter_group_rsvp(p: Tok, calendar: &Calendar, selector: &str) -> El {
    let chips = Rsvp::ALL.iter().map(|rsvp| {
        let rsvp = *rsvp;
        let id = selector.to_string();
        chip_toggle(
            p,
            &format!("calendar-{selector}-rsvp-{}", rsvp.label()),
            rsvp_label(rsvp).to_string(),
            calendar.options.includes_rsvp(rsvp),
            Action::SetCalendarRsvp {
                calendar: id,
                rsvp,
                included: !calendar.options.includes_rsvp(rsvp),
            },
        )
    });
    filter_block(p, selector, "rsvp", "Antworten", chips)
}

fn filter_group_busy(p: Tok, calendar: &Calendar, selector: &str) -> El {
    let chips = Busy::ALL.iter().map(|busy| {
        let busy = *busy;
        let id = selector.to_string();
        chip_toggle(
            p,
            &format!("calendar-{selector}-busy-{}", busy.label()),
            busy_label(busy).to_string(),
            calendar.options.includes_busy(busy),
            Action::SetCalendarBusy {
                calendar: id,
                busy,
                included: !calendar.options.includes_busy(busy),
            },
        )
    });
    filter_block(p, selector, "busy", "Beschäftigt-Status", chips)
}

fn filter_block(
    p: Tok,
    selector: &str,
    kind: &str,
    title: &str,
    chips: impl Iterator<Item = El>,
) -> El {
    col()
        .key(format!("calendar-{selector}-{kind}"))
        .w_full()
        .px(space::S3)
        .py(space::S1)
        .gap(4.0)
        .child(text(title).key("label").font(type_::LABEL).color(p.text2))
        .child(chip_row("chips", chips))
}

fn event_type_label(kind: EventType) -> &'static str {
    match kind {
        EventType::Default => "Standard",
        EventType::FocusTime => "Fokuszeit",
        EventType::OutOfOffice => "Abwesend",
        EventType::WorkingLocation => "Arbeitsort",
        EventType::Birthday => "Geburtstag",
        EventType::FromGmail => "Aus Gmail",
        EventType::Unknown => "Unbekannt",
    }
}

fn rsvp_label(rsvp: Rsvp) -> &'static str {
    match rsvp {
        Rsvp::Accepted => "Zugesagt",
        Rsvp::Tentative => "Vielleicht",
        Rsvp::NeedsAction => "Keine Antwort",
        Rsvp::Declined => "Abgesagt",
        Rsvp::Unknown => "Unbekannt",
    }
}

fn busy_label(busy: Busy) -> &'static str {
    match busy {
        Busy::Busy => "Beschäftigt",
        Busy::Free => "Frei",
        Busy::Unknown => "Unbekannt",
    }
}

/// The manual client ID: an add-only entry for one more desktop client.
///
/// It dispatches [`Action::AddGoogleClient`] and never edits or clears an existing client. A
/// blank field is inert and a duplicate is idempotent, both in the backend.
fn manual(state: &State, p: Tok) -> El {
    let open = state.edit.manual_client_open;
    let section = col().key("developer").w_full().gap(4.0).child(
        row()
            .key("developer-toggle")
            .role("button")
            .label("Client-ID eingeben")
            .expanded(open)
            .focusable(true)
            .center_y()
            .h(30.)
            .gap(space::S2)
            .radius(radius::MD)
            .hover(p.track)
            .on_press(|s: &mut State, tx: &mut rune::Tx| {
                s.edit.manual_client_open = !s.edit.manual_client_open;
                if s.edit.manual_client_open {
                    tx.scroll_to_bottom_instant("settings-scroll");
                    tx.focus("google-client-field", true);
                }
            })
            .child(disclosure(p, open))
            .child(
                text("Client-ID eingeben")
                    .font(type_::BODY)
                    .color(p.text2)
                    .a11y_hidden(),
            ),
    );
    if !open {
        return section;
    }
    section.child(
        row()
            .key("developer-row")
            .w_full()
            .gap(space::S2)
            .center_y()
            .child(
                text_input(&state.edit.google_client_id, type_::BODY)
                    .key("google-client-field")
                    .label("OAuth-Desktop-Client-ID hinzufügen")
                    .help("Gib die öffentliche Client-ID deiner Google-Desktop-App ein.")
                    .h(28.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .px(space::S2)
                    .fill(p.panel)
                    .border(1.0, p.border)
                    .radius(6.0)
                    .on_edit(|s: &mut State| &mut s.edit.google_client_id)
                    .on_submit(|s: &mut State, _| {
                        let value = s.edit.google_client_id.text.clone();
                        s.dispatch(Action::AddGoogleClient(value));
                    }),
            )
            .child(controls::button(
                p,
                "save-client-id",
                "Client hinzufügen",
                |s: &mut State| {
                    let value = s.edit.google_client_id.text.clone();
                    s.dispatch(Action::AddGoogleClient(value));
                },
                ButtonKind::Neutral,
            )),
    )
}

/// The calendar's colour as a small dot, muted when the provider reports none.
fn swatch(p: Tok, value: Option<&str>) -> El {
    let fill = value
        .and_then(rune::hex)
        .unwrap_or_else(|| p.text2.alpha(0.45));
    el().key("swatch")
        .size(8.0, 8.0)
        .radius(4.0)
        .fill(fill)
        .a11y_hidden()
}

/// The disclosure caret: the same glyph, turned over while open.
fn disclosure(p: Tok, open: bool) -> El {
    text("⌄")
        .key("disclosure")
        .font(type_::LABEL)
        .color(if open { p.text } else { p.text2 })
        .rotate(if open { std::f32::consts::PI } else { 0.0 })
        .a11y_hidden()
}

/// Opens or closes one account's options without touching what they hold.
fn toggle_account(state: &mut State, id: &str) {
    if state.edit.nickname_target.as_deref() == Some(id) {
        state.edit.nickname_target = None;
        return;
    }
    let current = state
        .settings
        .account_nickname(id)
        .unwrap_or_default()
        .to_string();
    state.edit.account_nickname = rune::TextEdit::new(current);
    state.edit.nickname_target = Some(id.to_string());
}

/// Opens or closes one calendar's options without touching what they hold.
fn toggle_calendar(state: &mut State, selector: &str) {
    let Some(calendar) = state.calendar_by_selector(selector) else {
        return;
    };
    let scope = state.calendar_scope(calendar);
    if state.edit.alias_target.as_deref() == Some(scope.as_str()) {
        state.edit.alias_target = None;
        return;
    }
    let current = state
        .calendar_alias_for(calendar)
        .unwrap_or_default()
        .to_string();
    state.edit.calendar_alias = rune::TextEdit::new(current);
    state.edit.alias_target = Some(scope);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Account, Calendar, CalendarAccess, Effect, GoogleClient};
    use rune::{Cx, Env, Runtime};

    /// The content area the parent supplies below the heading.
    const PANE: (f32, f32) = (512.0, 434.0);
    /// The first synthetic desktop client of the fixture.
    const CLIENT_A: &str = "alpha-client.apps.googleusercontent.com";
    /// The second synthetic desktop client of the fixture.
    const CLIENT_B: &str = "beta-client.apps.googleusercontent.com";

    fn pane_view(state: &State, _: &mut Cx<State>) -> El {
        // The pane owns its scroll page; this box is the height the settings page leaves it.
        col()
            .key("pane-box")
            .w(PANE.0)
            .h(PANE.1)
            .child(view(state, crate::ui::theme(state)))
    }

    fn pane(state: State) -> Runtime<State> {
        Runtime::new(state, pane_view, PANE, Env::new(true, 1.0))
    }

    fn account(id: &str, name: &str, email: &str) -> Account {
        Account {
            id: id.to_string(),
            display_name: name.to_string(),
            email: email.to_string(),
            enabled: true,
        }
    }

    fn calendar(id: &str, account_id: &str, name: &str, color: Option<&str>) -> Calendar {
        Calendar {
            id: id.to_string(),
            account_id: account_id.to_string(),
            display_name: name.to_string(),
            primary: false,
            selected: true,
            alert_enabled: true,
            lead_override: None,
            color: color.map(str::to_string),
            access: CalendarAccess::Full,
            options: crate::state::CalendarOptions::default(),
        }
    }

    /// Four synthetic accounts with calendars, and the client bindings the test asks for.
    ///
    /// Two clients own two accounts each, so a pane that grouped by account order instead of by
    /// binding would paint the wrong rows. Nothing here is read from a real account.
    fn clients_state(clients: &[&str], bindings: &[(&str, &str)]) -> State {
        let mut state = State::default();
        state.settings.google_client_id = CLIENT_A.to_string();
        state.settings.has_client_configuration = true;
        for (id, name, email) in [
            ("studio", "Studio", "studio@example.com"),
            ("research", "Research", "research@example.com"),
            ("personal", "Persönlich", "privat@example.com"),
            ("verein", "Verein", "verein@example.com"),
        ] {
            state.accounts.push(account(id, name, email));
        }
        for (id, owner, name, color) in [
            ("team", "studio", "Team", Some("#df996d")),
            ("projects", "studio", "Projekte", Some("#81958c")),
            ("research-primary", "research", "Research", Some("#7d8fa8")),
            ("personal-team", "personal", "Team", Some("#978ba0")),
            ("family", "personal", "Familie", Some("#b59b74")),
            ("verein-team", "verein", "Verein", Some("#8aa37b")),
        ] {
            state.calendars.push(calendar(id, owner, name, color));
        }
        state.seed_google_clients_for_test(clients, bindings);
        state
    }

    /// Two clients with two bound accounts each, interleaved so order never implies ownership.
    fn two_clients() -> State {
        clients_state(
            &[CLIENT_A, CLIENT_B],
            &[
                ("studio", CLIENT_A),
                ("research", CLIENT_A),
                ("personal", CLIENT_B),
                ("verein", CLIENT_B),
            ],
        )
    }

    /// Two clients whose accounts are all unbound: no account names any rendered client.
    fn empty_clients() -> State {
        clients_state(&[CLIENT_A, CLIENT_B], &[])
    }

    /// A bound client and an unbound one: only the first may offer provider actions.
    fn partly_bound() -> State {
        clients_state(
            &[CLIENT_A, CLIENT_B],
            &[("studio", CLIENT_A), ("research", CLIENT_A)],
        )
    }

    /// One client of the fixture, by its saved public id.
    fn client_of(state: &State, id: &str) -> GoogleClient {
        state
            .google_clients()
            .into_iter()
            .find(|client| client.id == id)
            .unwrap_or_else(|| panic!("the fixture has no client {id}"))
    }

    /// The group key of one client, derived exactly as the pane derives it.
    fn group_key(state: &State, id: &str) -> String {
        format!("client-{}", client_of(state, id).instance)
    }

    /// The key of one control on a client's row, derived exactly as the pane derives it.
    fn control_key(state: &State, id: &str, control: &str) -> String {
        format!("{}-{control}", group_key(state, id))
    }

    /// The keys below one element whose key starts with `prefix`.
    ///
    /// Reads the laid-out paths, so a row that is painted somewhere else is never counted as a
    /// member of the group it belongs to.
    fn descendants(rt: &Runtime<State>, key: &str, prefix: &str) -> Vec<String> {
        let path = rt
            .elements()
            .into_iter()
            .find(|element| !element.exiting && element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element {key:?} is laid out"))
            .path;
        let root = format!("{path}/");
        rt.elements()
            .into_iter()
            .filter(|element| !element.exiting)
            .filter(|element| element.path.starts_with(&root))
            .filter_map(|element| element.key)
            .filter(|key| key.starts_with(prefix))
            .collect()
    }

    /// One calendar of the fixture, found by the account and provider id that identify it.
    ///
    /// A missing calendar fails here rather than letting a key fall back to something else: a
    /// test must never pass by translating a key the view would not have built.
    fn fixture_calendar<'a>(state: &'a State, account: &str, id: &str) -> &'a Calendar {
        state
            .calendars
            .iter()
            .find(|calendar| calendar.account_id == account && calendar.id == id)
            .unwrap_or_else(|| panic!("the fixture has no calendar {account}::{id}"))
    }

    /// The control key for one calendar, derived exactly as the view derives it.
    fn calendar_key(state: &State, account: &str, id: &str, suffix: &str) -> String {
        format!(
            "calendar-{}-{suffix}",
            state.calendar_selector(fixture_calendar(state, account, id))
        )
    }

    /// The account-scoped identity the settings store uses for one calendar's alias.
    fn alias_scope(state: &State, account: &str, id: &str) -> String {
        state.calendar_scope(fixture_calendar(state, account, id))
    }

    fn rect(rt: &Runtime<State>, key: &str) -> [f32; 4] {
        rt.elements()
            .into_iter()
            .find(|element| !element.exiting && element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element {key:?} is laid out"))
            .rect
    }

    fn text_of(rt: &Runtime<State>, key: &str) -> Option<String> {
        rt.elements()
            .into_iter()
            .find(|element| !element.exiting && element.key.as_deref() == Some(key))
            .and_then(|element| element.text)
    }

    fn label_of(rt: &Runtime<State>, key: &str) -> Option<String> {
        rt.elements()
            .into_iter()
            .find(|element| !element.exiting && element.key.as_deref() == Some(key))
            .and_then(|element| element.label)
    }

    /// Every text the pane paints, in layout order.
    fn texts(rt: &Runtime<State>) -> Vec<String> {
        rt.elements()
            .into_iter()
            .filter(|element| !element.exiting)
            .filter_map(|element| element.text)
            .collect()
    }

    /// Whether a key names a client group root (`client-<instance>`).
    fn is_group_key(key: &str) -> bool {
        key.strip_prefix("client-")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    }

    /// A control that is laid out and not disabled. An absent control is never available.
    fn available(rt: &Runtime<State>, key: &str) -> bool {
        rt.elements()
            .into_iter()
            .find(|element| !element.exiting && element.key.as_deref() == Some(key))
            .is_some_and(|element| !element.disabled)
    }

    fn inside(rect: [f32; 4], area: (f32, f32)) -> bool {
        let [x, y, w, h] = rect;
        x >= -0.5
            && y >= -0.5
            && w > 0.0
            && h > 0.0
            && x + w <= area.0 + 0.5
            && y + h <= area.1 + 0.5
    }

    fn press(rt: &mut Runtime<State>, key: &str) {
        crate::testkit::press(rt, key);
    }

    /// A press after a wheel scroll: let the momentum settle before the click, so a target that
    /// the scroll has just brought into view is not carried out again mid-fling.
    fn press_settled(rt: &mut Runtime<State>, key: &str) {
        crate::testkit::reveal(rt, key);
        rt.frame(0.4);
        crate::testkit::reveal(rt, key);
        rt.click(key);
        rt.frame(crate::testkit::FRAME);
    }

    /// DEV-437: every configured client owns one group, and every bound account sits in the group
    /// its binding names — not in the group its position in `state.accounts` would suggest.
    #[test]
    fn every_client_owns_one_group_and_every_bound_account_sits_in_it() {
        let state = two_clients();
        let a = client_of(&state, CLIENT_A);
        let b = client_of(&state, CLIENT_B);
        assert_ne!(
            a.instance, b.instance,
            "each client owns an opaque instance"
        );
        assert!(
            !a.label.trim().is_empty() && a.label != b.label,
            "each client owns its own label: {:?} vs {:?}",
            a.label,
            b.label
        );
        let a_group = group_key(&state, CLIENT_A);
        let b_group = group_key(&state, CLIENT_B);
        let mut rt = pane(state);
        rt.frame(0.0);

        assert!(rt.find(&a_group).is_some(), "the first client is a group");
        assert!(rt.find(&b_group).is_some(), "the second client is a group");
        assert!(
            rect(&rt, &a_group)[1] < rect(&rt, &b_group)[1],
            "the groups keep the saved client order"
        );
        assert_eq!(
            text_of(&rt, &format!("{a_group}-name")).as_deref(),
            Some(a.label.as_str()),
            "the client label is its own text element"
        );
        assert_eq!(
            text_of(&rt, &format!("{b_group}-name")).as_deref(),
            Some(b.label.as_str())
        );

        assert_eq!(
            descendants(&rt, &a_group, "account-group-"),
            vec![
                "account-group-studio".to_string(),
                "account-group-research".to_string()
            ],
            "the first client owns exactly its two bound accounts"
        );
        assert_eq!(
            descendants(&rt, &b_group, "account-group-"),
            vec![
                "account-group-personal".to_string(),
                "account-group-verein".to_string()
            ],
            "the second client owns exactly its two bound accounts"
        );
        for account in ["studio", "research", "personal", "verein"] {
            assert!(
                rt.find(&format!("account-{account}-name")).is_some(),
                "every bound account keeps its identity row: {account}"
            );
        }
    }

    /// A client without an account is still a group, with its own actions and no borrowed rows.
    #[test]
    fn an_empty_client_still_offers_its_own_controls() {
        let state = empty_clients();
        let a_group = group_key(&state, CLIENT_A);
        let mut rt = pane(state);
        rt.frame(0.0);

        assert!(
            rt.find(&a_group).is_some(),
            "a client without accounts is still a group"
        );
        assert!(
            rt.find(&format!("{a_group}-empty")).is_some(),
            "the empty group says that it has no account yet"
        );
        for control in ["add", "renew", "remove"] {
            assert!(
                available(&rt, &format!("{a_group}-{control}")),
                "an empty client offers {control}"
            );
        }
        assert!(
            descendants(&rt, &a_group, "account-group-").is_empty(),
            "an unbound account is never borrowed into another client's group"
        );
        assert_eq!(
            descendants(&rt, "unbound", "account-group-"),
            vec![
                "account-group-studio".to_string(),
                "account-group-research".to_string(),
                "account-group-personal".to_string(),
                "account-group-verein".to_string()
            ],
            "every unbound account is listed once, outside the groups"
        );
    }

    /// Each group names its own add, renew and remove controls, with the agreed wording.
    #[test]
    fn each_client_group_names_its_own_controls() {
        let state = two_clients();
        let a_group = group_key(&state, CLIENT_A);
        let b_group = group_key(&state, CLIENT_B);
        let mut rt = pane(state);
        rt.frame(0.0);

        for group in [&a_group, &b_group] {
            let add = format!("{group}-add");
            assert_eq!(
                label_of(&rt, &add).as_deref(),
                Some("Konto hinzufügen"),
                "the add control is announced as adding one account"
            );
            assert!(available(&rt, &add));
            assert_eq!(
                label_of(&rt, &format!("{group}-renew")).as_deref(),
                Some("JSON erneuern")
            );
            assert!(available(&rt, &format!("{group}-renew")));
            assert!(
                !available(&rt, &format!("{group}-cancel")),
                "no attempt, no cancel"
            );
            assert!(
                !available(&rt, &format!("{group}-remove")),
                "a client with accounts is never removed in one step"
            );
        }
        let visible = texts(&rt);
        assert_eq!(
            visible
                .iter()
                .filter(|text| text.as_str() == "+ Konto")
                .count(),
            2,
            "each client shows one visible add label: {visible:?}"
        );
    }

    /// Adding an account reaches the client whose control was pressed, never the first row.
    #[test]
    fn adding_an_account_targets_the_client_that_was_pressed() {
        let state = two_clients();
        let a = client_of(&state, CLIENT_A).instance;
        let b = client_of(&state, CLIENT_B).instance;
        let b_add = control_key(&state, CLIENT_B, "add");
        let a_add = control_key(&state, CLIENT_A, "add");
        let mut rt = pane(state);
        rt.frame(0.0);

        press(&mut rt, &b_add);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::AddAccountForClient {
                client: CLIENT_B.to_string(),
                instance: b,
            }),
            "the second client's control names the second client"
        );

        press(&mut rt, &a_add);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::AddAccountForClient {
                client: CLIENT_A.to_string(),
                instance: a,
            }),
            "and the first names the first: no first-row inference"
        );
    }

    /// Removing a client starts the confirmation for exactly the client that was pressed.
    #[test]
    fn removing_an_empty_client_starts_that_clients_confirmation() {
        let state = empty_clients();
        let instance = client_of(&state, CLIENT_B).instance;
        let remove = control_key(&state, CLIENT_B, "remove");
        let other = control_key(&state, CLIENT_A, "remove");
        let account_count = state.accounts.len();
        let mut rt = pane(state);
        rt.frame(0.0);

        assert!(
            available(&rt, &remove) && available(&rt, &other),
            "two empty clients offer two distinct removals"
        );
        assert_ne!(remove, other);
        press(&mut rt, &remove);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::RemoveGoogleClient {
                client: CLIENT_B.to_string(),
                instance,
            })
        );
        assert_eq!(
            rt.state.pending_client_removal(),
            Some(CLIENT_B),
            "the confirmation names the pressed client"
        );
        assert_ne!(
            rt.state.pending_client_removal(),
            Some(CLIENT_A),
            "the neighbouring client is never the target"
        );
        assert_eq!(
            rt.state.accounts.len(),
            account_count,
            "starting a confirmation removes nothing and cascades nothing"
        );
    }

    /// A client with accounts or with work in flight never offers a one-step removal.
    #[test]
    fn a_bound_or_busy_client_offers_no_removal() {
        let state = two_clients();
        let bound = control_key(&state, CLIENT_A, "remove");
        let mut rt = pane(state);
        rt.frame(0.0);
        assert!(
            !available(&rt, &bound),
            "a client that owns accounts is never removed in one step"
        );

        let state = empty_clients();
        let add = control_key(&state, CLIENT_A, "add");
        let remove = control_key(&state, CLIENT_A, "remove");
        let mut rt = pane(state);
        rt.frame(0.0);
        assert!(
            available(&rt, &remove),
            "an idle empty client offers removal"
        );
        press(&mut rt, &add);
        assert!(
            client_of(&rt.state, CLIENT_A).connecting,
            "the press starts this client's own attempt"
        );
        assert!(
            !available(&rt, &remove),
            "a pending attempt blocks the removal of its own client"
        );
    }

    /// One client's sign-in is that client's alone: the other client stays usable.
    #[test]
    fn a_running_sign_in_belongs_to_its_client_and_leaves_the_other_usable() {
        let state = two_clients();
        let a = client_of(&state, CLIENT_A).instance;
        let b = client_of(&state, CLIENT_B).instance;
        let a_add = control_key(&state, CLIENT_A, "add");
        let mut rt = pane(state);
        rt.frame(0.0);
        press(&mut rt, &a_add);

        let client = client_of(&rt.state, CLIENT_A);
        assert!(
            client.connecting,
            "the pressed client shows its own attempt"
        );
        assert!(
            client.attempt.is_some(),
            "the row captures the attempt its cancel needs"
        );
        assert!(
            !available(&rt, &a_add),
            "one attempt at a time for the same client"
        );
        let a_cancel = control_key(&rt.state, CLIENT_A, "cancel");
        assert!(
            available(&rt, &a_cancel),
            "the running attempt can be abandoned"
        );
        assert_eq!(
            label_of(&rt, &a_cancel).as_deref(),
            Some("Anmeldung abbrechen")
        );
        assert!(
            !available(&rt, &control_key(&rt.state, CLIENT_A, "renew")),
            "a client does not re-import while it is signing in"
        );

        let b_add = control_key(&rt.state, CLIENT_B, "add");
        assert!(available(&rt, &b_add), "the other client stays usable");
        assert!(
            !available(&rt, &control_key(&rt.state, CLIENT_B, "cancel")),
            "only the client with the attempt offers a cancel"
        );
        press(&mut rt, &b_add);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::AddAccountForClient {
                client: CLIENT_B.to_string(),
                instance: b,
            }),
            "the second client starts its own attempt"
        );
        assert!(
            client_of(&rt.state, CLIENT_A).connecting,
            "the first attempt is untouched: {a}"
        );
    }

    /// Cancelling names the row's own attempt, so a stale press cannot end another client's work.
    #[test]
    fn a_sign_in_is_cancelled_with_its_own_attempt() {
        let state = two_clients();
        let instance = client_of(&state, CLIENT_A).instance;
        let add = control_key(&state, CLIENT_A, "add");
        let mut rt = pane(state);
        rt.frame(0.0);
        press(&mut rt, &add);

        let attempt = client_of(&rt.state, CLIENT_A)
            .attempt
            .expect("a running attempt is captured for its cancel");
        let cancel = control_key(&rt.state, CLIENT_A, "cancel");
        press(&mut rt, &cancel);
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::CancelClientConnect {
                client: CLIENT_A.to_string(),
                instance,
                attempt,
            }),
            "the cancel carries the captured attempt of the row it was pressed on"
        );
        assert!(
            client_of(&rt.state, CLIENT_A).connecting,
            "cancelling is an intent: the row waits for the session's outcome"
        );
        assert!(
            !client_of(&rt.state, CLIENT_B).connecting,
            "the other client never joins the attempt"
        );
    }

    /// The account actions address the client that owns the account and the account itself.
    #[test]
    fn an_accounts_actions_address_its_client_and_its_account() {
        let state = two_clients();
        let instance = client_of(&state, CLIENT_A).instance;
        let mut rt = pane(state);
        rt.frame(0.0);
        press(&mut rt, "account-studio-options");
        press(&mut rt, "remove-account-studio");
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::RemoveClientAccount {
                client: CLIENT_A.to_string(),
                instance,
                account: "studio".to_string(),
            }),
            "removing an account names its client and the account"
        );
        assert_eq!(
            rt.state.pending_removal.as_deref(),
            Some("studio"),
            "the existing account confirmation starts"
        );

        let state = two_clients();
        let instance = client_of(&state, CLIENT_A).instance;
        let mut rt = pane(state);
        rt.frame(0.0);
        press(&mut rt, "account-studio-options");
        press(&mut rt, "reconnect-account-studio");
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::ReconnectClientAccount {
                client: CLIENT_A.to_string(),
                instance,
                account: "studio".to_string(),
            }),
            "reconnecting an account names its client and the account"
        );
        assert!(client_of(&rt.state, CLIENT_A).connecting);
        assert!(
            !client_of(&rt.state, CLIENT_B).connecting,
            "the other client is not signing in"
        );
    }

    /// A sign-in in one client never disables another client's account actions.
    #[test]
    fn a_sign_in_in_another_client_keeps_an_accounts_actions_usable() {
        let state = two_clients();
        let instance = client_of(&state, CLIENT_A).instance;
        let b_add = control_key(&state, CLIENT_B, "add");
        let mut rt = pane(state);
        rt.frame(0.0);
        press(&mut rt, &b_add);
        assert!(client_of(&rt.state, CLIENT_B).connecting);

        press(&mut rt, "account-studio-options");
        assert!(
            available(&rt, "reconnect-account-studio"),
            "studio belongs to the idle client, so its reconnect stays usable"
        );
        press(&mut rt, "reconnect-account-studio");
        assert_eq!(
            rt.state.last_action(),
            Some(&Action::ReconnectClientAccount {
                client: CLIENT_A.to_string(),
                instance,
                account: "studio".to_string(),
            })
        );
        assert!(client_of(&rt.state, CLIENT_A).connecting);
        assert!(
            client_of(&rt.state, CLIENT_B).connecting,
            "the other client's attempt is untouched"
        );
    }

    /// An account that names no rendered client is kept visible, separate and locally editable.
    #[test]
    fn unbound_accounts_are_listed_separately_without_provider_actions() {
        let state = partly_bound();
        assert_eq!(state.account_client_id("studio"), Some(CLIENT_A));
        assert_eq!(state.account_client_id("personal"), None);
        let a_group = group_key(&state, CLIENT_A);
        let b_group = group_key(&state, CLIENT_B);
        let family = calendar_key(&state, "personal", "family", "enabled");
        let mut rt = pane(state);
        rt.frame(0.0);

        assert!(
            texts(&rt).iter().any(|text| text == "Zuordnung fehlt"),
            "the pane says which accounts have no client"
        );
        assert_eq!(
            descendants(&rt, "unbound", "account-group-"),
            vec![
                "account-group-personal".to_string(),
                "account-group-verein".to_string()
            ]
        );
        assert!(
            descendants(&rt, &a_group, "account-group-")
                .iter()
                .all(|key| key.contains("studio") || key.contains("research")),
            "no unbound account is borrowed into a client group"
        );
        let unbound = rect(&rt, "unbound");
        assert!(
            unbound[1] > rect(&rt, &a_group)[1] && unbound[1] > rect(&rt, &b_group)[1],
            "the unbound rows follow the client groups"
        );

        assert!(
            rt.state.take_effects().is_empty(),
            "rendering an unbound row queues no provider work"
        );

        press(&mut rt, "account-personal-options");
        // Both provider controls name a client. Without one they are never rendered, so no
        // press can start a sign-in or a removal for this row.
        for key in [
            "reconnect-account-personal",
            "remove-account-personal",
            "account-actions",
        ] {
            assert!(
                rt.find(key).is_none(),
                "{key} needs a client and is absent on an unbound row"
            );
        }
        assert!(
            rt.state.pending_removal.is_none() && rt.state.pending_client_removal().is_none(),
            "nothing waits for a confirmation"
        );

        // What stays local still works: the account switch and its calendars.
        press(&mut rt, "account-personal-enabled");
        assert!(
            !rt.state.account("personal").unwrap().enabled,
            "the unbound account can still be paused"
        );
        assert!(
            rt.state.account("studio").unwrap().enabled,
            "and the bound account is untouched"
        );
        press(&mut rt, &family);
        assert!(
            !rt.state.calendar("family").unwrap().selected,
            "the calendars of an unbound account stay switchable"
        );
        assert!(rt.state.calendar("team").unwrap().selected);
    }

    /// The manual entry is add-only: it starts empty and adds exactly what was typed.
    #[test]
    fn manual_disclosure_keeps_the_draft_without_submitting_it() {
        let mut rt = pane(State::default());
        rt.frame(0.);
        assert!(rt.find("google-client-field").is_none());
        assert!(rt.find("save-client-id").is_none());
        assert_eq!(
            label_of(&rt, "developer-toggle").as_deref(),
            Some("Client-ID eingeben")
        );
        press(&mut rt, "developer-toggle");
        rt.update(|s, _| s.edit.google_client_id = rune::TextEdit::new("draft"));
        rt.frame(0.);
        press(&mut rt, "developer-toggle");
        rt.frame(0.5);
        assert!(rt.find("google-client-field").is_none());
        press(&mut rt, "developer-toggle");
        assert_eq!(
            text_of(&rt, "google-client-field").as_deref(),
            Some("draft")
        );
        assert!(rt.state.effects.is_empty());
        assert!(rt.state.google_clients().is_empty());
    }

    #[test]
    fn the_manual_entry_adds_the_typed_client_and_a_blank_submit_adds_nothing() {
        let mut state = two_clients();
        // What a load does once the saved settings have been read.
        state.refresh();
        let before = state.google_clients().len();
        let mut rt = pane(state);
        rt.frame(0.0);
        press_settled(&mut rt, "developer-toggle");
        assert_eq!(
            text_of(&rt, "google-client-field").unwrap_or_default(),
            "",
            "the add-only field starts empty, whatever is saved"
        );

        press(&mut rt, "save-client-id");
        assert_eq!(
            rt.state.google_clients().len(),
            before,
            "a blank submit adds no client"
        );
        assert_eq!(
            rt.state.settings.google_client_id, CLIENT_A,
            "and it edits no saved configuration"
        );

        rt.update(|s, _| {
            s.edit.google_client_id = rune::TextEdit::new("  gamma-client  ".to_string());
        });
        rt.frame(0.0);
        press(&mut rt, "save-client-id");
        match rt.state.last_action() {
            Some(Action::AddGoogleClient(value)) => assert_eq!(
                value.trim(),
                "gamma-client",
                "the submit adds what was typed"
            ),
            other => panic!("the submit dispatches AddGoogleClient, got {other:?}"),
        }
        let ids: Vec<String> = rt
            .state
            .google_clients()
            .into_iter()
            .map(|client| client.id)
            .collect();
        assert!(
            ids.iter().any(|id| id == "gamma-client"),
            "the added client is kept: {ids:?}"
        );
        assert!(
            ids.iter().any(|id| id == CLIENT_A) && ids.iter().any(|id| id == CLIENT_B),
            "the existing clients stay configured: {ids:?}"
        );
    }

    /// A saved client is never shown or edited in the add-only entry.
    #[test]
    fn the_manual_entry_never_edits_a_saved_client() {
        let mut state = two_clients();
        state.settings.google_client_id = CLIENT_B.to_string();
        state.refresh();
        let mut rt = pane(state);
        rt.frame(0.0);
        press_settled(&mut rt, "developer-toggle");

        assert_eq!(
            text_of(&rt, "google-client-field").unwrap_or_default(),
            "",
            "the field never carries the saved client id"
        );
        assert_eq!(rt.state.settings.google_client_id, CLIENT_B);
        assert!(
            rt.state
                .google_clients()
                .iter()
                .any(|client| client.id == CLIENT_B),
            "the saved client stays configured"
        );
    }

    /// The copy promises an addition, never a deletion of an existing client.
    #[test]
    fn the_manual_copy_adds_a_client_and_never_promises_a_delete() {
        let mut rt = pane(two_clients());
        rt.frame(0.0);

        assert!(rt.find("developer-hint").is_none());
        press_settled(&mut rt, "developer-toggle");
        assert_eq!(
            label_of(&rt, "save-client-id").as_deref(),
            Some("Client hinzufügen")
        );
        assert_eq!(
            label_of(&rt, "google-client-field").as_deref(),
            Some("OAuth-Desktop-Client-ID hinzufügen")
        );
        assert!(!texts(&rt).iter().any(|text| text.contains("löscht")));
        assert!(
            rt.find("google-client-field").is_some() && rt.find("save-client-id").is_some(),
            "the manual entry keeps its established keys"
        );
    }

    /// Every bound account keeps its identity row, and every calendar its own switch.
    #[test]
    fn each_account_renders_its_identity_row_and_one_switch_per_calendar() {
        let state = two_clients();
        let team = calendar_key(&state, "studio", "team", "enabled");
        let projects = calendar_key(&state, "studio", "projects", "enabled");
        let personal_team = calendar_key(&state, "personal", "personal-team", "enabled");
        let family = calendar_key(&state, "personal", "family", "enabled");
        let mut rt = pane(state);
        rt.frame(0.0);

        assert_eq!(
            text_of(&rt, "account-studio-name").as_deref(),
            Some("Studio"),
            "the account name leads the identity row"
        );
        assert_eq!(
            text_of(&rt, "account-studio-email").as_deref(),
            Some("studio@example.com"),
            "the address follows the name"
        );
        assert_eq!(
            text_of(&rt, "account-personal-name").as_deref(),
            Some("Persönlich")
        );
        assert!(
            rect(&rt, "account-studio-options")[1] < rect(&rt, "account-personal-options")[1],
            "the provider's account order is kept: Studio stays first"
        );

        assert_eq!(
            label_of(&rt, &team).as_deref(),
            Some("Team · studio@example.com"),
            "the switch is named after its calendar and its account's address"
        );
        for key in [&team, &projects, &personal_team, &family] {
            let element = rt
                .elements()
                .into_iter()
                .find(|element| element.key.as_deref() == Some(key.as_str()))
                .unwrap_or_else(|| panic!("{key} is missing"));
            assert_eq!(element.role, "switch", "{key} is a switch, not a button");
        }
        assert_eq!(
            [&team, &projects, &personal_team, &family]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            4,
            "each calendar owns a distinct key"
        );
    }

    #[test]
    fn each_calendar_switch_changes_only_its_own_calendar() {
        let state = two_clients();
        let team = calendar_key(&state, "studio", "team", "enabled");
        let family = calendar_key(&state, "personal", "family", "enabled");
        let mut rt = pane(state);
        rt.frame(0.0);

        press(&mut rt, &team);
        assert!(!rt.state.calendar("team").unwrap().selected);
        assert!(rt.state.calendar("projects").unwrap().selected);
        assert!(rt.state.calendar("personal-team").unwrap().selected);
        assert!(rt.state.calendar("family").unwrap().selected);
        let effects = rt.state.take_effects();
        assert!(
            effects.contains(&Effect::SaveSettings),
            "the choice is saved: {effects:?}"
        );
        assert!(
            effects.contains(&Effect::Refresh),
            "the agenda is re-derived: {effects:?}"
        );

        press(&mut rt, &family);
        assert!(!rt.state.calendar("family").unwrap().selected);
        assert!(
            !rt.state.calendar("team").unwrap().selected,
            "one switch does not revive another"
        );

        press(&mut rt, &team);
        assert!(rt.state.calendar("team").unwrap().selected);
        assert!(!rt.state.calendar("family").unwrap().selected);
    }

    #[test]
    fn an_account_switch_pauses_only_that_account_and_keeps_its_calendars() {
        let mut rt = pane(two_clients());
        rt.frame(0.0);
        assert!(
            rt.find("account-studio-enabled").is_none(),
            "account switches live in the disclosed row"
        );
        press(&mut rt, "account-studio-options");
        assert!(rt.find("account-studio-enabled").is_some());

        press(&mut rt, "account-studio-enabled");
        assert!(!rt.state.account("studio").unwrap().enabled);
        assert!(rt.state.account("personal").unwrap().enabled);
        assert!(rt.state.calendar("team").unwrap().selected);
        assert!(rt.state.calendar("projects").unwrap().selected);
        let effects = rt.state.take_effects();
        assert!(effects.contains(&Effect::SaveSettings));
        assert!(effects.contains(&Effect::Refresh));
    }

    #[test]
    fn account_and_calendar_switches_change_independently_in_one_pass() {
        let state = two_clients();
        let projects = calendar_key(&state, "studio", "projects", "enabled");
        let personal_team = calendar_key(&state, "personal", "personal-team", "enabled");
        let team = calendar_key(&state, "studio", "team", "enabled");
        let mut rt = pane(state);
        rt.frame(0.0);

        press(&mut rt, &projects);
        press(&mut rt, "account-personal-options");
        press(&mut rt, "account-personal-enabled");
        press(&mut rt, &personal_team);

        assert!(!rt.state.calendar("projects").unwrap().selected);
        assert!(!rt.state.account("personal").unwrap().enabled);
        assert!(!rt.state.calendar("personal-team").unwrap().selected);
        assert!(rt.state.account("studio").unwrap().enabled);
        assert!(rt.state.calendar("team").unwrap().selected);
        assert!(
            rt.find(&team).is_some() && rt.find("account-personal-enabled").is_some(),
            "both switch families stay reachable together"
        );
    }

    #[test]
    fn calendar_options_stay_hidden_until_the_row_is_disclosed() {
        let state = two_clients();
        let options = calendar_key(&state, "studio", "team", "options");
        let mode_0 = calendar_key(&state, "studio", "team", "mode-0");
        let mode_1 = calendar_key(&state, "studio", "team", "mode-1");
        let lead_0 = calendar_key(&state, "studio", "team", "lead-0");
        let all_day = calendar_key(&state, "studio", "team", "all-day");
        let kind = calendar_key(&state, "studio", "team", "type-Default");
        let rsvp = calendar_key(&state, "studio", "team", "rsvp-Accepted");
        let busy = calendar_key(&state, "studio", "team", "busy-Busy");
        let mut rt = pane(state);
        rt.frame(0.0);
        assert!(
            rt.find(&mode_0).is_none(),
            "the reference row is a name and a switch only"
        );
        assert!(rt.find(&all_day).is_none());
        assert!(rt.find("alias-field").is_none());

        press(&mut rt, &options);

        let mut disclosed = vec![
            mode_0.clone(),
            mode_1.clone(),
            lead_0.clone(),
            all_day.clone(),
            kind.clone(),
            rsvp.clone(),
            busy.clone(),
        ];
        disclosed.extend([
            "alias-field".to_string(),
            "save-alias".to_string(),
            "clear-alias".to_string(),
        ]);
        for key in &disclosed {
            assert!(
                rt.find(key).is_some(),
                "{key} belongs to the disclosed calendar options"
            );
        }

        press(&mut rt, &mode_1);
        assert_eq!(
            rt.state.calendar("team").unwrap().display_mode(),
            crate::state::DisplayMode::AgendaOnly
        );
        assert!(
            rt.find(&mode_1).is_some(),
            "a choice inside the disclosure keeps it open"
        );

        press(&mut rt, &options);
        assert!(rt.find(&mode_0).is_none());
        assert_eq!(
            rt.state.calendar("team").unwrap().display_mode(),
            crate::state::DisplayMode::AgendaOnly,
            "closing the disclosure changes no option"
        );
    }

    #[test]
    fn calendar_options_show_every_filter_and_lead_control() {
        let state = two_clients();
        let options = calendar_key(&state, "studio", "team", "options");
        let lead_4 = calendar_key(&state, "studio", "team", "lead-4");
        let all_day = calendar_key(&state, "studio", "team", "all-day");
        let kind = calendar_key(&state, "studio", "team", "type-Default");
        let rsvp = calendar_key(&state, "studio", "team", "rsvp-Tentative");
        let busy = calendar_key(&state, "studio", "team", "busy-Free");
        let mut rt = pane(state);
        rt.frame(0.0);
        press(&mut rt, &options);

        press(&mut rt, &lead_4);
        assert_eq!(rt.state.calendar("team").unwrap().lead_override, Some(900));

        press(&mut rt, &all_day);
        assert!(rt.state.calendar("team").unwrap().options.include_all_day);

        press(&mut rt, &kind);
        assert!(
            !rt.state
                .calendar("team")
                .unwrap()
                .options
                .includes_type(crate::state::EventType::Default)
        );

        press(&mut rt, &rsvp);
        assert!(
            !rt.state
                .calendar("team")
                .unwrap()
                .options
                .includes_rsvp(crate::state::Rsvp::Tentative)
        );

        press(&mut rt, &busy);
        assert!(
            rt.state
                .calendar("team")
                .unwrap()
                .options
                .includes_busy(crate::state::Busy::Free)
        );

        rt.update(|s, _| {
            s.edit.calendar_alias = rune::TextEdit::new("Focus".to_string());
        });
        rt.frame(0.0);
        press(&mut rt, "save-alias");
        assert_eq!(
            rt.state
                .calendar_display_name(rt.state.calendar("team").unwrap()),
            "Focus"
        );
        assert!(
            rt.find(&options).is_some(),
            "the row stays listed under its new name"
        );
    }

    #[test]
    fn the_account_row_discloses_its_switch_its_name_editor_and_its_actions() {
        let mut rt = pane(two_clients());
        rt.frame(0.0);
        for key in [
            "account-studio-enabled",
            "nickname-field",
            "save-nickname",
            "reconnect-account-studio",
            "remove-account-studio",
        ] {
            assert!(rt.find(key).is_none(), "{key} waits behind the disclosure");
        }

        press(&mut rt, "account-studio-options");
        for key in [
            "account-studio-enabled",
            "nickname-field",
            "save-nickname",
            "clear-nickname",
            "reconnect-account-studio",
            "remove-account-studio",
        ] {
            assert!(rt.find(key).is_some(), "{key} is reachable when open");
        }

        rt.update(|s, _| {
            s.edit.account_nickname = rune::TextEdit::new("Studio HQ".to_string());
        });
        rt.frame(0.0);
        press(&mut rt, "save-nickname");
        assert_eq!(
            rt.state.account_name("studio"),
            "Studio HQ",
            "the disclosed name editor saves"
        );
    }

    #[test]
    fn closing_a_disclosure_keeps_what_it_holds() {
        let mut state = two_clients();
        let scope = alias_scope(&state, "studio", "team");
        state
            .settings
            .account_nicknames
            .push(("studio".to_string(), "Studio HQ".to_string()));
        state
            .settings
            .calendar_aliases
            .push((scope.clone(), "Fokus".to_string()));
        let options = calendar_key(&state, "studio", "team", "options");
        let mode_2 = calendar_key(&state, "studio", "team", "mode-2");
        let mut rt = pane(state);
        rt.frame(0.0);

        press(&mut rt, "account-studio-options");
        press(&mut rt, "account-studio-options");
        assert_eq!(
            rt.state.account_name("studio"),
            "Studio HQ",
            "collapsing the account options never clears the saved name"
        );

        press(&mut rt, &options);
        assert_eq!(
            text_of(&rt, "alias-field").as_deref(),
            Some("Fokus"),
            "opening the options seeds the saved display name"
        );
        press(&mut rt, &mode_2);
        press(&mut rt, &options);
        assert_eq!(
            rt.state
                .calendar_display_name(rt.state.calendar("team").unwrap()),
            "Fokus",
            "collapsing the calendar options never clears the saved name"
        );
        assert_eq!(
            rt.state.calendar("team").unwrap().display_mode(),
            crate::state::DisplayMode::Off,
            "the choices made inside the options survive the collapse"
        );
    }

    #[test]
    fn the_account_disclosure_seeds_the_saved_name() {
        let mut state = two_clients();
        state
            .settings
            .account_nicknames
            .push(("studio".to_string(), "Studio HQ".to_string()));
        let mut rt = pane(state);
        rt.frame(0.0);
        press(&mut rt, "account-studio-options");
        assert_eq!(
            text_of(&rt, "nickname-field").as_deref(),
            Some("Studio HQ"),
            "reopening the editor must not show an empty field"
        );
    }

    /// Two accounts in two different clients both report a calendar with the raw id `primary`.
    fn shared_calendar_id() -> State {
        let mut state = State::default();
        state.settings.has_client_configuration = true;
        state
            .accounts
            .push(account("work", "Work", "work@example.com"));
        state
            .accounts
            .push(account("personal", "Personal", "personal@example.com"));
        state
            .calendars
            .push(calendar("primary", "work", "Team", None));
        state
            .calendars
            .push(calendar("primary", "personal", "Team", None));
        state.seed_google_clients_for_test(
            &[CLIENT_A, CLIENT_B],
            &[("work", CLIENT_A), ("personal", CLIENT_B)],
        );
        state
    }

    #[test]
    fn a_shared_calendar_id_gets_one_disclosure_and_one_switch_per_account() {
        let state = shared_calendar_id();
        let work_switch = calendar_key(&state, "work", "primary", "enabled");
        let personal_switch = calendar_key(&state, "personal", "primary", "enabled");
        let work_options = calendar_key(&state, "work", "primary", "options");
        let personal_options = calendar_key(&state, "personal", "primary", "options");
        let work_off = calendar_key(&state, "work", "primary", "mode-2");
        let personal_agenda = calendar_key(&state, "personal", "primary", "mode-1");
        let mut rt = pane(state);
        rt.frame(0.0);

        for key in [
            &work_switch,
            &personal_switch,
            &work_options,
            &personal_options,
        ] {
            assert!(rt.find(key).is_some(), "{key} identifies its own account");
        }
        assert_ne!(
            work_switch, personal_switch,
            "a duplicate raw id needs one key per account"
        );
        assert_ne!(work_options, personal_options);
        assert_eq!(
            label_of(&rt, &work_switch).as_deref(),
            Some("Team · work@example.com")
        );
        assert_eq!(
            label_of(&rt, &personal_switch).as_deref(),
            Some("Team · personal@example.com"),
            "the same calendar name stays distinct through its address"
        );

        press(&mut rt, &work_switch);
        assert!(
            !rt.state.calendars[0].selected,
            "the work switch turns the work calendar off"
        );
        assert!(
            rt.state.calendars[1].selected,
            "the work switch never reaches the personal copy"
        );

        press_settled(&mut rt, &work_options);
        press_settled(&mut rt, &work_off);
        press_settled(&mut rt, &personal_options);
        press_settled(&mut rt, &personal_agenda);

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
        assert_eq!(work.display_mode(), crate::state::DisplayMode::Off);
        assert_eq!(
            personal.display_mode(),
            crate::state::DisplayMode::AgendaOnly
        );
    }

    /// Two calendars in one account share a display name. Each needs its own
    /// spoken name and a stable switch target.
    #[test]
    fn duplicate_display_names_inside_one_account_keep_their_own_switches() {
        let mut state = State::default();
        state.settings.has_client_configuration = true;
        state
            .accounts
            .push(account("studio", "Studio", "studio@example.com"));
        state
            .calendars
            .push(calendar("team-a", "studio", "Team", None));
        state
            .calendars
            .push(calendar("team-b", "studio", "Team", None));
        state.seed_google_clients_for_test(&[CLIENT_A], &[("studio", CLIENT_A)]);
        let first = calendar_key(&state, "studio", "team-a", "enabled");
        let second = calendar_key(&state, "studio", "team-b", "enabled");
        let mut rt = pane(state);
        rt.frame(0.0);

        assert_ne!(first, second, "the raw ids still separate the two rows");
        assert_ne!(label_of(&rt, &first), label_of(&rt, &second));
        for key in [&first, &second] {
            assert!(rt.find(key).is_some(), "{key} is laid out");
            assert!(
                label_of(&rt, key).is_some_and(|label| !label.trim().is_empty()),
                "{key} is announced"
            );
        }

        press(&mut rt, &first);
        assert!(!rt.state.calendar("team-a").unwrap().selected);
        assert!(
            rt.state.calendar("team-b").unwrap().selected,
            "the first switch changes only the first calendar"
        );

        press(&mut rt, &second);
        assert!(!rt.state.calendar("team-b").unwrap().selected);
        assert!(!rt.state.calendar("team-a").unwrap().selected);
    }

    /// A pane with no client and no account says what to do, and offers the manual entry.
    #[test]
    fn account_diagnosis_keeps_the_last_success_and_only_the_failing_accounts_solution() {
        let mut state = two_clients();
        let now = state.now.timestamp();
        state
            .diagnostics
            .record("studio", Some(now - 90), None, 0, None);
        state
            .diagnostics
            .record("personal", Some(now - 40), None, 0, None);
        state.diagnostics.record(
            "studio",
            None,
            Some(shield_engine::sync::Failure::Reconnect),
            1,
            None,
        );
        let expected = crate::diagnostics::account_lines(&state, "studio");
        assert_eq!(expected.len(), 3);
        let mut rt = pane(state);
        rt.frame(0.);
        for (i, line) in expected.iter().enumerate() {
            let key = format!("account-studio-diagnosis-{i}");
            assert_eq!(text_of(&rt, &key).as_ref(), Some(line));
            let [x, _, w, _] = rect(&rt, &key);
            assert!(x >= 0. && x + w <= PANE.0 + 0.5);
        }
        assert!(
            text_of(&rt, "account-personal-diagnosis-0")
                .unwrap()
                .contains("Zuletzt erfolgreich")
        );
        assert!(rt.find("account-personal-diagnosis-1").is_none());
        rt.update(|s, _| {
            s.diagnostics.record("studio", Some(now), None, 0, None);
        });
        rt.frame(0.);
        rt.frame(0.5);
        assert!(text_of(&rt, "account-studio-diagnosis-1").is_none());
        assert!(text_of(&rt, "account-studio-diagnosis-2").is_none());
        assert!(rt.state.effects.is_empty());
    }

    #[test]
    fn first_run_explains_per_client_keychain_and_once_only_json_renewal() {
        let mut rt = pane(State::default());
        rt.frame(0.);
        let joined = texts(&rt).join("\n");
        for phrase in [
            "Desktop-App",
            "Schlüsselbund",
            "pro Client",
            "einmal",
            "JSON erneuern",
        ] {
            assert!(joined.contains(phrase), "missing {phrase:?} in {joined:?}");
        }
        for element in rt.elements() {
            let Some(text) = element.text else { continue };
            assert!(!text.contains("dieser Sitzung") && !text.contains("nie gespeichert"));
            if text.contains("Schlüsselbund") {
                assert!(
                    inside(element.rect, PANE),
                    "the explanation is clipped: {text:?} at {:?}",
                    element.rect
                );
            }
        }
    }

    #[test]
    fn an_empty_pane_says_what_to_do_first() {
        let mut rt = pane(State::default());
        rt.frame(0.0);

        assert!(rt.find("no-accounts").is_some(), "an empty pane says so");
        assert!(
            rt.elements()
                .into_iter()
                .all(|element| element.key.as_deref().is_none_or(|key| !is_group_key(key))),
            "no client group is invented"
        );
        assert!(rt.find("google-client-field").is_none());
        press(&mut rt, "developer-toggle");
        assert!(
            rt.find("google-client-field").is_some() && rt.find("save-client-id").is_some(),
            "the manual entry is reachable on the first run"
        );
        assert!(
            !rt.elements()
                .iter()
                .any(|element| matches!(element.role, "dialog" | "alertdialog")),
            "the pane never opens an overlay"
        );
    }

    #[test]
    fn session_import_feedback_is_inline_above_the_first_client() {
        let message = "Client ID imported. Choose the file again after a restart.";
        let mut state = two_clients();
        state.warnings.oauth_import = Some(message.to_string());
        let a_group = group_key(&state, CLIENT_A);
        let mut rt = pane(state);
        rt.frame(0.0);

        let banner = rect(&rt, "oauth-import-status");
        assert!(inside(banner, PANE), "the feedback needs no scrolling");
        assert_eq!(
            text_of(&rt, "oauth-import-message").as_deref(),
            Some(message)
        );
        assert!(
            !rt.elements()
                .iter()
                .any(|element| matches!(element.role, "dialog" | "alertdialog")),
            "the feedback is inline, never an overlay"
        );
        assert!(
            banner[1] + banner[3] <= rect(&rt, &a_group)[1] + 0.5,
            "the result reads above the rows it describes"
        );
    }

    #[test]
    fn the_content_never_escapes_the_pane_horizontally() {
        let mut rt = pane(two_clients());
        rt.frame(0.0);
        for element in rt.elements() {
            if element.rect[2] <= 0.0 || element.rect[3] <= 0.0 {
                continue;
            }
            assert!(
                element.rect[0] >= -0.5 && element.rect[0] + element.rect[2] <= PANE.0 + 0.5,
                "{:?} escapes the {}pt pane: {:?}",
                element.key,
                PANE.0,
                element.rect
            );
        }
    }

    #[test]
    fn the_calendar_switch_is_the_thirty_two_by_twenty_orbit_switch() {
        let state = two_clients();
        let team = calendar_key(&state, "studio", "team", "enabled");
        let mut rt = pane(state);
        rt.frame(0.0);
        let [_, _, w, h] = rect(&rt, &team);
        assert_eq!((w, h), (32.0, 20.0), "the Orbit switch is 32 × 20");
    }

    #[test]
    fn a_long_account_name_stays_inside_the_pane() {
        let mut state = two_clients();
        state.accounts[0].display_name =
            "A very long synthetic account display name that fills the whole identity row".into();
        let team = calendar_key(&state, "studio", "team", "enabled");
        let mut rt = pane(state);
        rt.frame(0.0);
        for key in ["account-studio-name", &team, "account-studio-options"] {
            assert!(inside(rect(&rt, key), PANE), "{key} is clipped by the pane");
        }
    }

    /// A fresh account before its address is known still identifies itself: the account's safe
    /// display identity (never the opaque provider key) and the standalone status.
    #[test]
    fn an_account_without_an_email_shows_the_safe_identity_and_its_status() {
        let mut state = two_clients();
        state.accounts[0].email = String::new();
        let identity = state.accounts[0].display_identity();
        assert!(
            !identity.trim().is_empty(),
            "an account with no address still has an identity"
        );
        assert!(
            !identity.contains('@'),
            "no address is invented: {identity:?}"
        );
        assert_ne!(
            identity, state.accounts[0].id,
            "the raw provider key is never the identity"
        );
        let raw_id = state.accounts[0].id.clone();
        let mut rt = pane(state);
        rt.frame(0.0);
        assert_eq!(
            text_of(&rt, "account-studio-name").as_deref(),
            Some("Studio")
        );
        assert_eq!(
            text_of(&rt, "account-studio-email").as_deref(),
            Some(identity.as_str()),
            "the identity element shows the account's safe fallback"
        );
        assert!(
            !identity.contains(&raw_id),
            "the opaque provider key stays out of the rendered identity: {identity:?}"
        );
        assert_eq!(
            text_of(&rt, "account-studio-status").as_deref(),
            Some("Aktiv"),
            "the status stands beside the fallback identity"
        );
        assert_eq!(
            label_of(&rt, "account-studio-options").as_deref(),
            Some(format!("Studio · {identity}, Kontooptionen").as_str()),
            "the disclosure announces the same safe identity"
        );
    }

    /// A provider key that is not an address never reaches the screen: the identity falls back
    /// to the account's name plus a short digest, and the calendar switch announces that.
    #[test]
    fn an_opaque_provider_id_never_reaches_the_rendered_identity() {
        const RAW: &str = "acct-9c1d2e3f4a5b";
        let mut state = State::default();
        state.settings.has_client_configuration = true;
        state.accounts.push(account(RAW, "Arbeit", ""));
        state.calendars.push(calendar("team", RAW, "Team", None));
        state.seed_google_clients_for_test(&[CLIENT_A], &[(RAW, CLIENT_A)]);
        let identity = state.accounts[0].display_identity();
        assert!(
            !identity.contains(RAW),
            "the provider key stays out: {identity:?}"
        );
        assert!(!identity.contains('@'), "no address is invented");
        assert!(identity.starts_with("Arbeit · "), "{identity:?}");
        let switch = calendar_key(&state, RAW, "team", "enabled");
        let mut rt = pane(state);
        rt.frame(0.0);

        assert_eq!(
            text_of(&rt, "account-acct-9c1d2e3f4a5b-name").as_deref(),
            Some("Arbeit")
        );
        assert_eq!(
            text_of(&rt, "account-acct-9c1d2e3f4a5b-email").as_deref(),
            Some(identity.as_str()),
            "the safe identity replaces the missing address"
        );
        assert_eq!(
            text_of(&rt, "account-acct-9c1d2e3f4a5b-status").as_deref(),
            Some("Aktiv")
        );
        let label = label_of(&rt, &switch).expect("the calendar switch is announced");
        assert!(label.starts_with("Team · Arbeit · "), "{label:?}");
        assert!(
            !label.contains(RAW),
            "the switch never announces the provider key: {label:?}"
        );
    }

    #[test]
    fn the_pane_is_laid_out_once_per_frame_without_duplicate_control_keys() {
        let state = two_clients();
        let options = calendar_key(&state, "studio", "team", "options");
        let mut rt = pane(state);
        rt.frame(0.0);
        press(&mut rt, "account-studio-options");
        press(&mut rt, &options);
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
    }
}
