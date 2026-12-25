//! Public export boundary only. No provider, filesystem, or network access.

use meeting_shield::state::{FallbackState, HealthLevel};
use meeting_shield::{demo, diagnostics};

#[test]
fn anonymous_report_excludes_private_state_even_on_failure() {
    let mut state = demo::normal_agenda();
    state.accounts.truncate(1);
    state.calendars.truncate(1);
    state.events.truncate(1);

    // Keep references consistent so a report walking selected accounts, their calendars,
    // reminders, or the failed launch sees the same synthetic occurrence.
    let account = &mut state.accounts[0];
    account.id = "canaryAccountId".into();
    account.display_name = "canaryAccountName".into();
    account.email = "canaryEmail@canaryDomain.invalid".into();
    let calendar = &mut state.calendars[0];
    calendar.id = "canaryCalendarId".into();
    calendar.account_id.clone_from(&account.id);
    calendar.display_name = "canaryCalendarName".into();
    let event = &mut state.events[0];
    event.account_id.clone_from(&account.id);
    event.calendar_id.clone_from(&calendar.id);
    event.id = "canaryOccurrenceId".into();
    event.ical_uid = Some("canaryUid@example.invalid".into());
    event.recurring_event_id = Some("canarySeriesId".into());
    event.original_start = Some(event.start.timestamp());
    event.title = "canaryMeetingTitle".into();
    event.room = Some("canaryRoom".into());
    event.links[0].url = "https://canaryHost.invalid/canaryJoin?ref=canaryQuery".into();

    let settings = &mut state.settings;
    settings.google_client_id = "canaryClientId.apps.googleusercontent.com".into();
    settings.google_client_ids = vec![settings.google_client_id.clone()];
    settings.google_account_clients = vec![(account.id.clone(), settings.google_client_id.clone())];
    settings.account_nicknames = vec![(account.id.clone(), "canaryNickname".into())];
    settings.calendar_aliases = vec![(calendar.id.clone(), "canaryAlias".into())];
    settings.profiles[0].id = "canaryProfileId".into();
    settings.profiles[0].display_name = "canaryProfileName".into();
    settings.browser.profile = Some(settings.profiles[0].id.clone());
    state.refresh();
    assert!(
        state
            .alerting()
            .iter()
            .any(|e| e.id == "canaryOccurrenceId")
    );
    assert!(state.settings.selected_profile().is_some());

    state.health.level = HealthLevel::Partial;
    state.health.title = "canaryHealth".into();
    state.health.coverage = "canaryCoverage".into();
    state.health.schedule = "canarySchedule".into();
    state.warnings.status = Some("canaryRawError\n/Users/canaryOwner/canaryFile.json".into());
    state.warnings.notification = Some("canaryNotification".into());
    state.warnings.oauth_import = Some("canaryImport".into());
    state.show_fallback(FallbackState {
        event_id: Some(state.events[0].id.clone()),
        opened_in: "canaryBrowser".into(),
        warning: Some("canaryLaunchWarning".into()),
        error: Some("canaryLaunchError".into()),
    });

    let report: String = diagnostics::report(&state);
    assert!(!report.trim().is_empty(), "expected a diagnostic report");
    // Match partial disclosures (e.g. just a URL host or a basename) and case folding.
    // Never echo a potentially sensitive report into CI output.
    let lower = report.to_ascii_lowercase();
    for forbidden in [
        "canary",
        "https://",
        "/users/",
        "apps.googleusercontent.com",
    ] {
        assert!(
            !lower.contains(forbidden),
            "private fragment in report: {forbidden}"
        );
    }
}
