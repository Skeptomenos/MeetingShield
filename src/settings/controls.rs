//! Settings primitives in the Orbit language: flat hairline groups, section headings,
//! buttons, switches, native selectors and filter chips.
//!
//! Colours come from [`Tok`], so the palette stays in [`crate::ui::theme`]. Each control is
//! labelled for the accessibility tree and dispatches one [`Action`].

use rune::tok::{motion, radius, space, type_};
use rune::{Color, El, ScrollSpec, col, el, row, text};

use crate::state::{Action, State};
use crate::ui;
pub(crate) use crate::ui::{ButtonKind, Tok};

/// One panel of rows that belong together. Its rows name themselves, so it needs no heading.
pub(crate) fn group(t: Tok, key: &str, rows: impl IntoIterator<Item = El>) -> El {
    panel(t, card(t, key, rows).px(space::S3))
}

/// The one raised surface settings content sits on.
pub(crate) fn panel(t: Tok, body: El) -> El {
    body.py(space::S1)
        .fill(t.panel)
        .border(1.0, t.border)
        .radius(10.0)
}

/// A flat group of rows, separated by hairlines as in the Orbit settings list.
pub(crate) fn card(t: Tok, key: &str, rows: impl IntoIterator<Item = El>) -> El {
    let mut body: Vec<El> = Vec::new();
    for (index, item) in rows.into_iter().enumerate() {
        if index > 0 {
            body.push(divider(t, index));
        }
        body.push(item);
    }
    col().key(key).w_full().gap(0.0).children(body)
}

pub(crate) fn divider(t: Tok, index: usize) -> El {
    el().key(format!("sep-{index}"))
        .w_full()
        .h(1.0)
        .fill(t.separator)
        .a11y_hidden()
}

/// A row: a label on the left, its control on the right.
pub(crate) fn row_with(t: Tok, key: &str, title: &str, control: El) -> El {
    row()
        .key(key)
        .w_full()
        .min_h(40.)
        .gap(12.)
        .items_center()
        .child(
            text(title)
                .font(rune::TextStyle::new(14., 400.))
                .color(t.text)
                .min_w(0.)
                .grow(1.)
                .wrap(),
        )
        .child(control)
}

const CHEVRONS: rune::Icon = rune::Icon {
    name: "settings-chevrons",
    view: 16.,
    body: r#"<path d="M5 6l3-3 3 3M5 10l3 3 3-3" stroke="currentColor" fill="none" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Keep the action list with the menu that opened it, including duplicate display names.
pub(crate) fn picker(
    t: Tok,
    key: &str,
    label: &str,
    value: &str,
    options: Vec<(String, Action)>,
) -> El {
    let anchor = key.to_owned();
    let selected = options
        .iter()
        .position(|(name, _)| name == value)
        .map(|i| i.to_string());
    let field = row()
        .key(key)
        .role("combobox")
        .label(label)
        .a11y_value(value)
        .focusable(true)
        .disabled(options.is_empty())
        .size(168., 32.)
        .items_center()
        .px(11.)
        .gap(6.)
        .radius(8.)
        .fill(t.panel)
        .border(1., t.border)
        .hover(t.track)
        .child(
            text(value)
                .font(rune::TextStyle::new(14., 450.))
                .color(t.text)
                .min_w(0.)
                .grow(1.)
                .truncate()
                .a11y_hidden(),
        )
        .child(rune::icon(&CHEVRONS, 16.).color(t.text).a11y_hidden())
        .on_press(move |state: &mut State, tx: &mut rune::Tx| {
            let pane = state.pane;
            let surface = state.surface;
            let mut menu = rune::PopupMenu::new();
            for (index, (name, _)) in options.iter().enumerate() {
                let id = index.to_string();
                menu = menu.item(
                    rune::PopupItem::new(id.clone(), name.clone())
                        .checked(selected.as_ref() == Some(&id)),
                );
            }
            if let Some(id) = &selected {
                menu = menu.selected(id.clone());
            }
            let choices = options.clone();
            tx.popup_menu(
                menu,
                anchor.clone(),
                move |s: &mut State, pick: Option<&str>, _: &mut rune::Tx| {
                    if s.pane != pane || s.surface != surface {
                        return;
                    }
                    if let Some((_, action)) = pick
                        .and_then(|id| id.parse::<usize>().ok())
                        .and_then(|i| choices.get(i))
                    {
                        // Native menus can answer after a profile inventory refresh.
                        if let Action::SetBrowserProfile(id) = action {
                            let chrome = crate::state::BrowserKind::Chrome;
                            if s.settings.browser.browser != chrome
                                || id.as_ref().is_some_and(|id| {
                                    !s.settings.profiles.iter().any(|profile| {
                                        profile.browser == chrome && &profile.id == id
                                    })
                                })
                            {
                                return;
                            }
                        }
                        s.dispatch(action.clone());
                    }
                },
            );
        });
    row_with(t, &format!("{key}-row"), label, field)
}

/// The shared button, with a guard wrapper for actions that need a runtime check.
pub(crate) fn button<M>(
    t: Tok,
    key: &str,
    label: &str,
    on_press: impl rune::IntoPressHandler<M>,
    kind: ButtonKind,
) -> El {
    let (fill, ink) = match kind {
        ButtonKind::Primary => (t.accent, t.on_accent),
        ButtonKind::Neutral => (t.track, t.text),
        ButtonKind::Destructive => (t.track, t.danger),
        ButtonKind::Quiet => (Color::TRANSPARENT, t.accent),
    };
    el().key(key)
        .role("button")
        .label(label)
        .h(30.0)
        .px(if kind == ButtonKind::Quiet {
            0.
        } else {
            space::S3
        })
        .center()
        .radius(radius::LG)
        .fill(fill)
        .border(1.0, Color::TRANSPARENT)
        // A quiet button is only its text, so the text answers the pointer, not a box around it.
        .hover(if kind == ButtonKind::Quiet {
            Color::TRANSPARENT
        } else {
            t.control_off
        })
        .hover_brightness(if kind == ButtonKind::Quiet { 0.7 } else { 1.0 })
        .motion(motion::SNAPPY)
        .focusable(true)
        .on_press(on_press)
        .child(
            text(label)
                .key("label")
                .font(rune::TextStyle::new(14., 450.))
                .color(ink)
                .a11y_hidden(),
        )
}

/// A switch row. The whole row is the switch.
pub(crate) fn switch_row(
    t: Tok,
    key: &str,
    title: &str,
    on: bool,
    next: impl Fn(bool) -> Action + 'static,
) -> El {
    row()
        .key(key)
        .role("switch")
        .label(title)
        .checked(on)
        .focusable(true)
        .w_full()
        .min_h(40.0)
        .py(space::S1)
        .center_y()
        .justify_between()
        .radius(radius::MD)
        .on_press(move |s: &mut State| {
            s.dispatch(next(!on));
        })
        .child(
            text(title)
                .key("title")
                .font(rune::TextStyle::new(14., 400.))
                .color(t.text)
                .grow(1.0)
                .min_w(0.)
                .wrap(),
        )
        .child(switch_visual(t, on).a11y_hidden())
}

/// The switch track and knob, without interaction of its own.
pub(crate) fn switch_visual(t: Tok, on: bool) -> El {
    let (w, h, k) = (32.0, 20.0, 16.0);
    let inset = (h - k) / 2.0;
    el().key("switch")
        .size(w, h)
        .radius(h / 2.0)
        .fill(if on { t.accent } else { t.control_off })
        .motion(motion::SNAPPY)
        .child(
            el().key("knob")
                .size(k, k)
                .absolute(if on { w - k - inset } else { inset }, inset)
                .radius(k / 2.0)
                .fill(if on { t.on_accent } else { Color::WHITE })
                .shadow(1.0, 3.0, Color::BLACK.alpha(0.28)),
        )
}

/// A segmented control. `selected` is the index into `options`.
///
/// The strip is the Orbit pill: a translucent track with a raised selected segment.
pub(crate) fn segmented(
    t: Tok,
    key: &str,
    label: &str,
    options: Vec<(&'static str, Action)>,
    selected: usize,
    width: f32,
) -> El {
    let mut strip = row()
        .key(key)
        .role("radiogroup")
        .label(label)
        .w_full()
        .max_w_full()
        .min_w(0.0)
        .gap(3.0)
        .padding(3.0)
        .radius(radius::LG)
        .fill(t.track);
    for (index, (name, action)) in options.into_iter().enumerate() {
        let chosen = index == selected;
        strip = strip.child(
            el().key(format!("{key}-{index}"))
                .role("radio")
                .label(name)
                .checked(chosen)
                .focusable(true)
                .h(28.0)
                .px(space::S2)
                .radius(radius::MD)
                .center()
                .grow(1.0)
                .min_w(0.0)
                .shrink()
                .fill(if chosen {
                    t.control_off
                } else {
                    Color::TRANSPARENT
                })
                .motion(motion::SNAPPY)
                .on_press(move |s: &mut State| {
                    s.dispatch(action.clone());
                })
                .child(
                    text(name)
                        .font(if chosen {
                            rune::TextStyle::new(12.0, 600.0)
                        } else {
                            type_::LABEL
                        })
                        .color(if chosen { t.text } else { t.text2 })
                        .truncate(),
                ),
        );
    }
    el().key(format!("{key}-frame"))
        .w(width)
        .max_w(width)
        .shrink()
        .child(strip)
}

/// A labelled segmented choice on its own full-width line.
///
/// A segmented strip is `w_full()` inside the shared kit. Placing it as the trailing control
/// of a row lets the row's label push it past the window edge; a full-width block cannot
/// overflow, and it still reads as one setting.
pub(crate) fn segmented_block(
    t: Tok,
    key: &str,
    title: &str,
    options: Vec<(&'static str, Action)>,
    selected: usize,
    width: f32,
) -> El {
    col()
        .key(key)
        .w_full()
        .px(space::S2)
        .py(6.0)
        .gap(space::S1)
        .child(text(title).font(type_::LABEL).color(t.text2))
        .child(segmented(t, key, title, options, selected, width))
}

/// A checkbox row.
pub(crate) fn check_row(
    t: Tok,
    key: &str,
    title: &str,
    on: bool,
    next: impl Fn(bool) -> Action + 'static,
) -> El {
    row()
        .key(key)
        .role("checkbox")
        .label(title)
        .checked(on)
        .focusable(true)
        .w_full()
        .min_h(34.0)
        .px(space::S2)
        .center_y()
        .gap(space::S2)
        .radius(radius::MD)
        .on_press(move |s: &mut State| {
            s.dispatch(next(!on));
        })
        .child(
            el().key("box")
                .size(16.0, 16.0)
                .radius(4.0)
                .fill(if on { t.accent } else { Color::TRANSPARENT })
                .border(1.0, if on { t.accent } else { t.border })
                .center()
                .child(
                    text(if on { "✓" } else { "" })
                        .key("mark")
                        .font(type_::LABEL)
                        .color(if on { t.on_accent } else { Color::TRANSPARENT })
                        .a11y_hidden(),
                ),
        )
        .child(
            text(title)
                .key("title")
                .font(type_::BODY)
                .color(t.text)
                .a11y_hidden(),
        )
}

/// A compact checkbox chip, for filter lists.
pub(crate) fn chip_toggle(t: Tok, key: &str, label: String, on: bool, action: Action) -> El {
    let shown = label.clone();
    el().key(key)
        .role("checkbox")
        .label(label)
        .checked(on)
        .focusable(true)
        .h(28.0)
        .px(space::S3)
        .center_y()
        .radius(radius::MD)
        .fill(if on { t.accent.alpha(0.16) } else { t.track })
        .border(
            1.0,
            if on {
                t.accent.alpha(0.38)
            } else {
                Color::TRANSPARENT
            },
        )
        .motion(motion::SNAPPY)
        .on_press(move |s: &mut State| {
            s.dispatch(action.clone());
        })
        .child(
            text(shown)
                .key("label")
                .font(type_::LABEL)
                .color(if on { t.text } else { t.text2 })
                .a11y_hidden(),
        )
}

/// A row of chips; callers keep each group on one line.
pub(crate) fn chip_row(key: &str, chips: impl IntoIterator<Item = El>) -> El {
    row().key(key).gap(space::S2).flex_wrap().children(chips)
}

/// A scrolling page body for one pane. The card supplies the side and bottom padding.
pub(crate) fn scroll_page(children: impl IntoIterator<Item = El>) -> El {
    col()
        .key("settings-scroll")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .w_full()
        .pb(space::S2)
        .gap(space::S3)
        .child(
            col()
                .key("pane-body")
                .w_full()
                .max_w(660.0)
                .gap(space::S3)
                .children(children),
        )
}

/// Secondary caption text.
pub(crate) fn caption(t: Tok, key: &str, value: &str) -> El {
    ui::caption(&t, value).key(key)
}
