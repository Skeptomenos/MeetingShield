//! Session-only calendar diagnostics. Only closed, non-identifying fields may leave this module.

use crate::state::{Account, State};
use chrono::{DateTime, Local};
use shield_engine::sync::{CalendarFailure, Failure, OAuthFailure};
use std::{collections::BTreeMap, fmt};

#[derive(Clone, Default)]
pub struct Diagnostics {
    accounts: BTreeMap<String, Refresh>,
    steps: BTreeMap<Step, Option<crate::google::Error>>,
    logging: bool,
    #[cfg(test)]
    refresh_logs: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    ClientRecovery,
    Authentication,
}

fn step_fields(step: Step, error: Option<crate::google::Error>) -> String {
    use crate::google::Error;
    let operation = match step {
        Step::ClientRecovery => "client_recovery",
        Step::Authentication => "authentication",
    };
    let result = match error {
        None => "ok",
        Some(Error::Configuration) => "configuration",
        Some(Error::Cancelled) => "cancelled",
        Some(Error::Timeout) => "timeout",
        Some(Error::Browser) => "browser",
        Some(Error::Callback) => "callback",
        Some(Error::Denied) => "denied",
        Some(Error::Network) => "network",
        Some(Error::InvalidResponse) => "invalid_response",
        Some(Error::AccountMismatch) => "account_mismatch",
        Some(Error::Storage) => "storage",
        Some(Error::Reconnect) => "reconnect",
        Some(Error::Busy) => "busy",
        Some(Error::Conflict) => "conflict",
    };
    format!("event={operation} result={result}")
}

impl fmt::Debug for Diagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Diagnostics")
            .field("count", &self.accounts.len())
            .finish()
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Refresh {
    success: Option<i64>,
    failure: Option<Failure>,
    failures: u32,
    retry: Option<i64>,
}

impl Diagnostics {
    /// Only the live entry point opts in. Demos and injected sessions stay silent.
    pub fn enable_logging(&mut self) {
        self.logging = true;
    }

    pub fn step(&mut self, step: Step, error: Option<crate::google::Error>) {
        self.steps.insert(step, error);
        #[cfg(all(target_os = "macos", not(test)))]
        if self.logging {
            write_log(&step_fields(step, error), error.is_some());
        }
    }

    pub fn last_success(&self, id: &str) -> Option<i64> {
        self.accounts.get(id)?.success
    }

    pub fn failure(&self, id: &str) -> Option<Failure> {
        self.accounts.get(id)?.failure
    }

    pub(crate) fn retain_accounts(&mut self, accounts: &[Account]) -> bool {
        let before = self.accounts.len();
        self.accounts
            .retain(|id, _| accounts.iter().any(|a| a.enabled && a.id == *id));
        self.accounts.len() != before
    }

    /// `fetched_at` is the accepted snapshot timestamp, never a failed attempt's time.
    pub fn record(
        &mut self,
        id: &str,
        fetched_at: Option<i64>,
        failure: Option<Failure>,
        failure_count: u32,
        next_retry: Option<i64>,
    ) -> bool {
        let old = self.accounts.get(id).copied().unwrap_or_default();
        let new = Refresh {
            success: fetched_at.or(old.success),
            failure,
            failures: if failure.is_some() { failure_count } else { 0 },
            retry: failure.and(next_retry),
        };
        if old == new {
            return false;
        }
        self.accounts.insert(id.to_owned(), new);
        // Retry scheduling and attempt counts change the report, not the diagnosis.
        // Compare only this account's typed outcome, including HTTP status and reason.
        if self.logging
            && (new.failure != old.failure
                || (old.success.is_none() && new.success.is_some() && new.failure.is_none()))
        {
            #[cfg(test)]
            self.refresh_logs.push(new.fields());
            #[cfg(all(target_os = "macos", not(test)))]
            write_log(&new.fields(), new.failure.is_some());
        }
        true
    }
}

#[cfg(all(target_os = "macos", not(test)))]
fn write_log(message: &str, failed: bool) {
    static LOG: std::sync::OnceLock<oslog::OsLog> = std::sync::OnceLock::new();
    let log =
        LOG.get_or_init(|| oslog::OsLog::new("com.skeptomenos.meetingshield.rune", "calendar"));
    if failed {
        log.error(message);
    } else {
        log.info(message);
    }
}

/// What the person can do about a failure. The account row turns it into one button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remedy {
    /// Import the Google client's JSON file again.
    RenewClient,
    /// Sign in to this account again.
    Reconnect,
    /// Nothing to press: the text names the check, or the app retries by itself.
    None,
}

struct Cause {
    /// Log and export only. Technical detail never reaches the settings text.
    code: &'static str,
    /// One short German sentence, or two when the person must check something outside the app.
    text: &'static str,
    remedy: Remedy,
}

fn cause(failure: Failure) -> Cause {
    use Failure::*;
    const UNREADABLE: &str = "Google-Antwort nicht lesbar.";
    const REFUSED: &str = "Google lehnt die Zugangsdaten ab.";
    const EXPIRED: &str = "Anmeldung abgelaufen.";
    let (code, text, remedy) = match failure {
        OAuth { reason, .. } => match reason {
            OAuthFailure::InvalidRequest => ("oauth_invalid_request", REFUSED, Remedy::RenewClient),
            OAuthFailure::InvalidRequestWithoutSecret => (
                "oauth_invalid_request_without_secret",
                "Zugangsdaten fehlen.",
                Remedy::RenewClient,
            ),
            OAuthFailure::Rejected => ("oauth_rejected", REFUSED, Remedy::RenewClient),
            OAuthFailure::MissingScope => (
                "oauth_missing_scope",
                "Kalenderzugriff fehlt.",
                Remedy::Reconnect,
            ),
            OAuthFailure::Malformed => ("oauth_malformed", UNREADABLE, Remedy::None),
            OAuthFailure::MissingField => ("oauth_missing_field", UNREADABLE, Remedy::None),
            OAuthFailure::TooLarge => ("oauth_too_large", UNREADABLE, Remedy::None),
        },
        CalendarPayload { events: true, .. } => ("events_payload", UNREADABLE, Remedy::None),
        CalendarPayload { events: false, .. } => {
            ("calendar_list_payload", UNREADABLE, Remedy::None)
        }
        CalendarData { events, reason } => {
            let code = match (events, reason) {
                (true, CalendarFailure::Page) => "events_page",
                (false, CalendarFailure::Page) => "calendar_list_page",
                (true, CalendarFailure::Identity) => "events_identity",
                (false, CalendarFailure::Identity) => "calendar_list_identity",
                (true, CalendarFailure::Fields) => "events_fields",
                (false, CalendarFailure::Fields) => "calendar_list_fields",
                (_, CalendarFailure::Date) => "events_date",
                (_, CalendarFailure::EmptyCatalogue) => "calendar_list_empty",
            };
            let text = if reason == CalendarFailure::EmptyCatalogue {
                "Keine Kalender gefunden."
            } else {
                UNREADABLE
            };
            (code, text, Remedy::None)
        }
        Configuration => ("configuration", REFUSED, Remedy::RenewClient),
        Reconnect | Http { status: 401, .. } => ("reconnect", EXPIRED, Remedy::Reconnect),
        Storage => (
            "storage",
            "Kein Zugriff auf den Schlüsselbund. Bitte dort prüfen.",
            Remedy::None,
        ),
        Offline => ("offline", "Keine Internetverbindung.", Remedy::None),
        Network => ("network", "Keine Verbindung zu Google.", Remedy::None),
        Timeout => ("timeout", "Google antwortet nicht.", Remedy::None),
        RateLimited
        | Http {
            rate_limited: true, ..
        }
        | Http { status: 429, .. } => (
            "rate_limit",
            "Google begrenzt gerade die Anfragen.",
            Remedy::None,
        ),
        Unavailable
        | Http {
            status: 408 | 425 | 500..=599,
            ..
        } => (
            "unavailable",
            "Google ist gerade nicht erreichbar.",
            Remedy::None,
        ),
        Http { status: 403, .. } => (
            "forbidden",
            "Google verweigert den Zugriff. Bitte Kalenderrechte prüfen.",
            Remedy::None,
        ),
        Http { .. } => ("http", "Google-Anfrage fehlgeschlagen.", Remedy::None),
        InvalidResponse => ("invalid_response", UNREADABLE, Remedy::None),
        Pagination => ("pagination", UNREADABLE, Remedy::None),
        Conflict => (
            "conflict",
            "Konto ist nicht eindeutig zugeordnet.",
            Remedy::None,
        ),
        InvalidWindow => (
            "invalid_window",
            "Bitte Datum und Uhrzeit am Mac prüfen.",
            Remedy::None,
        ),
    };
    Cause { code, text, remedy }
}

/// The one action that resolves this account's current failure.
pub fn remedy(state: &State, account_id: &str) -> Remedy {
    state
        .diagnostics
        .failure(account_id)
        .map_or(Remedy::None, |failure| cause(failure).remedy)
}

impl Refresh {
    fn http(self) -> Option<u16> {
        match self.failure {
            Some(
                Failure::Http {
                    status: status @ 100..=599,
                    ..
                }
                | Failure::OAuth {
                    status: Some(status @ 100..=599),
                    ..
                }
                | Failure::CalendarPayload {
                    status: Some(status @ 100..=599),
                    ..
                },
            ) => Some(status),
            _ => None,
        }
    }

    // Shared log/export boundary: no account key, raw messages, dates, paths or arbitrary text.
    fn fields(self) -> String {
        let result = match self.failure {
            Some(f) => cause(f).code,
            None if self.success.is_some() => "ok",
            None => "unknown",
        };
        let http = self.http().map_or_else(|| "-".into(), |n| n.to_string());
        format!(
            "event=calendar_refresh result={result} http={http} failures={} retry={}",
            self.failures,
            self.retry.is_some()
        )
    }
}

fn local_time(seconds: i64) -> Option<DateTime<Local>> {
    DateTime::from_timestamp(seconds, 0).map(|time| time.with_timezone(&Local))
}

/// The failure, if any, then the last success. HTTP and OAuth detail stays in the log and export.
pub fn account_lines(state: &State, account_id: &str) -> Vec<String> {
    let Some(account) = state.account(account_id) else {
        return Vec::new();
    };
    if !account.enabled {
        return vec!["Aktualisierung pausiert".into()];
    }
    let refresh = state
        .diagnostics
        .accounts
        .get(account_id)
        .copied()
        .unwrap_or_default();
    let mut lines = Vec::new();
    if let Some(failure) = refresh.failure {
        let cause = cause(failure);
        // A retry time only helps when the person has nothing to do but wait.
        let retry = refresh
            .retry
            .filter(|_| cause.remedy == Remedy::None)
            .and_then(local_time)
            .map_or_else(String::new, |time| {
                format!(" Neuer Versuch um {}.", time.format("%H:%M"))
            });
        lines.push(format!("{}{retry}", cause.text));
    }
    lines.push(refresh.success.and_then(local_time).map_or_else(
        || "Noch nie aktualisiert".into(),
        |time| format!("Zuletzt aktualisiert: {}", time.format("%d.%m.%Y %H:%M")),
    ));
    lines
}

/// Sort by safe content only; neither provider order nor stable account aliases are exported.
pub fn report(state: &State) -> String {
    let mut lines = state
        .accounts
        .iter()
        .filter(|a| a.enabled)
        .map(|a| {
            let refresh = state
                .diagnostics
                .accounts
                .get(&a.id)
                .copied()
                .unwrap_or_default();
            let age = match refresh
                .success
                .map(|t| state.now.timestamp().saturating_sub(t))
            {
                None => "unknown",
                Some(..0) => "clock_skew",
                Some(age) if age < shield_engine::sync::timing::REFRESH_STALE_SECONDS => "recent",
                Some(..3600) => "under_hour",
                Some(_) => "older",
            };
            format!("{} last_success={age}", refresh.fields())
        })
        .collect::<Vec<_>>();
    lines.sort();
    lines.extend(
        state
            .diagnostics
            .steps
            .iter()
            .map(|(&step, &error)| step_fields(step, error)),
    );
    let warnings = &state.warnings;
    format!(
        "Meeting Shield · Diagnose\npersistence_error={} notification_issue={} browser_issue={}\n{}",
        warnings.persistence,
        warnings.notification.is_some(),
        warnings.browser_failure.is_some(),
        lines.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_flips_and_repeated_attempts_update_the_report_without_log_spam() {
        let mut state = crate::demo::state();
        let id = state.accounts[0].id.clone();
        let d = &mut state.diagnostics;
        d.enable_logging();
        for attempt in 1..=120 {
            assert!(d.record(&id, None, Some(Failure::Offline), attempt, None));
            assert!(d.record(
                &id,
                None,
                Some(Failure::Offline),
                attempt,
                Some(60 * i64::from(attempt))
            ));
        }
        assert_eq!(d.refresh_logs.len(), 1);
        assert_eq!(d.accounts[&id].retry, Some(7200));
        assert!(report(&state).contains("result=offline http=- failures=120 retry=true"));
    }

    #[test]
    fn log_transitions_are_independent_per_account_and_reset_on_removal() {
        let mut d = Diagnostics::default();
        d.enable_logging();
        for id in ["first", "second"] {
            d.record(id, None, Some(Failure::Offline), 1, None);
        }
        assert_eq!(d.refresh_logs.len(), 2);
        for status in [502, 503] {
            d.record(
                "first",
                None,
                Some(Failure::Http {
                    status,
                    rate_limited: false,
                }),
                2,
                None,
            );
        }
        assert_eq!(d.refresh_logs.len(), 4);
        d.record("first", Some(100), None, 0, None);
        d.record("first", Some(160), None, 0, None);
        d.record("second", None, Some(Failure::Offline), 2, None);
        assert_eq!(d.refresh_logs.len(), 5);
        assert!(d.refresh_logs[4].contains("result=ok"));
        d.record("first", None, Some(Failure::Offline), 1, None);
        d.retain_accounts(&[]);
        d.record("first", None, Some(Failure::Offline), 1, None);
        assert_eq!(d.refresh_logs.len(), 7);
    }

    #[test]
    fn recovery_and_authentication_expose_only_the_latest_typed_outcome() {
        use crate::google::Error;
        let mut state = State::default();
        state
            .diagnostics
            .step(Step::ClientRecovery, Some(Error::Storage));
        state
            .diagnostics
            .step(Step::Authentication, Some(Error::Denied));
        assert_eq!(
            step_fields(Step::ClientRecovery, Some(Error::Storage)),
            "event=client_recovery result=storage"
        );
        assert!(report(&state).contains("event=authentication result=denied"));
        state.diagnostics.step(Step::Authentication, None);
        let report = report(&state);
        assert!(!report.contains("denied"));
        assert!(report.contains("event=authentication result=ok"));
        assert!(report.contains("event=client_recovery result=storage"));
    }

    #[test]
    fn invalid_request_advice_distinguishes_observation_from_cause() {
        let mut state = crate::demo::state();
        let id = state.accounts[0].id.clone();
        for reason in [
            OAuthFailure::InvalidRequest,
            OAuthFailure::InvalidRequestWithoutSecret,
        ] {
            state.diagnostics.record(
                &id,
                None,
                Some(Failure::OAuth {
                    status: Some(400),
                    reason,
                }),
                1,
                None,
            );
            let lines = account_lines(&state, &id);
            assert_eq!(
                lines[0],
                if reason == OAuthFailure::InvalidRequestWithoutSecret {
                    "Zugangsdaten fehlen."
                } else {
                    "Google lehnt die Zugangsdaten ab."
                }
            );
            assert_eq!(remedy(&state, &id), Remedy::RenewClient);
            assert!(!lines.join(" ").contains("HTTP") && !lines.join(" ").contains("OAuth"));
            assert!(report(&state).contains("http=400"));
        }
    }

    #[test]
    fn failure_stage_and_reason_survive_without_payload_or_unbounded_status() {
        let mut state = crate::demo::state();
        let id = state.accounts[0].id.clone();
        for (failure, code, status) in [
            (
                Failure::OAuth {
                    status: Some(400),
                    reason: OAuthFailure::InvalidRequest,
                },
                "oauth_invalid_request",
                "400",
            ),
            (
                Failure::OAuth {
                    status: Some(200),
                    reason: OAuthFailure::MissingScope,
                },
                "oauth_missing_scope",
                "200",
            ),
            (
                Failure::CalendarPayload {
                    status: Some(200),
                    events: true,
                },
                "events_payload",
                "200",
            ),
            (
                Failure::CalendarPayload {
                    status: Some(65535),
                    events: false,
                },
                "calendar_list_payload",
                "-",
            ),
            (
                Failure::CalendarData {
                    events: true,
                    reason: CalendarFailure::Date,
                },
                "events_date",
                "-",
            ),
        ] {
            state.diagnostics.record(&id, None, Some(failure), 1, None);
            let fields = state.diagnostics.accounts[&id].fields();
            assert!(fields.contains(&format!("result={code} http={status} ")));
            assert!(report(&state).contains(&fields));
            let lines = account_lines(&state, &id).join("\n");
            for technical in ["65535", "HTTP", "OAuth", code] {
                assert!(!lines.contains(technical), "{lines}");
            }
        }
    }

    #[test]
    fn structured_fields_are_closed_and_never_include_times_or_invalid_statuses() {
        for (failure, code, http) in [
            (Failure::Offline, "offline", "-"),
            (Failure::Network, "network", "-"),
            (Failure::Timeout, "timeout", "-"),
            (Failure::Storage, "storage", "-"),
            (Failure::Reconnect, "reconnect", "-"),
            (Failure::Configuration, "configuration", "-"),
            (
                Failure::Http {
                    status: 403,
                    rate_limited: true,
                },
                "rate_limit",
                "403",
            ),
            (
                Failure::Http {
                    status: 403,
                    rate_limited: false,
                },
                "forbidden",
                "403",
            ),
            (
                Failure::Http {
                    status: 503,
                    rate_limited: false,
                },
                "unavailable",
                "503",
            ),
            (
                Failure::Http {
                    status: 65535,
                    rate_limited: false,
                },
                "http",
                "-",
            ),
        ] {
            let refresh = Refresh {
                success: Some(1234567890),
                failure: Some(failure),
                failures: 2,
                retry: Some(1234568000),
            };
            assert_eq!(
                refresh.fields(),
                format!("event=calendar_refresh result={code} http={http} failures=2 retry=true")
            );
        }
    }

    #[test]
    fn pausing_or_removing_an_account_forgets_its_session_evidence() {
        let mut state = crate::demo::state();
        let id = state.accounts[0].id.clone();
        state
            .diagnostics
            .record(&id, Some(99), Some(Failure::Offline), 1, None);
        state.dispatch(crate::state::Action::SetAccountEnabled {
            account: id.clone(),
            enabled: false,
        });
        assert_eq!(state.diagnostics.last_success(&id), None);
        assert!(!report(&state).contains("offline"));
        state.publish_accounts(Vec::new());
        assert!(account_lines(&state, &id).is_empty());
    }

    #[test]
    fn failures_are_account_scoped_and_recovery_clears_the_retry() {
        let mut state = crate::demo::state();
        let first = state.accounts[0].id.clone();
        let second = state.accounts[1].id.clone();
        state.diagnostics = Diagnostics::default();
        assert_eq!(account_lines(&state, &first), ["Noch nie aktualisiert"]);
        let now = state.now.timestamp();
        let d = &mut state.diagnostics;
        d.record(&first, Some(now - 90), None, 0, None);
        d.record(&second, Some(now - 40), None, 0, None);
        let limit = Failure::Http {
            status: 429,
            rate_limited: true,
        };
        assert!(d.record(&first, None, Some(limit), 2, Some(now + 60)));
        assert!(!d.record(&first, None, Some(limit), 2, Some(now + 60)));
        assert_eq!(d.last_success(&first), Some(now - 90));
        assert_eq!(d.last_success(&second), Some(now - 40));
        assert_eq!(d.failure(&second), None);
        let text = account_lines(&state, &first).join("\n");
        assert!(text.contains("begrenzt") && text.contains("Neuer Versuch um"));
        state.diagnostics.record(&first, Some(now), None, 0, None);
        assert_eq!(account_lines(&state, &first).len(), 1);
        assert!(!report(&state).contains("429"));
    }

    #[test]
    fn report_and_debug_ignore_all_free_text_and_order() {
        let mut state = crate::demo::state();
        let marker = "private@example.invalid";
        state.health.title = marker.into();
        state.warnings.status = Some(marker.into());
        state.warnings.notification = Some(marker.into());
        state.events[0].title = marker.into();
        state.accounts[0].id = marker.into();
        state.accounts[0].display_name = marker.into();
        state.calendars[0].display_name = marker.into();
        state.diagnostics.record(
            marker,
            Some(1234567890),
            Some(Failure::Configuration),
            1,
            None,
        );
        let text = report(&state);
        assert!(text.contains("configuration"));
        for forbidden in [marker, "1234567890", "https:", "@", "Designrunde"] {
            assert!(!text.contains(forbidden));
            assert!(!format!("{:?}", state.diagnostics).contains(forbidden));
        }
        state.accounts.reverse();
        assert_eq!(report(&state), text);
        assert_eq!(remedy(&state, marker), Remedy::RenewClient);
        state
            .diagnostics
            .record(marker, None, Some(Failure::Reconnect), 2, None);
        assert_eq!(remedy(&state, marker), Remedy::Reconnect);
        assert!(!account_lines(&state, marker).join(" ").contains(marker));
    }
}
