//! The join-fallback strip: a small floating window that confirms where the meeting opened.
//!
//! It appears after a join, stays for ten seconds, can be closed, reopened (which restarts the
//! ten seconds), and paused while a dismissal confirmation is open. While a full-screen alert is
//! showing it sits above the alert, so the alert can never cover the confirmation.
//!
//! The view belongs to the agenda surface; this module owns the window's lifetime, placement and
//! level. Integration builds the overlay once, wraps its handle in [`Window`], and calls the
//! methods from its effect runtime:
//!
//! ```ignore
//! let handle = app.overlay(native::fallback::spec(fallback_view), FallbackState::default());
//! let mut window = native::fallback::Window::new(handle);
//! ```
//!
//! Schedule the timeout with `rune::task::spawn_after("fallback-timeout", remaining, ..)` and
//! call `window.tick(Instant::now())` through the app handle; `Tick::Expired` closes the strip.
//!
//! The strip only ever shows or hides its own surface. Closing it leaves every alert window and
//! every later reminder untouched; membership stays with the reminder state.

use std::time::{Duration, Instant};

/// How long the strip stays after a join, before it closes itself.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// The strip's size in points.
pub const SIZE: (f32, f32) = (548.0, 86.0);

/// Distance from the top edge of the screen, in points.
pub const MARGIN: f32 = 24.0;

/// Overlay name, for logs and window dumps.
pub const NAME: &str = "join-fallback";

/// macOS `.floating` (`NSWindow.Level` 3).
pub const LEVEL_FLOATING: isize = 3;

/// macOS `.screenSaver`, shared by compact and full-screen shields.
pub const LEVEL_ALERT: isize = 1000;
pub const LEVEL_ABOVE_ALERTS: isize = LEVEL_ALERT + 1;

/// The level a visible fallback strip takes.
pub fn level(above_alerts: bool) -> isize {
    if above_alerts {
        LEVEL_ABOVE_ALERTS
    } else {
        LEVEL_FLOATING
    }
}

/// The result of one lifetime check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    /// No strip is due; nothing to close.
    Idle,
    /// The strip is still within its ten seconds.
    Waiting,
    /// The ten seconds ran out; the strip must close now.
    Expired,
}

/// Proof that a dismissal confirmation paused a live strip.
///
/// It names the strip generation it came from, so a token from before a close or a reopen is
/// ignored instead of bringing the strip back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Paused {
    generation: u64,
    remaining: Duration,
}

impl Paused {
    /// The time the strip had left when it paused.
    pub fn remaining(&self) -> Duration {
        self.remaining
    }
}

/// The strip's ten-second lifetime, independent of any window.
///
/// A stale timer is harmless: `tick` only expires while a deadline is set, so a timer that fires
/// after a close, a pause or a reopen does nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lifetime {
    deadline: Option<Instant>,
    span: Duration,
}

impl Default for Lifetime {
    fn default() -> Self {
        Self::new()
    }
}

impl Lifetime {
    pub fn new() -> Self {
        Self {
            deadline: None,
            span: TIMEOUT,
        }
    }

    /// A lifetime of a different length, for tests and previews.
    pub fn with_span(span: Duration) -> Self {
        Self {
            deadline: None,
            span,
        }
    }

    pub fn span(&self) -> Duration {
        self.span
    }

    /// Starts the countdown from `now`, replacing any earlier one.
    pub fn present(&mut self, now: Instant) {
        self.deadline = Some(now + self.span);
    }

    /// Ends the countdown.
    pub fn close(&mut self) {
        self.deadline = None;
    }

    /// Whether a strip currently has time left.
    pub fn is_active(&self) -> bool {
        self.deadline.is_some()
    }

    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        self.deadline
            .filter(|deadline| *deadline > now)
            .map(|deadline| deadline - now)
    }

    /// Pauses the countdown for a dismissal confirmation and returns the time left.
    ///
    /// `None` when no countdown was running. Internal: only [`Window`] hands out a [`Paused`]
    /// token that can resume, so a stale resume after a close cannot resurrect the strip.
    fn pause(&mut self, now: Instant) -> Option<Duration> {
        let remaining = self.remaining(now);
        self.deadline = None;
        remaining
    }

    /// Resumes a paused countdown with the time that was left.
    fn resume(&mut self, now: Instant, remaining: Duration) {
        self.deadline = Some(now + remaining);
    }

    /// Advances the countdown. Expiry clears the deadline, so it reports once.
    pub fn tick(&mut self, now: Instant) -> Tick {
        match self.deadline {
            None => Tick::Idle,
            Some(deadline) if now >= deadline => {
                self.deadline = None;
                Tick::Expired
            }
            Some(_) => Tick::Waiting,
        }
    }
}

/// The window operations the strip needs. [`rune::OverlayHandle`] implements it; tests use a
/// recording fake.
pub trait Surface {
    fn present_surface(&self);
    fn hide_surface(&self);
    fn apply_level(&self, above_alerts: bool);
}

impl<T: 'static> Surface for rune::OverlayHandle<T> {
    fn present_surface(&self) {
        rune::OverlayHandle::show(self);
    }

    fn hide_surface(&self) {
        rune::OverlayHandle::hide(self);
    }

    fn apply_level(&self, above_alerts: bool) {
        rune::OverlayHandle::set_macos_level(self, level(above_alerts));
    }
}

/// Builds the fallback overlay. The view's root must leave its background clear.
pub fn spec<T: 'static>(view: fn(&T, &mut rune::Cx<T>) -> rune::El) -> rune::OverlaySpec<T> {
    rune::OverlaySpec::new(NAME, SIZE, view)
        .margin(MARGIN)
        .interactive(true)
        .macos_level(LEVEL_FLOATING)
}

/// The live fallback strip.
#[derive(Debug)]
pub struct Window<S: Surface> {
    surface: S,
    lifetime: Lifetime,
    visible: bool,
    above_alerts: bool,
    generation: u64,
}

impl<S: Surface> Window<S> {
    pub fn new(surface: S) -> Self {
        surface.apply_level(false);
        Self {
            surface,
            lifetime: Lifetime::new(),
            visible: false,
            above_alerts: false,
            generation: 0,
        }
    }

    /// Shows the strip and starts its ten seconds.
    pub fn present(&mut self, now: Instant) {
        self.generation += 1;
        self.surface.present_surface();
        self.visible = true;
        self.lifetime.present(now);
    }

    /// "Open Again": reopens the meeting and restarts the ten seconds.
    pub fn reopen(&mut self, now: Instant) {
        self.present(now);
    }

    /// The close button, or the end of the ten seconds.
    pub fn close(&mut self) {
        self.generation += 1;
        self.surface.hide_surface();
        self.visible = false;
        self.lifetime.close();
    }

    /// Advances the countdown and closes the strip when it expires.
    pub fn tick(&mut self, now: Instant) -> Tick {
        let tick = self.lifetime.tick(now);
        if tick == Tick::Expired {
            self.close();
        }
        tick
    }

    /// Pauses the countdown while a dismissal confirmation is open.
    ///
    /// `None` when no strip was showing.
    pub fn pause(&mut self, now: Instant) -> Option<Paused> {
        if !self.visible {
            return None;
        }
        self.lifetime.pause(now).map(|remaining| Paused {
            generation: self.generation,
            remaining,
        })
    }

    /// Resumes the countdown after the confirmation was cancelled.
    ///
    /// A token from a strip that has since closed or reopened is ignored, so a late
    /// confirmation callback cannot bring back a dismissed strip.
    pub fn resume(&mut self, now: Instant, paused: Paused) {
        if paused.generation != self.generation {
            return;
        }
        self.lifetime.resume(now, paused.remaining);
        if !self.visible {
            self.surface.present_surface();
            self.visible = true;
        }
    }

    /// Raises the strip above the full-screen alerts, or back to floating.
    ///
    /// Call with `true` whenever an alert window becomes visible and with `false` when the last
    /// one goes away; the strip re-applies the level when it reopens.
    pub fn set_above_alerts(&mut self, above_alerts: bool) {
        if self.above_alerts == above_alerts {
            return;
        }
        self.above_alerts = above_alerts;
        self.surface.apply_level(above_alerts);
    }

    pub fn above_alerts(&self) -> bool {
        self.above_alerts
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn lifetime(&self) -> &Lifetime {
        &self.lifetime
    }

    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        self.lifetime.remaining(now)
    }

    /// The surface, to update the strip's content (for example with
    /// `OverlayHandle::update`).
    pub fn surface(&self) -> &S {
        &self.surface
    }

    /// The surface, for a preview or test to inspect what the window did.
    pub fn into_surface(self) -> S {
        self.surface
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct RecordingSurface {
        shown: Cell<bool>,
        level: Cell<isize>,
        log: RefCell<Vec<&'static str>>,
    }

    impl Surface for RecordingSurface {
        fn present_surface(&self) {
            self.shown.set(true);
            self.log.borrow_mut().push("show");
        }

        fn hide_surface(&self) {
            self.shown.set(false);
            self.log.borrow_mut().push("hide");
        }

        fn apply_level(&self, above_alerts: bool) {
            self.level.set(level(above_alerts));
            self.log.borrow_mut().push(if above_alerts {
                "level-above"
            } else {
                "level-floating"
            });
        }
    }

    fn window() -> (Window<RecordingSurface>, Instant) {
        (Window::new(RecordingSurface::default()), Instant::now())
    }

    #[test]
    fn the_strip_stays_for_exactly_ten_seconds() {
        let mut lifetime = Lifetime::new();
        let start = Instant::now();

        lifetime.present(start);

        assert_eq!(lifetime.tick(start), Tick::Waiting);
        assert_eq!(
            lifetime.tick(start + TIMEOUT - Duration::from_millis(1)),
            Tick::Waiting
        );
        assert_eq!(lifetime.tick(start + TIMEOUT), Tick::Expired);
        assert_eq!(
            lifetime.tick(start + TIMEOUT + Duration::from_secs(1)),
            Tick::Idle
        );
    }

    #[test]
    fn presenting_shows_the_strip_at_floating_level() {
        let (mut window, start) = window();

        window.present(start);

        assert!(window.is_visible());
        assert!(window.lifetime().is_active());
        assert_eq!(window.remaining(start), Some(TIMEOUT));
        assert_eq!(window.surface.level.get(), LEVEL_FLOATING);
        assert_eq!(
            window.surface.log.borrow().as_slice(),
            ["level-floating", "show"]
        );
    }

    #[test]
    fn close_hides_the_strip_and_stops_the_countdown() {
        let (mut window, start) = window();
        window.present(start);

        window.close();

        assert!(!window.is_visible());
        assert!(!window.lifetime().is_active());
        assert_eq!(window.tick(start + TIMEOUT), Tick::Idle);
        assert_eq!(
            window.surface.log.borrow().as_slice(),
            ["level-floating", "show", "hide"]
        );
    }

    #[test]
    fn reopening_restarts_the_ten_seconds() {
        let (mut window, start) = window();
        window.present(start);
        let reopened = start + Duration::from_secs(9);

        window.reopen(reopened);

        assert_eq!(
            window.tick(start + TIMEOUT),
            Tick::Waiting,
            "the original deadline no longer closes it"
        );
        assert_eq!(window.tick(reopened + TIMEOUT), Tick::Expired);
        assert!(!window.is_visible());
    }

    #[test]
    fn a_stale_timer_after_reopening_does_not_close_the_strip() {
        let (mut window, start) = window();
        window.present(start);
        window.reopen(start + Duration::from_secs(9));

        assert_eq!(window.tick(start + TIMEOUT), Tick::Waiting);
        assert!(window.is_visible());
    }

    #[test]
    fn a_dismissal_confirmation_pauses_and_resumes_the_countdown() {
        let (mut window, start) = window();
        window.present(start);

        let paused = window
            .pause(start + Duration::from_secs(4))
            .expect("the strip was showing");

        assert_eq!(paused.remaining(), Duration::from_secs(6));
        assert_eq!(window.tick(start + Duration::from_secs(30)), Tick::Idle);
        assert!(
            window.is_visible(),
            "the strip stays while the confirmation is open"
        );

        let resumed = start + Duration::from_secs(30);
        window.resume(resumed, paused);

        assert_eq!(window.tick(resumed + Duration::from_secs(6)), Tick::Expired);
    }

    #[test]
    fn a_paused_token_cannot_resurrect_a_closed_strip() {
        let (mut window, start) = window();
        window.present(start);
        let paused = window
            .pause(start + Duration::from_secs(2))
            .expect("the strip was showing");

        window.close();
        window.resume(start + Duration::from_secs(3), paused);

        assert!(!window.is_visible());
        assert!(!window.lifetime().is_active());
    }

    #[test]
    fn a_paused_token_from_before_a_reopen_keeps_the_new_deadline() {
        let (mut window, start) = window();
        window.present(start);
        let paused = window
            .pause(start + Duration::from_secs(2))
            .expect("the strip was showing");
        window.reopen(start + Duration::from_secs(3));

        window.resume(start + Duration::from_secs(4), paused);

        assert_eq!(
            window.remaining(start + Duration::from_secs(4)),
            Some(Duration::from_secs(9))
        );
    }

    #[test]
    fn pausing_without_a_countdown_reports_nothing() {
        let (mut window, _) = window();

        assert_eq!(window.pause(Instant::now()), None);
    }

    #[test]
    fn the_strip_sits_above_a_visible_alert_and_returns_to_floating() {
        let (mut window, start) = window();
        window.present(start);

        window.set_above_alerts(true);
        assert_eq!(window.surface.level.get(), LEVEL_ABOVE_ALERTS);
        assert!(window.above_alerts());

        window.reopen(start + Duration::from_secs(1));
        assert_eq!(
            window.surface.level.get(),
            LEVEL_ABOVE_ALERTS,
            "reopening keeps the level while an alert is visible"
        );

        window.set_above_alerts(false);
        assert_eq!(window.surface.level.get(), LEVEL_FLOATING);
    }

    #[test]
    fn setting_the_same_level_twice_touches_the_window_once() {
        let (mut window, start) = window();
        window.present(start);
        window.set_above_alerts(true);
        window.set_above_alerts(true);

        let above = window
            .surface
            .log
            .borrow()
            .iter()
            .filter(|entry| **entry == "level-above")
            .count();
        assert_eq!(above, 1);
    }

    #[test]
    fn closing_the_strip_never_touches_another_surface() {
        let (mut window, start) = window();
        window.present(start);

        window.tick(start + TIMEOUT);

        assert_eq!(
            window.surface.log.borrow().as_slice(),
            ["level-floating", "show", "hide"]
        );
        assert!(!window.is_visible());
    }

    #[test]
    fn expiry_closes_once() {
        let (mut window, start) = window();
        window.present(start);

        assert_eq!(window.tick(start + TIMEOUT), Tick::Expired);
        assert_eq!(window.tick(start + TIMEOUT), Tick::Idle);
    }
}
