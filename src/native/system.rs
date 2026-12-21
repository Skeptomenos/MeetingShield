//! Sleep, unlock and network events, and the grace window after a wake.
//!
//! The app refreshes and re-arms reminders when the machine comes back, and it suppresses alert
//! windows for a short grace period so a machine that wakes into a meeting does not throw a
//! full-screen alert at the person before the agenda has settled. Rune delivers the raw system
//! events; this module decides which ones matter and tracks the grace window.

use std::time::{Duration, Instant};

/// How long alert presentation stays paused after a wake, unlock or session return.
pub const WAKE_GRACE: Duration = Duration::from_secs(60);

/// The system events that change what the app should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The machine is about to sleep.
    WillSleep,
    /// The machine resumed. `user` is false for an automatic background wake.
    DidWake {
        user: bool,
    },
    ScreenLocked,
    ScreenUnlocked,
    /// The console session became active (for example after fast user switching).
    SessionActive,
    /// The console session resigned (for example switching to another user).
    SessionInactive,
    /// The network path came back after being offline.
    NetworkReturned,
    /// The network path went away.
    NetworkLost,
}

/// Which wake-like events start the grace window and ask for a refresh.
pub fn resets_session(event: Event) -> bool {
    matches!(
        event,
        Event::DidWake { .. } | Event::ScreenUnlocked | Event::SessionActive
    )
}

/// Maps a Rune power event. Variants this app does not act on return `None`.
pub fn from_power(event: rune::PowerEvent) -> Option<Event> {
    match event {
        rune::PowerEvent::WillSleep => Some(Event::WillSleep),
        rune::PowerEvent::DidWake { user } => Some(Event::DidWake { user }),
        rune::PowerEvent::ScreenLocked => Some(Event::ScreenLocked),
        rune::PowerEvent::ScreenUnlocked => Some(Event::ScreenUnlocked),
        rune::PowerEvent::SessionActive => Some(Event::SessionActive),
        rune::PowerEvent::SessionInactive => Some(Event::SessionInactive),
        _ => None,
    }
}

/// Tracks network reachability and reports only the transitions the app acts on.
#[derive(Clone, Copy, Debug, Default)]
pub struct NetworkTracker {
    online: Option<bool>,
}

impl NetworkTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// The last reachability this tracker saw.
    pub fn online(&self) -> Option<bool> {
        self.online
    }

    /// Records a snapshot and returns the event, if the path changed.
    ///
    /// The first snapshot only establishes the baseline: the app does not know whether the
    /// machine was offline before it started listening.
    pub fn observe(&mut self, status: rune::NetworkStatus) -> Option<Event> {
        let online = status.online;
        let previous = self.online.replace(online);
        match previous {
            Some(false) if online => Some(Event::NetworkReturned),
            Some(true) if !online => Some(Event::NetworkLost),
            _ => None,
        }
    }
}

/// The pause after a wake in which alert windows stay closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WakeGrace {
    until: Option<Instant>,
    span: Duration,
}

impl Default for WakeGrace {
    fn default() -> Self {
        Self::new()
    }
}

impl WakeGrace {
    pub fn new() -> Self {
        Self {
            until: None,
            span: WAKE_GRACE,
        }
    }

    /// A grace window of a different length, for tests and previews.
    pub fn with_span(span: Duration) -> Self {
        Self { until: None, span }
    }

    pub fn span(&self) -> Duration {
        self.span
    }

    /// Starts (or restarts) the grace window at `now`.
    pub fn enter(&mut self, now: Instant) {
        self.until = Some(now + self.span);
    }

    /// Ends the grace window early.
    pub fn clear(&mut self) {
        self.until = None;
    }

    /// Whether alert presentation is still paused at `now`.
    pub fn is_active(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| until > now)
    }

    /// How long is left, when the window is active.
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        self.until
            .filter(|until| *until > now)
            .map(|until| until - now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{NetworkKind, NetworkStatus, PowerEvent};

    fn online() -> NetworkStatus {
        NetworkStatus::new(true, false, false, NetworkKind::Wifi)
    }

    fn offline() -> NetworkStatus {
        NetworkStatus::new(false, false, false, NetworkKind::Offline)
    }

    #[test]
    fn maps_every_power_event_the_app_acts_on() {
        assert_eq!(from_power(PowerEvent::WillSleep), Some(Event::WillSleep));
        assert_eq!(
            from_power(PowerEvent::DidWake { user: true }),
            Some(Event::DidWake { user: true })
        );
        assert_eq!(
            from_power(PowerEvent::DidWake { user: false }),
            Some(Event::DidWake { user: false })
        );
        assert_eq!(
            from_power(PowerEvent::ScreenLocked),
            Some(Event::ScreenLocked)
        );
        assert_eq!(
            from_power(PowerEvent::ScreenUnlocked),
            Some(Event::ScreenUnlocked)
        );
        assert_eq!(
            from_power(PowerEvent::SessionActive),
            Some(Event::SessionActive)
        );
        assert_eq!(
            from_power(PowerEvent::SessionInactive),
            Some(Event::SessionInactive)
        );
    }

    #[test]
    fn a_wake_an_unlock_and_a_session_return_reset_the_app() {
        assert!(resets_session(Event::DidWake { user: false }));
        assert!(resets_session(Event::ScreenUnlocked));
        assert!(resets_session(Event::SessionActive));
        assert!(!resets_session(Event::WillSleep));
        assert!(!resets_session(Event::ScreenLocked));
        assert!(!resets_session(Event::SessionInactive));
        assert!(!resets_session(Event::NetworkReturned));
    }

    #[test]
    fn the_first_network_snapshot_is_only_a_baseline() {
        let mut tracker = NetworkTracker::new();

        assert_eq!(tracker.observe(offline()), None);
        assert_eq!(tracker.online(), Some(false));
    }

    #[test]
    fn reports_only_the_network_transitions_that_matter() {
        let mut tracker = NetworkTracker::new();
        tracker.observe(online());

        assert_eq!(tracker.observe(online()), None);
        assert_eq!(tracker.observe(offline()), Some(Event::NetworkLost));
        assert_eq!(tracker.observe(offline()), None);
        assert_eq!(tracker.observe(online()), Some(Event::NetworkReturned));
    }

    #[test]
    fn an_initial_offline_snapshot_still_reports_the_return() {
        let mut tracker = NetworkTracker::new();
        tracker.observe(offline());

        assert_eq!(tracker.observe(online()), Some(Event::NetworkReturned));
    }

    #[test]
    fn the_wake_grace_last_exactly_its_span() {
        let start = Instant::now();
        let mut grace = WakeGrace::new();

        grace.enter(start);

        assert!(grace.is_active(start));
        assert!(grace.is_active(start + WAKE_GRACE - Duration::from_millis(1)));
        assert!(!grace.is_active(start + WAKE_GRACE));
    }

    #[test]
    fn a_second_wake_restarts_the_grace() {
        let start = Instant::now();
        let mut grace = WakeGrace::with_span(WAKE_GRACE);

        grace.enter(start);
        grace.enter(start + Duration::from_secs(30));

        assert!(grace.is_active(start + WAKE_GRACE));
        assert_eq!(
            grace.remaining(start + Duration::from_secs(60)),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn the_grace_can_be_ended_by_a_setting() {
        let start = Instant::now();
        let mut grace = WakeGrace::new();
        grace.enter(start);

        grace.clear();

        assert!(!grace.is_active(start));
        assert_eq!(grace.remaining(start), None);
    }

    #[test]
    fn remaining_is_empty_outside_the_window() {
        let start = Instant::now();
        let grace = WakeGrace::new();

        assert!(!grace.is_active(start));
        assert_eq!(grace.remaining(start), None);
    }
}
