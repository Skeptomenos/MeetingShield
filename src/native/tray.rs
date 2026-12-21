//! The menu bar item.
//!
//! Meeting Shield is a menu bar app: an `NSStatusItem` shows the next meeting, its menu opens
//! the app, and the window itself is a normal Rune window that the app shows from the tray.
//!
//! Creation must run on the main thread, from `App::on_ready`. Updates may run from any thread.
//! Integration maps [`TrayEvent`] to its own actions: `Activate` shows the window, `Menu(id)`
//! routes by the constants below.

pub use rune::{Tray, TrayError, TrayEvent, TrayIcon, TrayItem, TraySpec};

use super::IDENTITY;
use super::login::State as LoginState;

/// Stable identifier the tray reports to the system.
pub const TRAY_ID: &str = "com.skeptomenos.meetingshield.rune";

/// Menu item identifiers, in the order [`menu`] returns them.
pub const MENU_OPEN: &str = "open";
pub const MENU_SETTINGS: &str = "settings";
pub const MENU_LOGIN_ITEM: &str = "toggle-login-item";
pub const MENU_RESTART: &str = "restart";
pub const MENU_QUIT: &str = "quit";

/// Longest event title the menu bar shows before it is shortened.
pub const MAX_TITLE_CHARACTERS: usize = 24;

/// Widest text the menu bar keeps before falling back to the countdown alone.
pub const MAX_WIDTH: f32 = 220.0;

/// The text the menu bar item shows.
///
/// The countdown is the part that must always fit; the event title is dropped when the menu bar
/// is tight or when privacy mode hides titles. Formatting the countdown belongs to the agenda
/// surface, so this type only shortens and chooses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuBarLabel {
    preferred: String,
    fallback: String,
}

impl MenuBarLabel {
    /// Icon only, with the app name in the tooltip.
    pub fn idle() -> Self {
        Self::default()
    }

    /// The countdown alone.
    pub fn countdown(countdown: impl Into<String>) -> Self {
        let countdown = countdown.into();
        Self {
            preferred: countdown.clone(),
            fallback: countdown,
        }
    }

    /// The countdown and a shortened event title.
    pub fn with_title(countdown: impl Into<String>, title: &str) -> Self {
        let countdown = countdown.into();
        Self {
            preferred: format!("{countdown} {}", compact_title(title)),
            fallback: countdown,
        }
    }

    pub fn preferred(&self) -> &str {
        &self.preferred
    }

    pub fn fallback(&self) -> &str {
        &self.fallback
    }

    /// The title to give the status item: empty while idle so only the icon shows.
    pub fn tray_title(&self) -> &str {
        &self.preferred
    }

    /// The preferred text when it fits, otherwise the countdown.
    pub fn resolved(&self, maximum_width: f32, measure: impl Fn(&str) -> f32) -> &str {
        if measure(&self.preferred) <= maximum_width {
            &self.preferred
        } else {
            &self.fallback
        }
    }
}

/// Shortens a title to [`MAX_TITLE_CHARACTERS`], ending with an ellipsis.
pub fn compact_title(title: &str) -> String {
    if title.chars().count() <= MAX_TITLE_CHARACTERS {
        return title.to_owned();
    }
    let mut shortened: String = title.chars().take(MAX_TITLE_CHARACTERS - 1).collect();
    shortened.push('…');
    shortened
}

/// The context menu behind a secondary click.
pub fn menu(login_item: LoginState) -> Vec<TrayItem> {
    vec![
        TrayItem::Action {
            id: MENU_OPEN.into(),
            label: format!("Open {}", IDENTITY.display_name),
            enabled: true,
        },
        TrayItem::Action {
            id: MENU_SETTINGS.into(),
            label: format!("{}…", IDENTITY.settings_window_title),
            enabled: true,
        },
        TrayItem::Separator,
        TrayItem::Check {
            id: MENU_LOGIN_ITEM.into(),
            label: "Launch at Login".into(),
            enabled: login_item.is_supported(),
            checked: login_item.is_enabled(),
        },
        TrayItem::Separator,
        TrayItem::Action {
            id: MENU_RESTART.into(),
            label: format!("Restart {}", IDENTITY.display_name),
            enabled: true,
        },
        TrayItem::Action {
            id: MENU_QUIT.into(),
            label: format!("Quit {}", IDENTITY.display_name),
            enabled: true,
        },
    ]
}

/// A live menu bar item.
pub struct Handle {
    tray: Tray,
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("tray::Handle").finish_non_exhaustive()
    }
}

/// Creates the menu bar item. Call on the main thread, from `App::on_ready`.
pub fn install(
    label: &MenuBarLabel,
    login_item: LoginState,
    on_event: impl Fn(TrayEvent) + Send + Sync + 'static,
) -> Result<Handle, TrayError> {
    let spec = TraySpec::new(TRAY_ID, label.tray_title(), icon())
        .tooltip(IDENTITY.display_name)
        .menu(menu(login_item));
    Tray::new(spec, on_event).map(|tray| Handle { tray })
}

impl Handle {
    /// Updates the menu bar text.
    pub fn set_label(&self, label: &MenuBarLabel) {
        self.tray.set_title(label.tray_title());
    }

    /// Rebuilds the context menu, for example after the login item changed.
    pub fn set_login_item(&self, login_item: LoginState) {
        self.tray.set_menu(menu(login_item));
    }

    /// Replaces the whole menu.
    pub fn set_menu(&self, items: Vec<TrayItem>) {
        self.tray.set_menu(items);
    }

    /// Accessibility label read by VoiceOver.
    pub fn set_accessibility_label(&self, label: impl Into<String>) {
        self.tray.set_accessibility_label(label);
    }
}

/// The template shield icon at 1× and 2×.
pub fn icon() -> TrayIcon {
    use chrono::Datelike;
    icon_for_day(chrono::Local::now().day())
}

/// A calendar leaf with the local day knocked out of the template mask.
pub fn icon_for_day(day: u32) -> TrayIcon {
    let day = day.clamp(1, 31);
    TrayIcon::rgba(18, 18, shield_pixels(1, day))
        .with_rgba(36, 36, shield_pixels(2, day))
        .point_size(18.0, 18.0)
        .template(true)
}

/// Straight-alpha RGBA pixels for the shield silhouette, white pixels masked by coverage.
fn shield_pixels(scale: u32, day: u32) -> Vec<u8> {
    let size = 18 * scale;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let coverage = (0..4)
                .flat_map(|sy| (0..4).map(move |sx| (sx, sy)))
                .filter(|(sx, sy)| {
                    let px = (x as f32 + (*sx as f32 + 0.5) / 4.0) / scale as f32;
                    let py = (y as f32 + (*sy as f32 + 0.5) / 4.0) / scale as f32;
                    inside_shield(px, py) && !numeral(day, px, py)
                })
                .count();
            let alpha = (coverage * 255 / 16) as u8;
            pixels.extend_from_slice(&[255, 255, 255, alpha]);
        }
    }
    pixels
}

/// Coordinates in points. The curved sides meet at the bottom of the canvas.
fn inside_shield(x: f32, y: f32) -> bool {
    let dx = (x - 9.).abs();
    if y < 2. {
        return (dx - 4.).powi(2) + (1. - y).max(0.).powi(2) <= 1.;
    }
    if y < 4. {
        return (dx - 6.).max(0.).powi(2) + (4. - y).powi(2) <= 4.;
    }
    if y < 5. {
        return (6.5..=8.).contains(&dx);
    }
    let t = ((y - 8.) / 10.).max(0.);
    dx <= 8. * (1. - t * t * t)
}

// Small, open counters and round stroke ends survive template tinting at 1×.
// Each pair gives a vertex on a 3 × 6 point centreline grid.
const DIGITS: [&[(u8, u8)]; 10] = [
    &[
        (1, 0),
        (2, 0),
        (3, 1),
        (3, 5),
        (2, 6),
        (1, 6),
        (0, 5),
        (0, 1),
        (1, 0),
    ],
    &[(0, 1), (2, 0), (2, 6)],
    &[(0, 1), (1, 0), (2, 0), (3, 1), (3, 2), (0, 6), (3, 6)],
    &[
        (0, 0),
        (3, 0),
        (1, 3),
        (2, 3),
        (3, 4),
        (3, 5),
        (2, 6),
        (0, 6),
    ],
    &[(1, 0), (0, 4), (3, 4)],
    &[
        (3, 0),
        (0, 0),
        (0, 3),
        (2, 3),
        (3, 4),
        (3, 5),
        (2, 6),
        (0, 6),
    ],
    &[
        (3, 0),
        (2, 0),
        (0, 2),
        (0, 5),
        (1, 6),
        (2, 6),
        (3, 5),
        (3, 4),
        (2, 3),
        (0, 3),
    ],
    &[(0, 0), (3, 0), (1, 6)],
    &[
        (1, 3),
        (0, 2),
        (0, 1),
        (1, 0),
        (2, 0),
        (3, 1),
        (3, 2),
        (2, 3),
        (1, 3),
        (0, 4),
        (0, 5),
        (1, 6),
        (2, 6),
        (3, 5),
        (3, 4),
        (2, 3),
    ],
    &[
        (3, 3),
        (1, 3),
        (0, 2),
        (0, 1),
        (1, 0),
        (2, 0),
        (3, 1),
        (3, 4),
        (1, 6),
        (0, 6),
    ],
];

fn numeral(day: u32, x: f32, y: f32) -> bool {
    if !(5.75..13.25).contains(&y) {
        return false;
    }
    let (digit, left) = if day < 10 {
        (day, 7.5)
    } else if x < 9. {
        (day / 10, 4.5)
    } else {
        (day % 10, 10.5)
    };
    let x = x - left;
    let y = y - 6.5;
    // The open 4 needs a separate vertical stroke; a closed triangle fills at 1×.
    if digit == 4 && (x - 2.).powi(2) + (y - y.clamp(2., 6.)).powi(2) <= 0.65 * 0.65 {
        return true;
    }
    let radius = if matches!(digit, 6 | 8 | 9) {
        0.57
    } else {
        0.65
    };
    DIGITS[digit as usize].windows(2).any(|line| {
        let (ax, ay) = line[0];
        let (bx, by) = line[1];
        let dx = bx as f32 - ax as f32;
        let dy = by as f32 - ay as f32;
        let px = x - ax as f32;
        let py = y - ay as f32;
        let t = ((px * dx + py * dy) / (dx * dx + dy * dy)).clamp(0., 1.);
        (px - t * dx).powi(2) + (py - t * dy).powi(2) <= radius * radius
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_title_is_shortened_to_the_menu_bar_budget() {
        let title = "Quarterly privacy and acquisition review with the board";

        let shortened = compact_title(title);

        assert_eq!(shortened.chars().count(), MAX_TITLE_CHARACTERS);
        assert!(shortened.ends_with('…'));
        assert!(!shortened.contains("board"));
    }

    #[test]
    fn a_short_title_is_kept_whole() {
        assert_eq!(compact_title("Design review"), "Design review");
    }

    #[test]
    fn a_shortened_title_counts_characters_not_bytes() {
        let title = "Überprüfung der Datenschutzrichtlinien";

        let shortened = compact_title(title);

        assert_eq!(shortened.chars().count(), MAX_TITLE_CHARACTERS);
        assert!(shortened.starts_with("Überprüfung"));
    }

    #[test]
    fn the_countdown_carries_the_title_when_it_fits() {
        let label = MenuBarLabel::with_title("in 5 min", "Design review");

        assert_eq!(label.preferred(), "in 5 min Design review");
        assert_eq!(label.fallback(), "in 5 min");
    }

    #[test]
    fn privacy_mode_shows_only_the_countdown() {
        let label = MenuBarLabel::countdown("in 5 min");

        assert_eq!(label.preferred(), "in 5 min");
        assert_eq!(label.preferred(), label.fallback());
    }

    #[test]
    fn a_tight_menu_bar_falls_back_to_the_countdown() {
        let label = MenuBarLabel::with_title("in 5 min", "Design review");

        assert_eq!(label.resolved(MAX_WIDTH, |_| 100.0), label.preferred());
        assert_eq!(label.resolved(100.0, |_| 101.0), label.fallback());
    }

    #[test]
    fn idle_shows_no_text() {
        assert_eq!(MenuBarLabel::idle().tray_title(), "");
    }

    fn labels(items: &[TrayItem]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                TrayItem::Action { label, .. } | TrayItem::Check { label, .. } => label.clone(),
                TrayItem::Submenu { label, .. } => label.clone(),
                TrayItem::Separator => "---".to_owned(),
                TrayItem::KeyEquivalent { .. } => "key".to_owned(),
                _ => "?".to_owned(),
            })
            .collect()
    }

    fn ids(items: &[TrayItem]) -> Vec<String> {
        items
            .iter()
            .filter_map(|item| match item {
                TrayItem::Action { id, .. } | TrayItem::Check { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_menu_offers_the_app_settings_login_restart_and_quit() {
        let items = menu(LoginState::Disabled);

        assert_eq!(
            ids(&items),
            [
                MENU_OPEN,
                MENU_SETTINGS,
                MENU_LOGIN_ITEM,
                MENU_RESTART,
                MENU_QUIT
            ]
        );
        assert_eq!(
            labels(&items),
            [
                "Open Meeting Shield",
                "Meeting Shield Settings…",
                "---",
                "Launch at Login",
                "---",
                "Restart Meeting Shield",
                "Quit Meeting Shield"
            ]
        );
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item, TrayItem::Separator))
                .count(),
            2
        );
    }

    #[test]
    fn the_login_item_check_follows_the_system_state() {
        let check = |state| {
            menu(state)
                .into_iter()
                .find(|item| matches!(item, TrayItem::Check { .. }))
                .unwrap()
        };

        assert!(matches!(
            check(LoginState::Enabled),
            TrayItem::Check {
                checked: true,
                enabled: true,
                ..
            }
        ));
        assert!(matches!(
            check(LoginState::RequiresApproval),
            TrayItem::Check {
                checked: false,
                enabled: true,
                ..
            }
        ));
        assert!(matches!(
            check(LoginState::Unavailable),
            TrayItem::Check {
                checked: false,
                enabled: false,
                ..
            }
        ));
    }

    #[test]
    fn the_icon_is_a_template_mask_with_both_scale_representations() {
        let icon = icon();

        assert!(icon.template);
        assert_eq!((icon.width, icon.height), (18, 18));
        assert_eq!(icon.rgba.len(), 18 * 18 * 4);
        let representation = icon
            .variants
            .iter()
            .find(|variant| (variant.width, variant.height) == (36, 36))
            .expect("2x representation");
        assert_eq!(representation.rgba.len(), 36 * 36 * 4);
    }

    #[test]
    fn every_day_has_distinct_readable_cutouts_at_both_scales() {
        let mut masks = [
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
        ];
        for day in 1..=31 {
            let icon = icon_for_day(day);
            for (index, pixels) in [&icon.rgba, &icon.variants[0].rgba].into_iter().enumerate() {
                let scale = index + 1;
                let mut holes = Vec::new();
                for y in 6 * scale..13 * scale {
                    for x in 3 * scale..15 * scale {
                        if pixels[(y * 18 * scale + x) * 4 + 3] < 64 {
                            holes.push((x, y));
                        }
                    }
                }
                assert!(holes.len() >= 7 * scale * scale, "missing numeral {day}");
                assert!(masks[index].insert(holes), "duplicate date {day}");
            }
        }
    }

    #[test]
    fn calendar_tabs_and_header_sit_above_a_broad_pointed_shield() {
        let pixels = icon_for_day(11).rgba;
        let alpha = |x: usize, y: usize| pixels[(y * 18 + x) * 4 + 3];

        assert_eq!(alpha(9, 8), 255, "centre is solid");
        assert_eq!(alpha(0, 0), 0, "top-left corner is clear");
        assert_eq!(alpha(17, 0), 0, "top-right corner is clear");
        assert_eq!(alpha(1, 17), 0, "bottom edge tapers away");
        assert!(alpha(5, 0) > 160 && alpha(12, 0) > 160);
        assert_eq!(alpha(9, 0), 0);
        assert_eq!(alpha(9, 4), 0, "header rule");
        assert_eq!(alpha(1, 7), 255);
        assert!(alpha(9, 17) > 100 && alpha(5, 17) == 0);
    }
}
