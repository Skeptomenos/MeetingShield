//! Native macOS services for Meeting Shield's Rune build.
//!
//! The native worker owns this file and `src/native/`. Integration only declares
//! `pub mod native;` and calls the published contracts; do not scaffold or replace this file,
//! because the module list below is the full surface.
//!
//! Integration owns `main.rs`, `state.rs` and `ui.rs`; this module owns everything that talks to
//! macOS through Rune's platform layer. It has no knowledge of `State`, no event loop and no UI:
//! it returns values and takes callbacks, and integration decides what each one means.
//!
//! | Module | Surface |
//! | --- | --- |
//! | [`tray`] | The menu bar item: text, shield icon, context menu |
//! | [`fallback`] | The join-fallback strip: ten-second lifetime, close, reopen, dismiss pause, level above alerts |
//! | [`login`] | Launch at login (`SMAppService`) |
//! | [`notifications`] | Reminder notifications and permission |
//! | [`browser`] | Chrome/Arc/Chromium profile discovery and meeting launch |
//! | [`sound`] | The alert sound |
//! | [`system`] | Sleep, unlock and network events plus the wake grace |
//! | [`exec`] | Testable process boundary shared by the modules above |
//! | [`preview`] | Side-effect-free substitutes for demo, preview and parity runs |
//!
//! # Preview isolation
//!
//! A preview, demo or parity runtime must not touch the host: no browser, sound, login item,
//! notification or real window. Give such a runtime [`preview::Environment`],
//! [`preview::Runner`], [`preview::Surface`], [`preview::Poster`] and [`preview::LoginItem`] —
//! as `shell::DemoServices` does. Never construct [`browser::Mac`], [`exec::SystemRunner`],
//! [`login::Mac`] or a [`tray::Handle`] there. The isolation is a property of the type the
//! runtime holds, so it cannot be forgotten at one call site. [`preview::Poster`] accepts a
//! notification only when the permission is exactly `Allowed`; `Provisional`, `NotDetermined`,
//! `Denied` and `Unavailable` all refuse, so a preview can never claim a banner that macOS would
//! not show.
//!
//! # Host wiring (production phase)
//!
//! The default executable is production and owns `main.rs`/`host.rs`. Use
//! `rune::App::new(spec)`, not bare `rune::run(spec)`: both run the same runtime (so `poll` and
//! headless tooling work), but only `App` exposes `.accessory()`, `.keep_running()`,
//! `on_ready`, `on_power` and `on_network_change`, which a menu-bar app needs.
//!
//! - Build the app menu-bar only: `App::new(spec).accessory().keep_running()`; the window is
//!   shown from the tray.
//! - In `on_ready`, call [`tray::install`] on the main thread. Keep the returned
//!   [`tray::Handle`] outside `State` (for example in a `OnceLock`), because `State` is cloned
//!   for views and the handle is not. Map [`tray::TrayEvent`]: `Activate` shows and focuses the
//!   window, `Menu(tray::MENU_OPEN)` does the same, `Menu(tray::MENU_SETTINGS)` opens the
//!   settings window, `Menu(tray::MENU_LOGIN_ITEM)` calls [`login::set_enabled`] with the
//!   opposite of [`login::state`], `Menu(tray::MENU_RESTART)` and `Menu(tray::MENU_QUIT)` quit
//!   through `AppHandle`. Update the text with [`tray::Handle::set_label`] whenever the agenda
//!   changes; build the label with [`tray::MenuBarLabel`].
//! - In `on_power`, map with [`system::from_power`]; when [`system::resets_session`] holds, call
//!   `WakeGrace::enter` and refresh. In `on_network_change`, feed a
//!   [`system::NetworkTracker`] and refresh on [`system::Event::NetworkReturned`].
//! - The production browser path is `browser::Mac::live(SystemRunner::live())`; call
//!   [`browser::present`] with `urgent = true` from an alert or fallback surface and `false`
//!   from the agenda. It always returns text to show: `opened_in` plus `warning` when the
//!   meeting opened (including the urgent profile fallback), or `error` when it did not, so a
//!   calm failure is visible rather than dropped. [`browser::profiles`] discovers the real
//!   Chrome/Arc/Chromium profiles; map each [`browser::Profile`] into `state::BrowserProfile`.
//! - Show the result in the [`fallback`] strip. Build the overlay once from [`fallback::spec`],
//!   wrap it in [`fallback::Window`], and: `present` starts the ten seconds, `reopen` restarts
//!   them, `close` hides it, `pause` holds the remaining time while a dismissal confirmation is
//!   open, `resume` continues it, and `set_above_alerts(true)` raises it over a visible
//!   full-screen alert. Schedule the timeout with
//!   `rune::task::spawn_after("fallback-timeout", remaining, ..)` and call `tick` through the
//!   app handle; `Tick::Expired` closes the strip. The strip manages only its own surface:
//!   closing it never closes an alert and never removes a later reminder.
//! - On alert presentation, when sound is enabled, call [`sound::play_alert`] with the runtime's
//!   [`exec::Runner`] ([`exec::SystemRunner::live`] in production).
//! - [`notifications::Notifications::system`] registers the click handler before `App::run`.
//!   The production session drains its queue after updating the due list.
//! - `--demo` and headless tooling must never reach these services: they use `shell::poll_demo`
//!   and the [`preview`] types. Packaging uses the distinct `.rune` bundle id, so this build
//!   never shares the Swift app's preferences, notification permission or login item.
//!
//! Keep `WakeGrace`, `NetworkTracker` and the last [`login::State`] in `State`; this module is
//! stateless apart from the live tray handle and the fallback window.
//!
//! # Runtime worker coordination
//!
//! Checked against the current `shell.rs`, `state.rs` and Rune at the pinned revision.
//!
//! 1. **Keep the live adapter explicit.** `production::Services` injects
//!    `Box<dyn browser::Environment + Send + Sync>`, `Box<dyn exec::Runner>` and
//!    `Box<dyn login::Service + Send + Sync>`; the service entry points take `&dyn` so those
//!    coerce (`preview` proves the shape). The live adapter constructs
//!    `browser::Mac::live(SystemRunner::live())`; both live types lost their ambient `Default`
//!    so a preview cannot reach the host by defaulting.
//! 2. **One fallback timeout.** `state::FALLBACK_TIMEOUT_SECONDS` derives from
//!    [`fallback::TIMEOUT`]; keep that single source.
//! 3. **Route the event page.** `shell::apply` drops `Effect::OpenEventPage`, so "Open Again"
//!    on a meeting without a link opens nothing. Send it through the browser capability (the
//!    calendar event URL) instead of discarding it.
//! 4. **Notifications post through `rune-notify`.** The parent added the crate at the same pin,
//!    so [`notifications::Notifications::system`] is the real `UNUserNotificationCenter`
//!    backend. It reports `Unavailable` for an unbundled binary; only the packaged `.rune`
//!    bundle can show a banner, and only then does macOS ask for permission. No test calls it.
//! 5. **Browser discovery is bounded.** [`browser::Mac`] looks in `/Applications`,
//!    `~/Applications` and `/System/Applications`; a browser installed elsewhere is reported as
//!    not installed for a profile launch. The Swift oracle asks `NSWorkspace`, which finds any
//!    registered app.
//! 6. **Tests stay off the host.** No test starts a process, reads a real home directory, or
//!    asks macOS for a login item, notification or window. [`exec::SystemRunner`] is the single
//!    live process boundary; its decoding is tested with synthetic status and bytes. Only
//!    `script/rune_smoke.sh` and `script/rune_window_check.sh` run the built binary, and both
//!    force `--demo` under a throwaway `HOME`, `CFFIXED_USER_HOME` and `TMPDIR`.
//!
//! # Constraints
//!
//! No authentication, no Keychain, no network calls, no installers and no writes outside the
//! app's own bundle. Calendar access and OAuth belong to the engine and await approval.
//!
//! # Dependencies
//!
//! `rune` and `rune-notify` share the same pinned revision; see [`notifications`]. Everything
//! else uses only `rune` itself and the standard library.

pub mod browser;
pub(crate) mod desktop_json;
pub mod exec;
pub mod fallback;
pub mod login;
pub mod notifications;
pub mod preview;
pub mod sound;
pub mod system;
pub mod tray;

/// Identity the surfaces, the bundle and the system all show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    /// Name the person sees in menus, notifications and System Settings.
    pub display_name: &'static str,
    /// Reverse-DNS bundle identifier. Distinct from the Swift app so the two never share
    /// preferences, notification permission or login-item state. The packaged app and storage
    /// namespace use this value.
    pub bundle_id: &'static str,
    /// Title of the settings window.
    pub settings_window_title: &'static str,
    /// Window key integration gives the settings window.
    pub settings_window_key: &'static str,
}

/// The product's identity. One source for the surfaces and `script/rune_app.sh`.
pub const IDENTITY: Identity = Identity {
    display_name: "Meeting Shield",
    bundle_id: "com.skeptomenos.meetingshield.rune",
    settings_window_title: "Meeting Shield Settings",
    settings_window_key: "settings",
};

/// The identity the app runs under.
pub fn identity() -> &'static Identity {
    &IDENTITY
}
