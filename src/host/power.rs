//! What a sleep, a wake, an unlock or a network change asks the app to do.
//!
//! Ownership: the Host worker. [`meeting_shield::native::system`] classifies the raw system
//! events; this module decides the app's reaction and holds the grace window that keeps a machine
//! waking into a meeting from throwing a full-screen alert at the person before the agenda has
//! settled.
//!
//! A wake never dismisses anything. It re-arms the clock and holds *new* alerts for
//! [`meeting_shield::native::system::WAKE_GRACE`]; an alert already on screen stays, and a
//! meeting that is still to come still alerts when the grace ends.

use meeting_shield::native::system::{self, Event};
use meeting_shield::state::State;

/// What the app does about one system event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reaction {
    /// Nothing the app acts on.
    Ignore,
    /// The session came back: settle, then hold new alerts for the grace window.
    Wake,
    /// Reachability changed and the calendar should be read again.
    Refresh,
}

/// The reaction to one classified event.
pub fn reaction(event: Event) -> Reaction {
    if system::resets_session(event) {
        return Reaction::Wake;
    }
    match event {
        Event::NetworkReturned => Reaction::Refresh,
        _ => Reaction::Ignore,
    }
}

/// Rune's power hook: maps the event, then follows the reaction.
pub fn hook(state: &mut State, event: rune::PowerEvent, tx: &mut rune::Tx) {
    let Some(event) = system::from_power(event) else {
        return;
    };
    match reaction(event) {
        Reaction::Ignore => return,
        Reaction::Wake => {
            if state.settings.wake_grace {
                super::enter_grace();
                super::arm_grace_wake(tx);
            }
        }
        Reaction::Refresh => {}
    }
    meeting_shield::production::refresh_permission();
    super::production_poll(state);
    meeting_shield::production::request_sync(state);
    tx.request_poll();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wake_an_unlock_and_a_session_return_settle_the_app() {
        for event in [
            Event::DidWake { user: true },
            Event::DidWake { user: false },
            Event::ScreenUnlocked,
            Event::SessionActive,
        ] {
            assert_eq!(reaction(event), Reaction::Wake, "{event:?}");
        }
    }

    #[test]
    fn going_to_sleep_locking_or_leaving_is_not_a_reaction() {
        for event in [
            Event::WillSleep,
            Event::ScreenLocked,
            Event::SessionInactive,
        ] {
            assert_eq!(reaction(event), Reaction::Ignore, "{event:?}");
        }
    }

    #[test]
    fn only_the_return_of_the_network_asks_for_a_refresh() {
        assert_eq!(reaction(Event::NetworkReturned), Reaction::Refresh);
        assert_eq!(reaction(Event::NetworkLost), Reaction::Ignore);
    }

    #[test]
    fn every_classified_event_has_a_decision() {
        use rune::PowerEvent;

        let powered = [
            PowerEvent::WillSleep,
            PowerEvent::DidWake { user: true },
            PowerEvent::DidWake { user: false },
            PowerEvent::ScreenLocked,
            PowerEvent::ScreenUnlocked,
            PowerEvent::SessionActive,
            PowerEvent::SessionInactive,
        ];
        for event in powered {
            let classified = system::from_power(event).expect("a classified power event");
            let reaction = reaction(classified);
            if system::resets_session(classified) {
                assert_eq!(reaction, Reaction::Wake, "{event:?}");
            } else {
                assert_ne!(reaction, Reaction::Wake, "{event:?}");
            }
        }
        assert_eq!(reaction(Event::NetworkReturned), Reaction::Refresh);
    }

    #[test]
    fn a_lost_network_does_not_queue_work_of_its_own() {
        assert_eq!(reaction(Event::NetworkLost), Reaction::Ignore);
    }
}
