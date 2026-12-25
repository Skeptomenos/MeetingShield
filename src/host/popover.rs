//! A transient agenda over the same reducer as the settings window and shields.
use std::cell::RefCell;

use meeting_shield::state::{State, Surface, size};
use meeting_shield::ui;
use rune::{AppHandle, Display, Key, SharedWindowSpec, WindowHandle, WindowOptions};

thread_local! {
    static PANEL: RefCell<Option<WindowHandle>> = const { RefCell::new(None) };
}

pub(super) fn close() {
    if let Some(panel) = PANEL.take().filter(|panel| !panel.is_closed()) {
        panel.close();
    }
}

pub(super) fn open(app: &AppHandle<State>) {
    if let Some(panel) = PANEL
        .with(|slot| slot.borrow().clone())
        .filter(|p| !p.is_closed())
    {
        panel.open();
        return;
    }
    let spec = SharedWindowSpec::new(
        "agenda-panel",
        Surface::Agenda.title(),
        size::AGENDA,
        |state, cx| ui::app_view(state, cx).radius(16.),
    )
    .options(options(&rune::displays(), super::tray::anchor()))
    .on_focus(|_, focused, tx| {
        if !focused {
            tx.close_window();
        }
    })
    .on_key(|state, event, tx| {
        if event.key != Key::Escape || state.browser_failure().is_some() {
            return false;
        }
        tx.close_window();
        true
    });
    PANEL.set(Some(app.open_shared_window(spec)));
}

fn options(displays: &[Display], anchor: Option<[i32; 4]>) -> WindowOptions {
    let panel = WindowOptions::default()
        .borderless(true)
        .transparent(true)
        .resizable(false)
        .min_size((0., 0.))
        .always_on_top(true)
        .macos(|m| m.shadow(true));
    let target = anchor.and_then(|[x, y, w, h]| {
        let mid = x + w / 2;
        displays
            .iter()
            .find(|d| {
                (d.position.0..d.position.0 + d.size.0 as i32).contains(&mid)
                    && (d.position.1..d.position.1 + d.size.1 as i32).contains(&(y + h / 2))
            })
            .map(|d| (d, mid, y + h))
    });
    let Some((display, center, bottom)) = target.or_else(|| {
        super::overlays::strip_display(displays).map(|d| {
            (
                d,
                d.position.0 + (d.size.0 / 2) as i32,
                d.position.1 + (24. * d.scale) as i32,
            )
        })
    }) else {
        return panel;
    };
    place(panel, display, center, bottom, display.work_area())
}

fn place(
    panel: WindowOptions,
    display: &Display,
    center: i32,
    bottom: i32,
    area: ((i32, i32), (u32, u32)),
) -> WindowOptions {
    let ((x, y), (w, h)) = area;
    let pixels = |points: f32| (f64::from(points) * display.scale.max(1.)).round() as i32;
    let inset = pixels(8.);
    let left = x + inset;
    let top = bottom.max(y) + inset;
    let right = x + w as i32 - inset;
    let available = y + h as i32 - inset - top;
    let width = pixels(size::AGENDA.0).min(right - left).max(1);
    let height = pixels(size::AGENDA.1).min(available).max(1);
    let x = (center - width / 2).clamp(left, (right - width).max(left));
    panel
        .position((x, top))
        .physical_size((width as u32, height as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(x: i32, scale: f64) -> Display {
        Display {
            id: None,
            name: None,
            position: (x, 0),
            size: (1920, 1440),
            scale,
            primary: x == 0,
        }
    }

    #[test]
    fn panel_avoids_the_dock_and_respects_the_visible_menu_bar() {
        let screen = screen(0, 1.);
        let panel = place(
            WindowOptions::default(),
            &screen,
            20,
            24,
            ((80, 36), (1100, 440)),
        );
        assert_eq!(panel.position, Some((88, 44)));
        assert_eq!(panel.physical_size, Some((340, 424)));
        let full = options(&[screen], Some([900, 0, 40, 24]));
        assert_eq!(full.position, Some((750, 32)));
        assert_eq!(full.physical_size, Some((340, 480)));
    }

    #[test]
    fn narrow_retina_work_area_clamps_both_dimensions_inside_the_dock() {
        let panel = place(
            WindowOptions::default(),
            &screen(-1920, 2.),
            -50,
            48,
            ((-700, 60), (640, 900)),
        );
        assert_eq!(panel.position, Some((-684, 76)));
        assert_eq!(panel.physical_size, Some((608, 868)));
    }

    #[test]
    fn tray_tracks_the_clicked_screen_in_physical_pixels() {
        let screens = [screen(0, 1.), screen(-1920, 2.)];
        let panel = options(&screens, Some([-1000, 0, 80, 48]));
        assert_eq!(panel.position, Some((-960 - size::AGENDA.0 as i32, 64)));
        assert!(panel.transparent && panel.borderless && !panel.resizable && !panel.click_through);
        assert_eq!(panel.physical_size, Some((680, 960)));
        assert_eq!(panel.min_size, Some((0., 0.)));
        let edge = options(&screens, Some([1880, 0, 40, 24]));
        assert_eq!(edge.position, Some((1912 - size::AGENDA.0 as i32, 32)));
        assert_eq!(
            options(&screens, None).position,
            Some((960 - size::AGENDA.0 as i32 / 2, 32))
        );
    }
}
