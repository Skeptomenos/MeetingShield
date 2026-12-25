//! The only place external effects happen, behind narrow injected capabilities.
//!
//! Integration owns this file. Every effect the reducer can produce is matched here,
//! exhaustively and without a wildcard arm, so a new effect cannot compile until someone decides
//! which capability carries it. A capability that is absent or refuses returns an error and the
//! effect is dropped: the shell fails closed instead of reaching the host.
//!
//! # Containment
//!
//! [`Capabilities`] is the whole outside world: browser launch, login item, alert sound,
//! persistence, notifications, generic URL opens and network reachability. [`DemoServices`]
//! is built only from [`crate::native::preview`], which records what would have happened.
//! [`crate::production::Services`] is the real one: the demo entrypoint (`src/main.rs`),
//! [`poll_demo`] and every test are typed against preview services, so only a caller that
//! names the live adapters can reach macOS, and the production module gates them out of a
//! test build entirely.
//!
//! A join result carries the meeting it is about and the urgency the action decided, so a strip
//! is never shown without an event id while a real meeting is being joined.

use crate::native::browser::{self, Browser, JoinPresentation, Selection};
use crate::native::login::Service as LoginService;
use crate::native::notifications::{MeetingNotification, Permission, Poster};
use crate::native::preview;
use crate::native::sound;
use crate::state::{BrowserKind, Effect, FallbackState, LaunchIntent, State, Surface};

/// What a capability call did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// The capability is not available in this runtime. Nothing reached the host.
    Refused(&'static str),
}

impl Outcome {
    pub fn refused(&self) -> bool {
        matches!(self, Self::Refused(_))
    }
}

/// Settings or reminder state that has to be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Persisted {
    Settings,
    Reminders,
}

impl Persisted {
    fn label(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Reminders => "reminders",
        }
    }
}

/// Every outside effect the app may ask for, one narrow method each.
///
/// Implement this to move the boundary; never call a platform API outside an implementation.
pub trait Capabilities {
    /// Opens a meeting link. The only way a browser is ever started.
    fn open_meeting(&self, url: &str, selection: &Selection, urgent: bool) -> JoinPresentation;
    /// Opens a non-meeting URL, such as the new-event page.
    fn open_url(&self, url: &str) -> Outcome;
    /// Registers or clears the login item.
    fn set_login_item(&self, enabled: bool) -> Outcome;
    /// Plays the alert sound.
    fn play_alert(&self) -> Outcome;
    /// Writes one kind of local state.
    fn persist(&self, what: Persisted) -> Outcome;
    /// Posts or removes a reminder notification.
    fn notify(&self, request: Notify) -> Outcome;
    /// Whether the calendar can be reached right now.
    fn network_available(&self) -> bool;
    /// Reads the notification permission.
    fn notification_permission(&self) -> Permission;
}

/// One notification request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notify {
    Post(MeetingNotification),
    Remove(Vec<String>),
}

/// The demo's capabilities: preview services only, so nothing leaves the process.
///
/// # API for the parity and isolation workers
///
/// ```ignore
/// let services = meeting_shield::shell::DemoServices::new();
/// let report = meeting_shield::shell::run(&services, &state, state.effects.clone());
/// report.strips                      // one FallbackState per join, never a None event id
/// report.carried                     // one Carried per effect, with its Outcome
/// services.recorded()                // what a real run would have done
///
/// // The entrypoint's own poll, concrete and preview-bypassing:
/// meeting_shield::shell::poll_demo(&mut state, now);
/// ```
///
/// There is no live adapter in this type: a test cannot reach macOS by naming one. The live
/// adapter is [`crate::production::Services`], which is built only outside a test build.
#[derive(Debug)]
pub struct DemoServices {
    environment: preview::Environment,
    runner: preview::Runner,
    login: preview::LoginItem,
    poster: preview::Poster,
    permission: Permission,
}

impl Default for DemoServices {
    fn default() -> Self {
        Self {
            environment: preview::Environment::default(),
            runner: preview::Runner::default(),
            login: preview::LoginItem::default(),
            poster: preview::Poster::default(),
            permission: Permission::Allowed,
        }
    }
}

impl DemoServices {
    pub fn new() -> Self {
        Self::default()
    }

    /// The same preview services, reporting `permission` as the system's answer.
    ///
    /// A denied or unavailable permission is the only way to exercise the fail-closed path
    /// without a real notification centre.
    pub fn with_permission(permission: Permission) -> Self {
        Self {
            poster: preview::Poster::with_permission(permission),
            permission,
            ..Self::default()
        }
    }

    /// The join recorder: what a real launch would have done.
    pub fn recorder(&self) -> &preview::Recorder {
        self.environment.recorder()
    }

    /// Every recorded action across all four preview services.
    pub fn recorded(&self) -> Vec<String> {
        let mut events = self.environment.recorder().events();
        events.extend(self.runner.recorder().events());
        events.extend(self.login.recorder().events());
        events.extend(self.poster.recorder().events());
        events
    }
}

impl Capabilities for DemoServices {
    fn open_meeting(&self, url: &str, selection: &Selection, urgent: bool) -> JoinPresentation {
        browser::present(&self.environment, url, selection, urgent)
    }

    fn open_url(&self, url: &str) -> Outcome {
        // Recorded as a refused host open: the demo does not ask macOS to open anything.
        let _ = url;
        Outcome::Refused("demo: no host URL opens")
    }

    fn set_login_item(&self, enabled: bool) -> Outcome {
        let _ = self.login.set_enabled(enabled);
        Outcome::Done
    }

    fn play_alert(&self) -> Outcome {
        let _ = sound::play_alert(&self.runner);
        Outcome::Done
    }

    fn persist(&self, what: Persisted) -> Outcome {
        let _ = what.label();
        Outcome::Refused("demo: local state is not written")
    }

    fn notify(&self, request: Notify) -> Outcome {
        match request {
            Notify::Post(notification) => {
                // Fail closed on a permission that does not allow a banner: ask nothing.
                if !self.permission.is_allowed() {
                    return Outcome::Refused("notifications are not allowed");
                }
                match self.poster.post(&notification) {
                    true => Outcome::Done,
                    false => Outcome::Refused("demo: notification not posted"),
                }
            }
            Notify::Remove(ids) => {
                self.poster.remove(&ids);
                Outcome::Done
            }
        }
    }

    fn network_available(&self) -> bool {
        false
    }

    fn notification_permission(&self) -> Permission {
        // The reported permission must agree with what the poster does; a `Denied` here would
        // refuse the reminder in one place and accept it in the next.
        self.permission
    }
}

/// One effect and what became of it, in order.
#[derive(Clone, Debug)]
pub struct Carried {
    pub effect: Effect,
    pub outcome: Outcome,
    /// The launch result this effect produced, when the effect was a launch.
    ///
    /// The result sits beside the effect that produced it so a caller pairs them without
    /// guessing from two parallel lists, and never infers identity from the current selection.
    pub strip: Option<FallbackState>,
}

/// The demo poll: advances the clock and drains whatever the reducer queued.
///
/// It takes the concrete [`DemoServices`], never a generic capability, so no live adapter can be
/// substituted here. While a preview is open every queued effect is dropped unexecuted.
///
/// Launch results follow the same rules as production ([`apply_launch_results`]): only a
/// confirmed success acknowledges, and only the occurrence the result names.
///
/// Returns true when a view must repaint.
pub fn poll_demo(state: &mut State, now: chrono::DateTime<chrono::Local>) -> bool {
    let services = DemoServices::new();
    let mut changed = state.advance(now);

    // Presentation mode is the same quiet channel here: the full-screen window goes away and
    // the reminder stays alerting. The demo primes its alert once, so it does not re-present
    // when the mode ends; production owns that transition.
    if state.presentation_mode && state.surface == Surface::Alert {
        state.surface = Surface::Agenda;
        state.effects.push(Effect::Close(Surface::Alert));
        changed = true;
    }

    let queued = state.take_effects();
    let report = run(&services, state, queued);
    let outcomes = apply_launch_results(state, &report);
    let mut repaint = changed || !report.strips.is_empty() || outcomes.changed();

    // An acknowledgement queues its own persistence effect; carry it now.
    let follow_up = state.take_effects();
    if !follow_up.is_empty() {
        repaint |= !run(&services, state, follow_up).carried.is_empty();
    }
    repaint
}

/// Runs every effect against the demo services and returns the strips to show.
pub fn run_demo(state: &State, effects: Vec<Effect>) -> Vec<FallbackState> {
    run_demo_with(&DemoServices::new(), state, effects).strips
}

/// Runs every effect against a given set of demo services.
pub fn run_demo_with(
    services: &DemoServices,
    state: &State,
    effects: Vec<Effect>,
) -> OutcomeReport {
    run(services, state, effects)
}

/// What one effect run produced.
#[derive(Clone, Debug, Default)]
pub struct OutcomeReport {
    pub strips: Vec<FallbackState>,
    pub carried: Vec<Carried>,
}

impl OutcomeReport {
    /// How many strips this run produced.
    pub fn len(&self) -> usize {
        self.strips.len()
    }

    /// True when no join produced a strip.
    pub fn is_empty(&self) -> bool {
        self.strips.is_empty()
    }

    /// The strips, in join order.
    pub fn iter(&self) -> std::slice::Iter<'_, FallbackState> {
        self.strips.iter()
    }
}

/// Iterating a report yields the strips, so `run(..).into_iter()` reads like a list of results.
impl IntoIterator for OutcomeReport {
    type Item = FallbackState;
    type IntoIter = std::vec::IntoIter<FallbackState>;

    fn into_iter(self) -> Self::IntoIter {
        self.strips.into_iter()
    }
}

/// Runs every effect in order, reporting what each one did.
pub fn run(capabilities: &impl Capabilities, state: &State, effects: Vec<Effect>) -> OutcomeReport {
    let mut report = OutcomeReport::default();
    // All entrypoints share this boundary, including effects queued before preview opened.
    if state.preview.is_alert() {
        return report;
    }
    for effect in effects {
        let (outcome, strip) = apply(capabilities, state, effect.clone());
        if let Some(strip) = &strip {
            report.strips.push(strip.clone());
        }
        report.carried.push(Carried {
            effect,
            outcome,
            strip,
        });
    }
    report
}

/// What applying a launch report did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchOutcomes {
    /// Occurrence ids whose launch was confirmed and are therefore acknowledged.
    pub accepted: Vec<String>,
    /// Occurrence ids whose launch did not open. Their reminders stay alerting.
    pub failed: Vec<String>,
}

impl LaunchOutcomes {
    /// True when a reminder, a surface or a status line changed.
    pub fn changed(&self) -> bool {
        !self.accepted.is_empty() || !self.failed.is_empty()
    }
}

/// Applies every launch result to the state, and only there.
///
/// The rules come from the Swift oracle (`ReminderActionTests.failedJoinDoesNotSuppressAnySource`):
///
/// - Only a confirmed success can acknowledge, and [`State::accept_launch`] acknowledges
///   exactly the occurrence the result and its intent name — never the current selection.
/// - A failed urgent launch keeps its alert on screen and reports the reason in the status
///   line; it never adds a fallback strip and never touches a reminder.
/// - A failed retry updates the strip it came from, so one meeting never stacks two strips.
/// - An agenda launch never acknowledges: opening a meeting early is not handling the alert.
pub fn apply_launch_results(state: &mut State, report: &OutcomeReport) -> LaunchOutcomes {
    let mut outcomes = LaunchOutcomes::default();
    for carried in &report.carried {
        let Effect::OpenMeeting {
            intent, event_id, ..
        } = &carried.effect
        else {
            continue;
        };
        let Some(strip) = &carried.strip else {
            continue;
        };
        // A late browser reply must not create an actionable strip for
        // a different version of the same provider id.
        if !intent.is_current(state, event_id) {
            continue;
        }

        if strip.error.is_none() {
            if state.accept_launch(intent) {
                outcomes.accepted.push(event_id.clone());
            }
            // The meeting window itself confirms a clean launch, so a strip appears only when
            // there is something the person should know. A clean retry puts its own strip away.
            let show = match intent {
                LaunchIntent::Join(_) | LaunchIntent::Reopen(_) if !strip.is_warning() => {
                    state.clear_fallback(event_id);
                    false
                }
                LaunchIntent::Join(_) | LaunchIntent::Reopen(_) => {
                    !update_strip(state, event_id, strip)
                }
                LaunchIntent::AgendaAt(_) => strip.is_warning(),
                LaunchIntent::Agenda => false,
            };
            if show {
                state.show_fallback(strip.clone());
            }
            continue;
        }

        outcomes.failed.push(event_id.clone());
        if let Some(detail) = strip.detail() {
            state.warnings.status = Some(detail.to_string());
        }
        // A failed retry keeps its strip on screen with the reason; a failed join keeps the
        // alert and adds no fallback.
        if matches!(intent, LaunchIntent::Reopen(_)) && !update_strip(state, event_id, strip) {
            state.show_fallback(strip.clone());
        }
    }
    outcomes
}

/// Replaces the strip for one occurrence and restarts its ten seconds.
///
/// Returns false when no strip names the occurrence, so the caller can decide whether to add
/// one. The native fallback window owns the same timer; [`crate::state::FallbackAlert::shown_at`]
/// is the state's copy of it.
fn update_strip(state: &mut State, event_id: &str, strip: &FallbackState) -> bool {
    let now = state.now;
    match state
        .fallbacks
        .iter_mut()
        .find(|alert| alert.state.event_id.as_deref() == Some(event_id))
    {
        Some(existing) => {
            existing.state = strip.clone();
            existing.shown_at = now;
            true
        }
        None => false,
    }
}

/// Carries out one effect. Exhaustive by construction: there is no wildcard arm.
fn apply(
    capabilities: &impl Capabilities,
    state: &State,
    effect: Effect,
) -> (Outcome, Option<FallbackState>) {
    match effect {
        Effect::SaveSettings => (capabilities.persist(Persisted::Settings), None),
        Effect::SaveReminders => (capabilities.persist(Persisted::Reminders), None),
        Effect::SetLaunchAtLogin(on) => (capabilities.set_login_item(on), None),
        Effect::PlayAlertSound { .. } => (capabilities.play_alert(), None),
        // The native host alone opens System Settings. Demo and preview runs
        // must never route this through a browser or request authorization.
        Effect::OpenNotificationSettings => (Outcome::Done, None),
        Effect::OpenMeeting {
            event_id,
            url,
            browser,
            profile,
            urgent,
            intent,
        } => {
            if !intent.is_current(state, &event_id) {
                return (Outcome::Refused("meeting changed or ended"), None);
            }
            let strip = open_meeting(
                capabilities,
                &event_id,
                url.as_deref(),
                browser,
                profile,
                urgent,
            );
            (Outcome::Done, Some(strip))
        }
        Effect::OpenUrl {
            url,
            browser: _,
            profile: _,
        } => (capabilities.open_url(&url), None),
        Effect::OpenEventPage { event_id } => {
            let _ = event_id;
            (Outcome::Done, None)
        }
        Effect::CopyToClipboard(_) => (Outcome::Refused("no clipboard capability"), None),
        Effect::Show(_) | Effect::Close(_) => (Outcome::Done, None),
        Effect::Refresh => {
            if capabilities.network_available() {
                (Outcome::Done, None)
            } else {
                (Outcome::Refused("offline"), None)
            }
        }
        Effect::ImportDesktopJson
        | Effect::Reconnect
        | Effect::ReconnectAccount(_)
        | Effect::CancelConnect
        | Effect::RemoveAccount(_) => (Outcome::Refused("account service unavailable"), None),
        Effect::Schedule { .. } | Effect::Cancel { .. } | Effect::Mute { .. } => {
            (Outcome::Done, None)
        }
        Effect::Log(_) => (Outcome::Done, None),
    }
}

fn open_meeting(
    capabilities: &impl Capabilities,
    event_id: &str,
    url: Option<&str>,
    browser: BrowserKind,
    profile: Option<String>,
    urgent: bool,
) -> FallbackState {
    let Some(url) = url else {
        return FallbackState {
            event_id: Some(event_id.to_string()),
            opened_in: String::new(),
            warning: None,
            error: Some("This meeting has no link. Open the calendar event instead.".to_string()),
        };
    };
    let selection = Selection {
        browser: native_browser(browser),
        profile_id: profile,
    };
    let presentation = capabilities.open_meeting(url, &selection, urgent);
    FallbackState {
        event_id: Some(event_id.to_string()),
        opened_in: presentation.opened_in.clone(),
        warning: presentation.warning.clone(),
        error: presentation.is_failure().then(|| {
            presentation
                .detail()
                .unwrap_or("The link did not open.")
                .to_string()
        }),
    }
}

/// True when a join is urgent: it came from an alert or a fallback strip.
pub fn is_urgent(state: &State) -> bool {
    matches!(
        state.surface,
        crate::state::Surface::Alert | crate::state::Surface::Fallback
    )
}

fn native_browser(browser: BrowserKind) -> Browser {
    match browser {
        BrowserKind::SystemDefault => Browser::SystemDefault,
        BrowserKind::Safari => Browser::Safari,
        BrowserKind::Chrome => Browser::Chrome,
        BrowserKind::Arc => Browser::Arc,
        BrowserKind::Chromium => Browser::Chromium,
    }
}

/// Notification delivery is not yet requested by any effect; the capability exists so the
/// boundary is complete and a test can prove it is wired.
pub fn post_reminder(
    capabilities: &impl Capabilities,
    notification: MeetingNotification,
) -> Outcome {
    capabilities.notify(Notify::Post(notification))
}

/// Reads the permission through the same boundary.
pub fn permission(capabilities: &impl Capabilities) -> Permission {
    capabilities.notification_permission()
}

/// Prefix of every reminder notification id.
///
/// The id is stable per occurrence, so posting a reminder twice replaces the banner instead of
/// stacking two, and removing it by id cannot touch another meeting's notification.
pub const NOTIFICATION_PREFIX: &str = "meeting-shield.reminder.";

/// What one notification pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotificationSync {
    /// Meeting ids whose reminder was posted in this pass.
    pub posted: Vec<String>,
    /// Meeting ids whose reminder was removed in this pass.
    pub removed: Vec<String>,
    /// Due meeting ids this pass did not deliver.
    ///
    /// A meeting that needs a banner and did not get one is listed here, so a caller can say
    /// what is missing instead of assuming silence means quiet. A full-screen alert that shows
    /// the meeting counts as delivered, so it is not listed.
    pub undelivered: Vec<String>,
    /// True when the pass ran and could have delivered.
    ///
    /// A pass during a preview does not run, so a caller must not read [`Self::refused`] as
    /// "notifications are off" from a preview poll.
    pub ran: bool,
    /// Why a due reminder was not delivered, when one should have been.
    pub refused: Option<&'static str>,
}

impl NotificationSync {
    /// True when the pass changed what macOS shows.
    pub fn changed(&self) -> bool {
        !self.posted.is_empty() || !self.removed.is_empty()
    }
}

/// Keeps the system's notifications in step with the engine's due list.
///
/// This is the only path from a reminder to a banner. The engine decides what is due; exactly
/// one channel shows each due meeting:
///
/// - `quiet` (presentation mode or the wake grace, Swift
///   `ReminderPresentationDecision.deliverNotifications`): a banner is the only channel, so
///   each due meeting gets one.
/// - Otherwise the full-screen overlay is the channel. The host shows it for a due reminder
///   whatever primary window is open, so a due meeting gets no banner — no duplicate — and a
///   banner posted during an earlier quiet pass is removed.
///
/// Banners for meetings that are handled, snoozed, over or now shown by the window are removed
/// by id. A preview is inert. A permission that does not allow a banner fails closed: nothing
/// is posted and nothing is removed, every due meeting that needed a banner is listed in
/// [`NotificationSync::undelivered`], and the caller's memory of those banners is dropped so a
/// regrant delivers again.
///
/// `posted` is the session's memory of what it delivered. The caller owns it because it must
/// outlive one poll and [`State`] is cloned for views.
///
/// A banner carries no link, calendar name, room or description: it is visible on a lock
/// screen, and Swift's `notificationBody(for:)` carries only the start time and what the person
/// can do.
pub fn sync_notifications(
    capabilities: &impl Capabilities,
    state: &State,
    posted: &mut std::collections::BTreeSet<String>,
    quiet: bool,
) -> NotificationSync {
    if state.preview.is_alert() {
        return NotificationSync::default();
    }

    // The host shows the full-screen overlay for a due reminder in ordinary mode, whatever
    // primary window is open, so the overlay alone is the channel: a banner would duplicate it.
    let needed = if quiet { state.due() } else { Vec::new() };

    let mut report = NotificationSync {
        ran: true,
        ..NotificationSync::default()
    };

    let permission = capabilities.notification_permission();
    if !permission.is_allowed() {
        // Fail closed: the permission governs posting and removing alike.
        report.undelivered = needed.iter().map(|event| event.id.clone()).collect();
        // A revoked permission means the system may have dropped what it delivered. Forget
        // those banners, so a regrant delivers again instead of trusting a stale memory; the
        // stable id makes a repeat replace the banner rather than stack one.
        for id in &report.undelivered {
            posted.remove(id);
        }
        if quiet || !posted.is_empty() {
            report.refused = Some(refusal(permission));
        }
        return report;
    }

    // Remove every banner that is no longer wanted: its meeting is handled, or the window now
    // shows it.
    let keep: std::collections::BTreeSet<&str> =
        needed.iter().map(|event| event.id.as_str()).collect();
    let stale: Vec<String> = posted
        .iter()
        .filter(|id| !keep.contains(id.as_str()))
        .cloned()
        .collect();
    if !stale.is_empty() {
        let ids: Vec<String> = stale
            .iter()
            .map(|id| format!("{NOTIFICATION_PREFIX}{id}"))
            .collect();
        if capabilities.notify(Notify::Remove(ids)) == Outcome::Done {
            for id in stale {
                posted.remove(&id);
                report.removed.push(id);
            }
        } else if report.refused.is_none() {
            report.refused = Some("macOS refused to remove a reminder notification.");
        }
    }

    // Provisional delivery may only reach Notification Center. Still submit it,
    // but keep the private in-app reminder visible until a banner is reliable.
    if quiet && permission == Permission::Provisional {
        report.undelivered = needed.iter().map(|event| event.id.clone()).collect();
        report.refused = Some("Notifications use quiet delivery and may not appear onscreen.");
    }
    // Post exactly the reminders no window shows.
    for event in needed {
        if posted.contains(&event.id) {
            continue;
        }
        let notification = reminder_notification(state, event);
        if capabilities.notify(Notify::Post(notification)) == Outcome::Done {
            posted.insert(event.id.clone());
            report.posted.push(event.id.clone());
        } else {
            if permission != Permission::Provisional {
                report.undelivered.push(event.id.clone());
            }
            if report.refused.is_none() {
                report.refused = Some("macOS refused the reminder notification.");
            }
        }
    }

    report
}

/// Why a reminder cannot be delivered under `permission`.
fn refusal(permission: Permission) -> &'static str {
    match permission {
        Permission::Denied => "Notifications are turned off for Meeting Shield in System Settings.",
        Permission::NotDetermined => "Meeting Shield is not allowed to show notifications yet.",
        Permission::Unavailable => "Notifications are currently unavailable.",
        // The caller only asks when the permission is not allowed.
        Permission::Allowed | Permission::Provisional => {
            "Notifications are not available for this copy of the app."
        }
    }
}

/// The banner one due meeting raises.
///
/// Swift `notificationBody(for:)` carries the start time and the one action that matters, and
/// nothing else: a banner sits on a lock screen, so it never names a link, a calendar, a room or
/// a description. The event title is the banner title, as in Swift's `MeetingNotification`.
fn reminder_notification(state: &State, event: &crate::state::Event) -> MeetingNotification {
    let time = event.start.format("%H:%M").to_string();
    let body = if event.has_link() {
        format!("Beginnt um {time}. Jetzt beitreten.")
    } else {
        format!("Beginnt um {time}. Termin öffnen.")
    };
    MeetingNotification::new(
        format!("{NOTIFICATION_PREFIX}{}", event.id),
        event.title.clone(),
    )
    .body(body)
    .sound(state.settings.sound_enabled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Action, BrowserKind};

    #[test]
    fn every_browser_kind_has_a_native_browser() {
        for kind in BrowserKind::ALL {
            let native = native_browser(kind);
            assert_eq!(native.supports_profiles(), kind.supports_profiles());
            assert_eq!(native.bundle_id(), kind.bundle_id());
        }
    }

    #[test]
    fn an_alert_join_is_urgent_and_an_agenda_join_is_not() {
        let mut state = crate::demo::state();
        state.surface = crate::state::Surface::Alert;
        assert!(is_urgent(&state));
        state.surface = crate::state::Surface::Agenda;
        assert!(!is_urgent(&state));
    }

    #[test]
    fn notification_settings_never_opens_a_url_or_requests_permission_in_demo() {
        let mut state = crate::demo::state();
        state.effects.clear();
        state.dispatch(Action::OpenNotificationSettings);
        let effects = state.take_effects();
        assert_eq!(effects, [Effect::OpenNotificationSettings]);
        let services = DemoServices::new();
        let report = run_demo_with(&services, &state, effects);
        assert_eq!(report.carried.len(), 1);
        assert!(services.recorded().is_empty());
        assert!(report.strips.is_empty());
    }

    #[test]
    fn every_effect_is_carried_and_none_reaches_the_host() {
        let state = crate::demo::state();
        let capabilities = DemoServices::new();

        // One of every effect variant: the exhaustive match and this list must agree.
        let effects = vec![
            Effect::SaveSettings,
            Effect::SaveReminders,
            Effect::SetLaunchAtLogin(true),
            Effect::PlayAlertSound { urgent: false },
            Effect::OpenNotificationSettings,
            Effect::OpenMeeting {
                intent: LaunchIntent::Join(Box::new(state.events[0].clone())),
                event_id: "standup-2026-09-14".to_string(),
                url: Some("https://meet.google.com/abc-defg-hij".to_string()),
                browser: BrowserKind::Chrome,
                profile: Some("profile-work".to_string()),
                urgent: true,
            },
            Effect::OpenUrl {
                url: "https://calendar.google.com/".to_string(),
                browser: BrowserKind::SystemDefault,
                profile: None,
            },
            Effect::OpenEventPage {
                event_id: "standup-2026-09-14".to_string(),
            },
            Effect::CopyToClipboard("summary".to_string()),
            Effect::Show(crate::state::Surface::Alert),
            Effect::Close(crate::state::Surface::Alert),
            Effect::Refresh,
            Effect::ImportDesktopJson,
            Effect::Reconnect,
            Effect::ReconnectAccount("synthetic".into()),
            Effect::CancelConnect,
            Effect::RemoveAccount("synthetic".into()),
            Effect::Schedule {
                event_id: "standup-2026-09-14".to_string(),
                seconds: 30,
            },
            Effect::Cancel {
                event_id: "standup-2026-09-14".to_string(),
            },
            Effect::Mute {
                event_id: "standup-2026-09-14".to_string(),
            },
            Effect::Log("diagnostic"),
        ];

        let mut preview = crate::demo::state();
        preview.preview = crate::state::Preview::Alert;
        let blocked = run_demo_with(&capabilities, &preview, effects.clone());
        assert!(blocked.carried.is_empty() && blocked.strips.is_empty());
        assert!(capabilities.recorded().is_empty());
        let report = run(&capabilities, &state, effects.clone());
        assert_eq!(
            report.carried.len(),
            effects.len(),
            "every effect is carried"
        );
        assert_eq!(report.strips.len(), 1, "one join, one strip");

        let strip = &report.strips[0];
        assert_eq!(
            strip.event_id.as_deref(),
            Some("standup-2026-09-14"),
            "a join always names its meeting"
        );

        // Nothing left the process: the recorder shows only preview events.
        let recorded = capabilities.recorded();
        assert!(
            recorded
                .iter()
                .all(|event| !event.contains("/usr/bin/open") && !event.contains("SMAppService")),
            "no host program ran: {recorded:?}"
        );
    }

    #[test]
    fn a_refusing_capability_fails_closed() {
        let state = crate::demo::state();
        let capabilities = DemoServices::new();
        let report = run(&capabilities, &state, vec![Effect::SaveSettings]);
        assert!(
            report.carried[0].outcome.refused(),
            "the demo refuses to write local state"
        );
        assert!(report.strips.is_empty());
    }

    #[test]
    fn a_join_without_a_link_says_so_and_keeps_the_meeting() {
        let state = crate::demo::state();
        let capabilities = DemoServices::new();
        let report = run(
            &capabilities,
            &state,
            vec![Effect::OpenMeeting {
                intent: LaunchIntent::Join(Box::new(state.events[2].clone())),
                event_id: "one-on-one-2026-09-14".to_string(),
                url: None,
                browser: BrowserKind::SystemDefault,
                profile: None,
                urgent: true,
            }],
        );
        let strip = &report.strips[0];
        assert_eq!(strip.event_id.as_deref(), Some("one-on-one-2026-09-14"));
        assert!(
            strip.error.is_some(),
            "the strip explains why nothing opened"
        );
    }

    #[test]
    fn urgency_travels_from_the_action_not_from_the_surface() {
        let mut state = crate::demo::state();
        state.surface = crate::state::Surface::Agenda;
        // A strip-driven reopen is urgent even after the surface moved on.
        state.show_fallback(crate::demo::fallback());
        state.dispatch(Action::FallbackOpenAgainAt(0));
        let urgent = state.effects.iter().any(|effect| {
            matches!(
                effect,
                Effect::OpenMeeting { urgent: true, event_id, .. }
                    if event_id == "standup-2026-09-14"
            )
        });
        assert!(
            urgent,
            "the reopen names its meeting and stays urgent: {:?}",
            state.effects
        );
    }

    // ---- Notification sync -------------------------------------------------------------

    use crate::native::notifications::Permission;
    use std::collections::BTreeSet;

    #[test]
    fn each_due_meeting_is_posted_once_and_removed_when_handled() {
        let mut state = crate::demo::state();
        let services = DemoServices::new();
        let mut posted = BTreeSet::new();

        let first = sync_notifications(&services, &state, &mut posted, true);
        assert!(first.ran);
        assert_eq!(first.refused, None);
        assert_eq!(
            first.posted,
            state
                .due()
                .iter()
                .map(|event| event.id.clone())
                .collect::<Vec<_>>(),
            "one banner per due meeting"
        );

        // Nothing changed, so nothing is posted again.
        let second = sync_notifications(&services, &state, &mut posted, true);
        assert!(second.posted.is_empty() && second.removed.is_empty());

        // Dismissing one meeting removes only its banner.
        let handled = state.alert.reminders[0].event.id.clone();
        state.dispatch(Action::SelectAlert(0));
        state.dispatch(Action::RequestDismiss);
        state.dispatch(Action::ConfirmDismiss);
        let third = sync_notifications(&services, &state, &mut posted, true);
        assert_eq!(third.removed, std::slice::from_ref(&handled));
        assert!(!posted.contains(&handled));
        assert!(state.due().iter().all(|event| event.id != handled));
    }

    #[test]
    fn a_denied_permission_fails_closed_and_names_the_reason() {
        let state = crate::demo::state();
        let services = DemoServices::with_permission(Permission::Denied);
        let mut posted = BTreeSet::new();

        let report = sync_notifications(&services, &state, &mut posted, true);

        assert!(report.ran);
        assert_eq!(
            report.refused,
            Some("Notifications are turned off for Meeting Shield in System Settings.")
        );
        assert!(report.posted.is_empty());
        assert!(posted.is_empty());
        assert!(
            !services
                .recorded()
                .iter()
                .any(|line| line.starts_with("post ")),
            "a denied permission must not reach the poster: {:?}",
            services.recorded()
        );
    }

    #[test]
    fn a_preview_posts_and_removes_nothing() {
        let mut state = crate::demo::state();
        state.preview = crate::state::Preview::Alert;
        let services = DemoServices::new();
        let mut posted = BTreeSet::new();

        let report = sync_notifications(&services, &state, &mut posted, true);

        assert!(!report.ran);
        assert!(report.refused.is_none());
        assert!(posted.is_empty());
        assert!(
            services.recorded().is_empty(),
            "a preview reached a service"
        );
    }

    /// A capability whose permission and poster a test can change between passes.
    struct SwitchableBanners {
        inner: DemoServices,
        permission: std::sync::Arc<std::sync::Mutex<Permission>>,
        refuse_posts: std::sync::Arc<std::sync::Mutex<bool>>,
        posts: std::sync::Arc<std::sync::Mutex<usize>>,
    }

    impl SwitchableBanners {
        fn new() -> Self {
            Self {
                inner: DemoServices::new(),
                permission: std::sync::Arc::new(std::sync::Mutex::new(Permission::Allowed)),
                refuse_posts: std::sync::Arc::new(std::sync::Mutex::new(false)),
                posts: std::sync::Arc::new(std::sync::Mutex::new(0)),
            }
        }

        fn refuse_posts(self, refuse: bool) -> Self {
            *self
                .refuse_posts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = refuse;
            self
        }

        fn set_permission(&self, permission: Permission) {
            *self
                .permission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = permission;
        }

        fn posts(&self) -> usize {
            *self
                .posts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
    }

    impl Capabilities for SwitchableBanners {
        fn open_meeting(&self, url: &str, selection: &Selection, urgent: bool) -> JoinPresentation {
            self.inner.open_meeting(url, selection, urgent)
        }

        fn open_url(&self, url: &str) -> Outcome {
            self.inner.open_url(url)
        }

        fn set_login_item(&self, enabled: bool) -> Outcome {
            self.inner.set_login_item(enabled)
        }

        fn play_alert(&self) -> Outcome {
            self.inner.play_alert()
        }

        fn persist(&self, what: Persisted) -> Outcome {
            self.inner.persist(what)
        }

        fn notify(&self, request: Notify) -> Outcome {
            if *self
                .refuse_posts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                if matches!(request, Notify::Post(_)) {
                    *self
                        .posts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
                }
                return Outcome::Refused("synthetic banner refusal");
            }
            if matches!(request, Notify::Post(_)) {
                *self
                    .posts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            }
            self.inner.notify(request)
        }

        fn network_available(&self) -> bool {
            self.inner.network_available()
        }

        fn notification_permission(&self) -> Permission {
            *self
                .permission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
    }

    /// The demo state with its alert window showing, ready for one notification pass.
    fn alerting_state() -> State {
        let state = crate::demo::state();
        assert!(!state.due().is_empty(), "the demo has due reminders");
        state
    }

    #[test]
    fn a_full_screen_alert_sends_no_duplicate_banner() {
        let state = alerting_state();
        assert_eq!(state.surface, Surface::Alert);
        let services = DemoServices::new();
        let mut posted = BTreeSet::new();

        let report = sync_notifications(&services, &state, &mut posted, false);

        assert!(report.ran);
        assert!(
            report.posted.is_empty(),
            "the window already shows them: {:?}",
            report.posted
        );
        assert!(
            report.undelivered.is_empty(),
            "a shown reminder is delivered: {:?}",
            report.undelivered
        );
        assert!(
            !services
                .recorded()
                .iter()
                .any(|line| line.starts_with("post ")),
            "no banner was posted: {:?}",
            services.recorded()
        );
    }

    #[test]
    fn switching_from_quiet_to_full_screen_removes_the_banners() {
        let state = alerting_state();
        let services = DemoServices::new();
        let mut posted = BTreeSet::new();

        let quiet = sync_notifications(&services, &state, &mut posted, true);
        assert_eq!(quiet.posted.len(), state.due().len());
        assert!(quiet.undelivered.is_empty());

        let full = sync_notifications(&services, &state, &mut posted, false);

        let mut removed = full.removed.clone();
        let mut quiet_posted = quiet.posted.clone();
        removed.sort();
        quiet_posted.sort();
        assert_eq!(
            removed, quiet_posted,
            "the window replaces the banners, so they are removed"
        );
        assert!(posted.is_empty(), "no banner is left behind: {posted:?}");
        assert!(full.posted.is_empty(), "and none is posted again");
        assert!(
            services
                .recorded()
                .iter()
                .any(|line| line.starts_with("remove ")),
            "the removal reached the poster: {:?}",
            services.recorded()
        );
    }

    #[test]
    fn a_nonquiet_overlay_is_not_duplicated_by_a_banner() {
        // The host shows the full-screen overlay independently of which primary window is
        // open, so a Settings or Agenda window must not add a banner for a meeting the overlay
        // already shows.
        for surface in [Surface::Settings, Surface::Agenda] {
            let mut state = alerting_state();
            state.surface = surface;
            let services = DemoServices::new();
            let mut posted = BTreeSet::new();

            let report = sync_notifications(&services, &state, &mut posted, false);

            assert!(
                report.posted.is_empty(),
                "{surface:?} duplicated the overlay: {:?}",
                report.posted
            );
            assert!(
                report.undelivered.is_empty(),
                "the overlay delivers them: {:?}",
                report.undelivered
            );
            assert!(
                !services
                    .recorded()
                    .iter()
                    .any(|line| line.starts_with("post ")),
                "{surface:?} posted a banner: {:?}",
                services.recorded()
            );
        }
    }

    #[test]
    fn a_revoked_permission_forgets_the_banners_so_a_regrant_delivers() {
        let state = alerting_state();
        let services = SwitchableBanners::new();
        let mut posted = BTreeSet::new();

        let granted = sync_notifications(&services, &state, &mut posted, true);
        assert_eq!(granted.posted.len(), state.due().len());

        services.set_permission(Permission::Denied);
        let revoked = sync_notifications(&services, &state, &mut posted, true);
        assert!(revoked.posted.is_empty());
        assert_eq!(revoked.undelivered.len(), state.due().len());
        assert!(
            posted.is_empty(),
            "a revoked permission forgets the banners it can no longer vouch for: {posted:?}"
        );

        services.set_permission(Permission::Allowed);
        let regranted = sync_notifications(&services, &state, &mut posted, true);
        assert_eq!(
            regranted.posted.len(),
            state.due().len(),
            "a regrant delivers again"
        );
    }

    #[test]
    fn a_denied_permission_reports_every_undelivered_reminder() {
        let state = alerting_state();
        let services = DemoServices::with_permission(Permission::Denied);
        let mut posted = BTreeSet::new();

        let report = sync_notifications(&services, &state, &mut posted, true);

        assert!(report.ran);
        assert_eq!(
            report.undelivered,
            state
                .due()
                .iter()
                .map(|event| event.id.clone())
                .collect::<Vec<_>>(),
            "every reminder that needed a banner is reported"
        );
        assert!(report.posted.is_empty());
        assert!(report.refused.is_some(), "the reason is carried");
        assert!(
            !services
                .recorded()
                .iter()
                .any(|line| line.starts_with("post ")),
            "a denied permission asks the poster for nothing"
        );
    }

    #[test]
    fn a_refused_banner_is_reported_undelivered() {
        let state = alerting_state();
        let services = SwitchableBanners::new().refuse_posts(true);
        let mut posted = BTreeSet::new();

        let report = sync_notifications(&services, &state, &mut posted, true);

        assert_eq!(
            report.undelivered,
            state
                .due()
                .iter()
                .map(|event| event.id.clone())
                .collect::<Vec<_>>(),
            "a refusal is not silence"
        );
        assert!(report.posted.is_empty());
        assert!(posted.is_empty());
        assert!(report.refused.is_some());
        assert_eq!(services.posts(), state.due().len(), "each post was refused");
    }

    #[test]
    fn a_reminder_banner_is_private_and_follows_the_sound_setting() {
        let mut state = crate::demo::state();
        state.settings.sound_enabled = true;
        let event = state.due()[0].clone();
        let time = event.start.format("%H:%M").to_string();

        let shown = reminder_notification(&state, &event);
        assert_eq!(
            shown.id,
            format!("{NOTIFICATION_PREFIX}{}", event.id),
            "a stable id lets a repeat replace the banner"
        );
        assert_eq!(shown.title, event.title, "the banner names the meeting");
        assert_eq!(
            shown.body,
            format!("Beginnt um {time}. Jetzt beitreten."),
            "the body carries the time and the action in German, as Swift does"
        );
        assert!(shown.sound, "sound follows the alert-sound setting");

        // Privacy: a lock-screen banner carries no link and no calendar name.
        let calendar = state.calendar_name(&event);
        assert!(
            !shown.body.contains(&calendar),
            "the calendar name leaked: {}",
            shown.body
        );
        for link in &event.links {
            assert!(
                !shown.body.contains(&link.url),
                "the meeting link leaked: {}",
                shown.body
            );
        }

        // A meeting without a link says what to do instead.
        let linkless = state
            .events
            .iter()
            .find(|candidate| candidate.links.is_empty())
            .cloned()
            .expect("the demo has a meeting without a link");
        let without = reminder_notification(&state, &linkless);
        assert!(
            without.body.ends_with("Termin öffnen."),
            "a linkless banner says what to do in German: {}",
            without.body
        );

        state.settings.sound_enabled = false;
        assert!(!reminder_notification(&state, &event).sound);
    }

    // ---- Launch outcomes ---------------------------------------------------------------
    //
    // Swift `Tests/ReminderActionTests.swift` (`failedJoinDoesNotSuppressAnySource`): a join
    // that does not open leaves every reminder alerting and writes no reminder state. The
    // acknowledgement follows a confirmed success and is bound to the occurrence the launch
    // was for, never to the current selection.

    #[test]
    fn unbound_agenda_requests_cannot_open_meetings_or_block_calendar_navigation() {
        let mut state = crate::demo::state();
        let mut effects = state.dispatch(Action::OpenEvent(state.events[0].id.clone()));
        let Effect::OpenMeeting { intent, .. } = &mut effects[0] else {
            panic!("expected an agenda meeting");
        };
        *intent = LaunchIntent::Agenda;
        effects.extend(state.dispatch(Action::OpenNewEvent));
        let services = DemoServices::new();
        let report = run(&services, &state, effects);
        assert!(services.recorded().is_empty());
        assert!(report.strips.is_empty());
        assert_eq!(report.carried.len(), 2);
        assert!(report.carried[0].outcome.refused());
        assert!(
            matches!(&report.carried[1].effect, Effect::OpenUrl { url, .. }
            if url == "https://calendar.google.com/calendar/render?action=TEMPLATE")
        );
        assert!(matches!(
            report.carried[1].outcome,
            Outcome::Refused("demo: no host URL opens")
        ));
    }

    #[test]
    fn agenda_click_rechecks_before_open_and_before_applying_a_late_result() {
        for expired in [false, true] {
            let mut state = crate::demo::state();
            state.settings.ask_on_browser_failure = true;
            state.settings.browser.browser = BrowserKind::SystemDefault;
            state.settings.browser.profile = None;
            let event = &mut state.events[0];
            event.start += chrono::Duration::hours(2);
            event.end += chrono::Duration::hours(2);
            let id = event.id.clone();
            state.refresh();
            assert!(!state.derived.due.contains(&id));
            let effects = state.dispatch(Action::OpenEvent(id.clone()));
            let services = DemoServices::new();
            let mut report = run(&services, &state, effects.clone());
            assert!(!services.recorded().is_empty());
            assert!(report.strips[0].error.is_none());
            assert!(!apply_launch_results(&mut state, &report).changed());

            if expired {
                state.now = state.events[0].end;
            } else {
                // A replacement may reuse both provider ID and conference URL.
                state.events[0].start += chrono::Duration::minutes(1);
            }
            let services = DemoServices::new();
            let stale = run(&services, &state, effects);
            assert!(
                services.recorded().is_empty(),
                "stale agenda open, expired={expired}"
            );
            assert!(stale.strips.is_empty());
            assert!(stale.carried[0].outcome.refused());

            let carried = &mut report.carried[0];
            let strip = carried.strip.as_mut().unwrap();
            strip.error = Some("late failure".into());
            state.browser_result(&carried.effect, strip);
            assert!(state.warnings.browser_failure.is_none());
            let status = state.warnings.status.clone();
            assert!(!apply_launch_results(&mut state, &report).changed());
            assert_eq!(state.warnings.status, status);
            let strip = report.carried[0].strip.as_mut().unwrap();
            strip.error = None;
            strip.warning = Some("late warning".into());
            apply_launch_results(&mut state, &report);
            assert!(state.fallbacks.is_empty());
        }
    }

    #[test]
    fn queued_join_and_reopen_recheck_the_occurrence_before_browser_access() {
        for action in [Action::Join, Action::FallbackOpenAgain] {
            let mut state = crate::demo::state();
            state.show_fallback(crate::demo::fallback());
            let effects = state.dispatch(action);
            let id = effects
                .iter()
                .find_map(|effect| match effect {
                    Effect::OpenMeeting { event_id, .. } => Some(event_id.clone()),
                    _ => None,
                })
                .expect("fixture queues a meeting");
            let services = DemoServices::new();
            let current = run(&services, &state, effects.clone());
            assert_eq!(current.strips.len(), 1);
            assert!(!services.recorded().is_empty());

            let now = state.now;
            state.now = state.event(&id).unwrap().end;
            let expired = DemoServices::new();
            assert!(run(&expired, &state, effects.clone()).strips.is_empty());
            assert!(expired.recorded().is_empty());
            assert!(!apply_launch_results(&mut state, &current).changed());
            state.now = now;

            state
                .events
                .iter_mut()
                .find(|e| e.id == id)
                .unwrap()
                .links
                .clear();
            let services = DemoServices::new();
            let stale = run(&services, &state, effects);
            assert!(
                services.recorded().is_empty(),
                "stale browser call for {id}"
            );
            assert!(stale.strips.is_empty());
            assert!(stale.carried.iter().any(|c| c.outcome.refused()));
            assert!(!apply_launch_results(&mut state, &stale).changed());
            assert!(!apply_launch_results(&mut state, &current).changed());
        }
    }

    #[test]
    fn a_queued_join_acknowledges_nothing_and_persists_nothing() {
        let mut state = crate::demo::state();
        let before: Vec<String> = state.alerting().iter().map(|e| e.id.clone()).collect();
        assert!(before.len() >= 2, "the demo has overlapping reminders");

        let effects = state.dispatch(Action::Join);

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::OpenMeeting { urgent: true, .. })),
            "the join queues an urgent launch: {effects:?}"
        );
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::SaveReminders)),
            "a join must not persist an acknowledgement before the launch succeeds: {effects:?}"
        );
        let after: Vec<String> = state.alerting().iter().map(|e| e.id.clone()).collect();
        assert_eq!(
            after, before,
            "the join acknowledged before any launch result existed"
        );
    }

    #[test]
    fn every_join_result_carries_its_own_occurrence() {
        let mut state = crate::demo::state();
        // The selection points at another meeting: a result must not be read from it.
        state.alert.selected = 1;
        let capabilities = DemoServices::new();

        let report = run(
            &capabilities,
            &state,
            vec![
                Effect::OpenMeeting {
                    intent: LaunchIntent::Join(Box::new(state.events[0].clone())),
                    event_id: state.events[0].id.clone(),
                    url: Some(state.events[0].link().unwrap().url.clone()),
                    browser: BrowserKind::SystemDefault,
                    profile: None,
                    urgent: true,
                },
                Effect::OpenMeeting {
                    intent: LaunchIntent::Join(Box::new(state.events[2].clone())),
                    event_id: state.events[2].id.clone(),
                    url: None,
                    browser: BrowserKind::SystemDefault,
                    profile: None,
                    urgent: true,
                },
            ],
        );

        assert_eq!(report.strips.len(), 2, "one result per launch");
        assert_eq!(
            report.strips[0].event_id.as_ref(),
            Some(&state.events[0].id)
        );
        assert!(
            report.strips[0].error.is_none(),
            "the first launch opened: {:?}",
            report.strips[0]
        );
        assert_eq!(
            report.strips[1].event_id.as_ref(),
            Some(&state.events[2].id)
        );
        assert!(
            report.strips[1].error.is_some(),
            "a meeting without a link is a visible failure, not a success"
        );
    }

    #[test]
    fn an_urgent_profile_fallback_is_a_success_and_a_refusal_is_not() {
        let state = crate::demo::state();
        let capabilities = DemoServices::new();

        // The chosen profile is gone; an urgent launch opens the browser's default profile and
        // says so. That still opened the meeting.
        let report = run(
            &capabilities,
            &state,
            vec![Effect::OpenMeeting {
                intent: LaunchIntent::Join(Box::new(state.events[0].clone())),
                event_id: state.events[0].id.clone(),
                url: Some(state.events[0].link().unwrap().url.clone()),
                browser: BrowserKind::Chrome,
                profile: Some("profile-deleted".to_string()),
                urgent: true,
            }],
        );
        let fallback = &report.strips[0];
        assert!(fallback.error.is_none(), "a warning is not a failure");
        assert!(
            fallback.warning.is_some(),
            "the profile fallback is visible: {fallback:?}"
        );

        // A refused launch is not a success, however calm its copy.
        let report = run(
            &capabilities,
            &state,
            vec![Effect::OpenMeeting {
                intent: LaunchIntent::Join(Box::new(state.events[2].clone())),
                event_id: state.events[2].id.clone(),
                url: None,
                browser: BrowserKind::Chrome,
                profile: None,
                urgent: true,
            }],
        );
        assert!(report.strips[0].error.is_some());
    }
}
