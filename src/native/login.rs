//! Launch at login.
//!
//! macOS registers the running `.app` through `SMAppService.mainAppService`; Rune wraps that in
//! [`rune::login_item`]. The status is always read from the system, never cached, because the
//! person can change it in System Settings at any time.

use rune::login_item;

/// What the system currently says about this app launching at login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Registered and allowed to launch at login.
    Enabled,
    /// Not registered.
    Disabled,
    /// Registered, but the person must allow it in System Settings → Login Items.
    RequiresApproval,
    /// This copy of the app cannot register (for example an unbundled `cargo run` binary).
    Unavailable,
}

impl State {
    /// Whether the app is actively registered to launch at login.
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }

    /// Whether the settings control can offer the switch at all.
    pub fn is_supported(self) -> bool {
        !matches!(self, Self::Unavailable)
    }
}

/// Why reading or changing the login item failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Unsupported(String),
    Denied(String),
    Failed(String),
    Invalid(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(why) => write!(f, "launch at login is unsupported: {why}"),
            Self::Denied(why) => write!(f, "launch at login was denied: {why}"),
            Self::Failed(why) => write!(f, "launch at login failed: {why}"),
            Self::Invalid(why) => write!(f, "launch at login is invalid: {why}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<login_item::LoginItemError> for Error {
    fn from(error: login_item::LoginItemError) -> Self {
        match error {
            login_item::LoginItemError::Unsupported(why) => Self::Unsupported(why),
            login_item::LoginItemError::Denied(why) => Self::Denied(why),
            login_item::LoginItemError::Failed(why) => Self::Failed(why),
            login_item::LoginItemError::Invalid(why) => Self::Invalid(why),
        }
    }
}

/// Maps Rune's status onto the states the settings surface shows.
pub fn state_from(status: login_item::LoginItemStatus) -> State {
    match status {
        login_item::LoginItemStatus::Enabled => State::Enabled,
        login_item::LoginItemStatus::Disabled => State::Disabled,
        login_item::LoginItemStatus::RequiresApproval => State::RequiresApproval,
        login_item::LoginItemStatus::NotFound | login_item::LoginItemStatus::Unsupported => {
            State::Unavailable
        }
    }
}

/// Reads the current status from the system.
pub fn state() -> State {
    state_from(login_item::status())
}

/// Registers or unregisters the app. Returns the status the system reports afterwards.
pub fn set_enabled(enabled: bool) -> Result<State, Error> {
    login_item::set_enabled(enabled)
        .map(state_from)
        .map_err(Error::from)
}

/// Opens System Settings → Login Items, where approval happens.
pub fn open_settings() -> Result<(), Error> {
    login_item::open_settings().map_err(Error::from)
}

/// The login-item control the settings surface talks to. Tests substitute a recording fake.
pub trait Service {
    fn state(&self) -> State;
    fn set_enabled(&self, enabled: bool) -> Result<State, Error>;
    fn open_settings(&self) -> Result<(), Error>;
}

/// The real system login item.
#[derive(Clone, Copy, Debug)]
pub struct Mac;

impl Service for Mac {
    fn state(&self) -> State {
        state()
    }

    fn set_enabled(&self, enabled: bool) -> Result<State, Error> {
        set_enabled(enabled)
    }

    fn open_settings(&self) -> Result<(), Error> {
        open_settings()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_system_status() {
        use login_item::LoginItemStatus;

        assert_eq!(state_from(LoginItemStatus::Enabled), State::Enabled);
        assert_eq!(state_from(LoginItemStatus::Disabled), State::Disabled);
        assert_eq!(
            state_from(LoginItemStatus::RequiresApproval),
            State::RequiresApproval
        );
        assert_eq!(state_from(LoginItemStatus::NotFound), State::Unavailable);
        assert_eq!(state_from(LoginItemStatus::Unsupported), State::Unavailable);
    }

    #[test]
    fn only_enabled_counts_as_enabled() {
        assert!(State::Enabled.is_enabled());
        for state in [State::Disabled, State::RequiresApproval, State::Unavailable] {
            assert!(!state.is_enabled());
        }
    }

    #[test]
    fn an_unbundled_copy_cannot_offer_the_switch() {
        assert!(State::Enabled.is_supported());
        assert!(State::Disabled.is_supported());
        assert!(State::RequiresApproval.is_supported());
        assert!(!State::Unavailable.is_supported());
    }

    #[test]
    fn maps_every_system_error() {
        use login_item::LoginItemError;

        assert_eq!(
            Error::from(LoginItemError::Unsupported("unbundled".into())),
            Error::Unsupported("unbundled".into())
        );
        assert_eq!(
            Error::from(LoginItemError::Denied("policy".into())),
            Error::Denied("policy".into())
        );
        assert_eq!(
            Error::from(LoginItemError::Failed("smappservice".into())),
            Error::Failed("smappservice".into())
        );
        assert_eq!(
            Error::from(LoginItemError::Invalid("app id".into())),
            Error::Invalid("app id".into())
        );
    }

    #[test]
    fn explains_the_failure_to_the_person() {
        let error = Error::Denied("the person said no".into());

        assert_eq!(
            error.to_string(),
            "launch at login was denied: the person said no"
        );
    }

    struct Fake {
        state: std::cell::Cell<State>,
        opened: std::cell::Cell<bool>,
    }

    impl Service for Fake {
        fn state(&self) -> State {
            self.state.get()
        }

        fn set_enabled(&self, enabled: bool) -> Result<State, Error> {
            let next = if enabled {
                State::Enabled
            } else {
                State::Disabled
            };
            self.state.set(next);
            Ok(next)
        }

        fn open_settings(&self) -> Result<(), Error> {
            self.opened.set(true);
            Ok(())
        }
    }

    #[test]
    fn the_settings_surface_follows_the_system_state() {
        let fake = Fake {
            state: std::cell::Cell::new(State::Disabled),
            opened: std::cell::Cell::new(false),
        };

        assert!(!fake.state().is_enabled());
        assert_eq!(fake.set_enabled(true), Ok(State::Enabled));
        assert!(fake.state().is_enabled());
        fake.open_settings().unwrap();
        assert!(fake.opened.get());
    }
}
