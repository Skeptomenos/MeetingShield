//! The menu bar item: its text, its menu, and what each entry does.
//!
//! Ownership: the Host worker. [`meeting_shield::native::tray`] owns the native status item; this
//! module decides the label and routes an event to the app. The mapping from event to intent is
//! pure and tested; only [`install`] and [`route`] touch the host.
//!
//! The menu bar is the app's front door, so it stays truthful: the countdown is the part that
//! always fits, and the meeting title is dropped when the person asked to hide titles.

use std::cell::{Cell, RefCell};

use chrono::{DateTime, Datelike, Local, LocalResult, NaiveTime, TimeZone};
use meeting_shield::native::login;
use meeting_shield::native::tray::{self, MenuBarLabel, TrayEvent};
use meeting_shield::state::{State, Surface};
use rune::{AppHandle, Tray, TrayItem, TraySpec};

thread_local! {
    /// The live status item.
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
    /// The text it is showing, so a resting app does not repaint the menu bar every turn.
    static LABEL: RefCell<String> = const { RefCell::new(String::new()) };
    /// The day whose date icon the status item shows, so it is set once per day, not per turn.
    static ICON: Cell<IconCache> = const { Cell::new(IconCache { day: None }) };
}

/// Which day's date is on screen, so the same day costs no status-item update.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct IconCache {
    /// The day whose icon is installed; `None` until the status item exists.
    day: Option<u32>,
}

impl IconCache {
    fn needs(&self, day: u32) -> bool {
        self.day != Some(day)
    }

    fn record(&mut self, day: u32) {
        self.day = Some(day);
    }
}

/// Applies `day`'s icon unless that day is already on screen, and records a success.
///
/// Returns true only when `apply` ran and succeeded. A failure leaves the cache stale, so the
/// next turn retries instead of leaving yesterday's date up for good.
fn refresh(cache: &mut IconCache, day: u32, apply: impl FnOnce(u32) -> bool) -> bool {
    if !cache.needs(day) {
        return false;
    }
    if !apply(day) {
        return false;
    }
    cache.record(day);
    true
}

/// One user intent the menu bar can express.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    /// Open the agenda window.
    ShowAgenda,
    /// Open the settings window.
    ShowSettings,
    /// Turn launch at login on or off.
    ToggleLoginItem,
    /// Relaunch the app.
    Restart,
    /// Quit the app.
    Quit,
}

/// The label for a state: the next meeting's countdown, with its title when titles are shown.
pub fn label(state: &State) -> MenuBarLabel {
    let Some(event) = state.next_event() else {
        return MenuBarLabel::idle();
    };
    let countdown = tray_countdown(event.start - state.now);
    if state.settings.show_event_titles {
        MenuBarLabel::with_title(countdown, &event.title)
    } else {
        MenuBarLabel::countdown(countdown)
    }
}

fn tray_countdown(remaining: chrono::Duration) -> String {
    if remaining <= chrono::Duration::zero() {
        return "Jetzt".into();
    }
    let minutes = remaining.num_minutes();
    let hours = minutes / 60;
    if remaining <= chrono::Duration::hours(2) {
        return match (hours, minutes % 60) {
            (0, 0) => "<1 Min.".into(),
            (0, m) => format!("{m} Min."),
            (h, 0) => format!("{h} Std."),
            (h, m) => format!("{h} Std. {m} Min."),
        };
    }

    let half = hours == 2 && minutes >= 150;
    let floor = if half { 150 } else { hours * 60 };
    let prefix = if remaining > chrono::Duration::minutes(floor) {
        "über "
    } else {
        ""
    };
    let fraction = if half { "½" } else { "" };
    format!("{prefix}{hours}{fraction} Std.")
}

/// The intent behind a tray event, if the app acts on it.
pub fn intent(event: &TrayEvent) -> Option<Intent> {
    match event {
        TrayEvent::Activate { .. } => Some(Intent::ShowAgenda),
        TrayEvent::Menu(id) => match id.as_str() {
            tray::MENU_OPEN => Some(Intent::ShowAgenda),
            tray::MENU_SETTINGS => Some(Intent::ShowSettings),
            tray::MENU_LOGIN_ITEM => Some(Intent::ToggleLoginItem),
            tray::MENU_RESTART => Some(Intent::Restart),
            tray::MENU_QUIT => Some(Intent::Quit),
            _ => None,
        },
        _ => None,
    }
}

/// Creates the status item. Called once, from `App::on_ready`, on the main thread.
///
/// A tray that cannot be created is reported and never fatal: the app still protects the person
/// through its alerts, and the window can still be opened on the next launch.
pub fn install(app: AppHandle<State>) {
    if TRAY.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let login_item = login::state();
    let day = icon_day(Local::now());
    let router = app.clone();
    let spec = TraySpec::new(tray::TRAY_ID, "", tray::icon_for_day(day))
        .tooltip("Meeting Shield")
        .menu(menu(login_item));
    match Tray::new(spec, move |event| route(&router, &event)) {
        Ok(handle) => {
            TRAY.with(|slot| *slot.borrow_mut() = Some(handle));
            ICON.with(|slot| slot.set(IconCache { day: Some(day) }));
        }
        Err(error) => eprintln!("meeting-shield: no menu bar item: {error}"),
    }
}

fn menu(login_item: login::State) -> Vec<TrayItem> {
    let mut items = tray::menu(login_item);
    for item in &mut items {
        let (TrayItem::Action { id, label, .. } | TrayItem::Check { id, label, .. }) = item else {
            continue;
        };
        *label = match id.as_str() {
            tray::MENU_OPEN => "Agenda öffnen",
            tray::MENU_SETTINGS => "Einstellungen…",
            tray::MENU_LOGIN_ITEM => "Bei Anmeldung öffnen",
            tray::MENU_RESTART => "Meeting Shield neu starten",
            tray::MENU_QUIT => "Meeting Shield beenden",
            _ => continue,
        }
        .into();
    }
    items
}

pub(super) fn anchor() -> Option<[i32; 4]> {
    TRAY.with(|slot| slot.borrow().as_ref().and_then(Tray::rect))
}

/// Keeps the menu bar text in step with the agenda.
pub fn sync_label(state: &State) {
    let label = label(state);
    let text = label.tray_title().to_string();
    let changed = LABEL.with(|slot| {
        let mut slot = slot.borrow_mut();
        if *slot == text {
            false
        } else {
            *slot = text;
            true
        }
    });
    if !changed {
        return;
    }
    TRAY.with(|slot| {
        if let Some(handle) = slot.borrow().as_ref() {
            handle.set_title(label.tray_title());
            handle.set_accessibility_label(format!("Meeting Shield {}", label.tray_title()));
        }
    });
}

/// The date numeral the menu bar icon shows: the local day of the month.
fn icon_day(now: DateTime<Local>) -> u32 {
    now.day()
}

/// Makes the menu bar icon show today's date without touching its label or menu.
///
/// Called at install and on every turn. The local date is the only input, so a resting app
/// updates the status item at the day boundary, not on each frame.
pub fn sync_icon(now: DateTime<Local>) -> bool {
    let day = icon_day(now);
    let mut cache = ICON.with(Cell::get);
    let changed = refresh(&mut cache, day, |day| {
        TRAY.with(|slot| match slot.borrow().as_ref() {
            Some(handle) => match handle.set_icon(tray::icon_for_day(day)) {
                Ok(()) => true,
                Err(error) => {
                    eprintln!("meeting-shield: menu bar icon: {error}");
                    false
                }
            },
            None => false,
        })
    });
    ICON.with(|slot| slot.set(cache));
    changed
}

/// The next local midnight after `now`, when the date icon must change.
///
/// A zone can skip or repeat midnight at a daylight-saving change. Take the first valid instant
/// after the skipped hour, and the earlier of an ambiguous midnight, so the icon never turns over
/// early and the wake stays strictly in the future.
pub(super) fn next_day_boundary<Tz: TimeZone>(now: DateTime<Tz>) -> DateTime<Tz> {
    let Some(tomorrow) = now.date_naive().succ_opt() else {
        return now + chrono::Duration::days(1);
    };
    let midnight = tomorrow.and_time(NaiveTime::MIN);
    let zone = now.timezone();
    match zone.from_local_datetime(&midnight) {
        LocalResult::Single(at) => at,
        LocalResult::Ambiguous(earliest, _) => earliest,
        LocalResult::None => (1..=180)
            .find_map(|minutes| {
                let candidate = midnight + chrono::Duration::minutes(minutes);
                zone.from_local_datetime(&candidate).earliest()
            })
            .unwrap_or_else(|| now + chrono::Duration::days(1)),
    }
}

/// Rune's clock hook: refreshes the date icon when the zone, clock or day boundary moves.
///
/// A time-zone change can move the local date without a frame. The icon updates at once, and the
/// requested poll re-arms the midnight deadline for the new zone.
pub fn clock_changed(_state: &mut State, _kind: rune::ClockChangeKind, tx: &mut rune::Tx) {
    tx.request_poll();
    // Recheck after the system's local zone information has settled.
    tx.wake_after(std::time::Duration::from_secs(2));
}

fn route(app: &AppHandle<State>, event: &TrayEvent) {
    match intent(event) {
        Some(Intent::ShowAgenda) => {
            meeting_shield::production::refresh_permission();
            app.update(|state, _| state.surface = Surface::Agenda);
            super::popover::open(app);
        }
        Some(Intent::ShowSettings) => {
            super::popover::close();
            app.update(|state, _| state.surface = Surface::Settings);
            app.open();
        }
        Some(Intent::ToggleLoginItem) => toggle_login_item(app),
        Some(Intent::Restart) => app.relaunch(),
        Some(Intent::Quit) => app.quit(),
        None => {}
    }
}

fn toggle_login_item(app: &AppHandle<State>) {
    let wanted = !login::state().is_enabled();
    match login::set_enabled(wanted) {
        Ok(state) => {
            let enabled = state.is_enabled();
            app.update(move |app_state, _| app_state.settings.launch_at_login = enabled);
            TRAY.with(|slot| {
                if let Some(handle) = slot.borrow().as_ref() {
                    handle.set_menu(menu(state));
                }
            });
        }
        Err(error) => eprintln!("meeting-shield: launch at login: {error:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, NaiveDate, TimeZone};
    use meeting_shield::demo;

    #[test]
    fn menu_uses_german_chrome() {
        let items = menu(login::State::Disabled);
        assert!(
            matches!(&items[1], tray::TrayItem::Action { label, .. } if label == "Einstellungen…")
        );
    }

    #[test]
    fn tray_countdown_changes_precision_at_two_and_three_hours() {
        let mut state = demo::state();
        state.settings.show_event_titles = false;
        let start = state.next_event().unwrap().start;
        for (seconds, expected) in [
            (-60, "Jetzt"),
            (0, "Jetzt"),
            (1, "<1 Min."),
            (59, "<1 Min."),
            (60, "1 Min."),
            (3599, "59 Min."),
            (3600, "1 Std."),
            (6300, "1 Std. 45 Min."),
            (7199, "1 Std. 59 Min."),
            (7200, "2 Std."),
            (7201, "über 2 Std."),
            (8100, "über 2 Std."),
            (8999, "über 2 Std."),
            (9000, "2½ Std."),
            (9001, "über 2½ Std."),
            (9900, "über 2½ Std."),
            (10799, "über 2½ Std."),
            (10800, "3 Std."),
            (10801, "über 3 Std."),
            (12600, "über 3 Std."),
            (14400, "4 Std."),
            (35104, "über 9 Std."),
        ] {
            state.now = start - chrono::Duration::seconds(seconds);
            assert_eq!(label(&state).tray_title(), expected, "{seconds}s");
        }
        state.now = start - chrono::Duration::milliseconds(9_000_001);
        assert_eq!(label(&state).tray_title(), "über 2½ Std.");
    }

    #[test]
    fn the_next_meeting_is_the_menu_bar_text() {
        let mut state = demo::state();
        state.now = state.next_event().unwrap().start - chrono::Duration::seconds(35104);
        let event = state
            .next_event()
            .expect("the demo has an upcoming meeting");

        let label = label(&state);

        assert_eq!(label.tray_title(), format!("über 9 Std. {}", event.title));
        assert_eq!(label.fallback(), "über 9 Std.");
    }

    #[test]
    fn hiding_titles_leaves_only_the_countdown() {
        let mut state = demo::state();
        state.settings.show_event_titles = false;
        state.now = state.next_event().unwrap().start - chrono::Duration::seconds(9900);

        let label = label(&state);

        assert_eq!(
            label.tray_title(),
            "über 2½ Std.",
            "no meeting title is shown"
        );
    }

    #[test]
    fn an_empty_agenda_is_the_icon_alone() {
        let mut state = demo::state();
        state.events.clear();
        state.refresh();
        assert_eq!(label(&state).tray_title(), "");
    }

    #[test]
    fn a_long_title_is_shortened_before_it_reaches_the_menu_bar() {
        let mut state = demo::state();
        let next = state
            .next_event()
            .map(|event| event.id.clone())
            .expect("the demo has an upcoming meeting");
        // A title edit can change the tie-break order of simultaneous events.
        state.events.retain(|event| event.id == next);
        let event = state
            .events
            .iter_mut()
            .find(|event| event.id == next)
            .expect("the next meeting is in the agenda");
        event.title = "Quarterly privacy and acquisition review with the board".to_string();
        state.refresh();

        let label = label(&state);

        assert!(label.tray_title().contains('…'));
        assert!(!label.tray_title().contains("board"));
    }

    #[test]
    fn the_primary_click_opens_the_agenda() {
        assert_eq!(
            intent(&TrayEvent::Activate { token: None }),
            Some(Intent::ShowAgenda)
        );
    }

    #[test]
    fn every_menu_entry_routes_to_its_intent() {
        for (id, expected) in [
            (tray::MENU_OPEN, Intent::ShowAgenda),
            (tray::MENU_SETTINGS, Intent::ShowSettings),
            (tray::MENU_LOGIN_ITEM, Intent::ToggleLoginItem),
            (tray::MENU_RESTART, Intent::Restart),
            (tray::MENU_QUIT, Intent::Quit),
        ] {
            assert_eq!(intent(&TrayEvent::Menu(id.to_string())), Some(expected));
        }
    }

    #[test]
    fn an_unknown_menu_entry_and_a_host_event_are_ignored() {
        assert_eq!(intent(&TrayEvent::Menu("no-such-item".to_string())), None);
        assert_eq!(intent(&TrayEvent::MenuOpened), None);
        assert_eq!(intent(&TrayEvent::ThemeChanged(true)), None);
    }

    #[test]
    fn every_intent_the_menu_offers_is_reachable() {
        // The menu native publishes and this router must agree; a new entry nobody routes is a
        // dead control in the menu bar.
        let items = tray::menu(login::State::Disabled);
        let routed: Vec<String> = items
            .iter()
            .filter_map(|item| match item {
                tray::TrayItem::Action { id, .. } | tray::TrayItem::Check { id, .. } => {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        for id in routed {
            assert!(
                intent(&TrayEvent::Menu(id.clone())).is_some(),
                "the menu offers {id} with nothing behind it"
            );
        }
    }

    #[test]
    fn the_icon_day_is_the_local_day_of_month() {
        let noon = |day| {
            Local
                .from_local_datetime(
                    &NaiveDate::from_ymd_opt(2026, 3, day)
                        .expect("a valid date")
                        .and_hms_opt(12, 0, 0)
                        .expect("a valid time"),
                )
                .single()
                .expect("noon exists in every local zone")
        };

        assert_eq!(icon_day(noon(29)), 29);
        assert_eq!(icon_day(noon(30)), 30);
    }

    #[test]
    fn the_day_boundary_is_the_following_local_midnight() {
        let zone = FixedOffset::east_opt(3_600).expect("a valid zone");
        let now = zone
            .with_ymd_and_hms(2026, 3, 29, 12, 0, 0)
            .single()
            .expect("a valid local time");

        let next = next_day_boundary(now);

        assert_eq!(
            next,
            zone.with_ymd_and_hms(2026, 3, 30, 0, 0, 0)
                .single()
                .expect("a valid local time")
        );
        assert!(next > now);
    }

    #[test]
    fn the_boundary_after_the_last_second_is_the_next_day() {
        let zone = FixedOffset::east_opt(3_600).expect("a valid zone");
        let now = zone
            .with_ymd_and_hms(2026, 3, 29, 23, 59, 59)
            .single()
            .expect("a valid local time");

        assert_eq!(
            next_day_boundary(now),
            zone.with_ymd_and_hms(2026, 3, 30, 0, 0, 0)
                .single()
                .expect("a valid local time")
        );
    }

    fn apply_recording(cache: &mut IconCache, day: u32, applied: &mut Vec<u32>) -> bool {
        refresh(cache, day, |day| {
            applied.push(day);
            true
        })
    }

    #[test]
    fn the_same_day_is_installed_once_and_never_per_turn() {
        let mut cache = IconCache::default();
        let mut applied = Vec::new();

        assert!(apply_recording(&mut cache, 20, &mut applied));
        assert!(!apply_recording(&mut cache, 20, &mut applied));
        assert_eq!(applied, [20], "the status item is repainted once");
    }

    #[test]
    fn a_zone_change_can_reverse_a_year_boundary_without_advancing_the_clock() {
        let east = FixedOffset::east_opt(3600).unwrap();
        let west = FixedOffset::west_opt(3600).unwrap();
        let jan = east.with_ymd_and_hms(2027, 1, 1, 0, 30, 0).unwrap();
        let dec = jan.with_timezone(&west);
        let mut cache = IconCache::default();
        let mut applied = Vec::new();
        for date in [jan, dec, dec, next_day_boundary(dec)] {
            apply_recording(&mut cache, date.day(), &mut applied);
        }
        assert_eq!(applied, [1, 31, 1]);
    }

    #[test]
    fn midnight_rolls_the_icon_over_exactly_once() {
        let mut cache = IconCache::default();
        let mut applied = Vec::new();

        apply_recording(&mut cache, 20, &mut applied);
        assert!(apply_recording(&mut cache, 21, &mut applied));
        assert!(!apply_recording(&mut cache, 21, &mut applied));

        assert_eq!(applied, [20, 21], "only the date change repaints");
    }

    #[test]
    fn a_failed_icon_change_is_retried_on_the_next_turn() {
        let mut cache = IconCache::default();

        assert!(!refresh(&mut cache, 20, |_| false), "a failure is reported");
        assert!(refresh(&mut cache, 20, |_| true), "the next turn retries");
        assert!(!refresh(&mut cache, 20, |_| true), "then the day is cached");
    }
}
