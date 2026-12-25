//! Session-only calendar diagnostics. Only closed, non-identifying fields may leave this module.

use crate::state::{Account, State};
use chrono::{DateTime, Local};
use shield_engine::sync::Failure;
use std::{collections::BTreeMap, fmt};

#[derive(Clone, Default)]
pub struct Diagnostics {
    accounts: BTreeMap<String, Refresh>,
    steps: BTreeMap<Step, Option<crate::google::Error>>,
    logging: bool,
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
        #[cfg(all(target_os = "macos", not(test)))]
        if self.logging && (new.failure.is_some() || old.failure.is_some() || old.success.is_none())
        {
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

struct Cause {
    code: &'static str,
    label: &'static str,
    step: &'static str,
}

fn cause(failure: Failure) -> Cause {
    use Failure::*;
    let (code, label, step) = match failure {
        Configuration => (
            "configuration",
            "Google-Konfiguration fehlerhaft",
            "Desktop-Client prüfen",
        ),
        Reconnect => (
            "reconnect",
            "Anmeldung abgelaufen",
            "Konto erneut verbinden",
        ),
        Storage => (
            "storage",
            "Zugriff auf Schlüsselbund fehlgeschlagen",
            "Schlüsselbund prüfen",
        ),
        Offline => ("offline", "Offline", "Internetverbindung prüfen"),
        Network => ("network", "Netzwerkfehler", "Verbindung prüfen"),
        Timeout => ("timeout", "Zeitüberschreitung", "Verbindung prüfen"),
        RateLimited
        | Http {
            rate_limited: true, ..
        }
        | Http { status: 429, .. } => (
            "rate_limit",
            "Anfragelimit erreicht",
            "Automatischen Versuch abwarten",
        ),
        Unavailable
        | Http {
            status: 408 | 425 | 500..=599,
            ..
        } => (
            "unavailable",
            "Dienst nicht verfügbar",
            "Später erneut versuchen",
        ),
        Http { status: 401, .. } => (
            "reconnect",
            "Anmeldung abgelaufen",
            "Konto erneut verbinden",
        ),
        Http { status: 403, .. } => ("forbidden", "Zugriff verweigert", "Kalenderrechte prüfen"),
        Http { .. } => ("http", "Anfrage fehlgeschlagen", "Kalenderzugriff prüfen"),
        InvalidResponse => (
            "invalid_response",
            "Ungültige Antwort",
            "Erneut aktualisieren",
        ),
        Pagination => (
            "pagination",
            "Unvollständige Antwort",
            "Erneut aktualisieren",
        ),
        Conflict => ("conflict", "Kontokonflikt", "Kontozuordnung prüfen"),
        InvalidWindow => (
            "invalid_window",
            "Ungültiger Zeitraum",
            "Datum und Uhrzeit prüfen",
        ),
    };
    Cause { code, label, step }
}

impl Refresh {
    fn http(self) -> Option<u16> {
        match self.failure {
            Some(Failure::Http {
                status: status @ 100..=599,
                ..
            }) => Some(status),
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
    let mut lines = vec![refresh.success.and_then(local_time).map_or_else(
        || "Zuletzt erfolgreich: Noch nie".into(),
        |time| format!("Zuletzt erfolgreich: {}", time.format("%d.%m.%Y %H:%M")),
    )];
    if let Some(failure) = refresh.failure {
        let cause = cause(failure);
        let http = refresh
            .http()
            .map_or_else(String::new, |n| format!(" · HTTP {n}"));
        lines.push(format!("{}{http}", cause.label));
        let retry = refresh
            .retry
            .and_then(local_time)
            .map_or_else(String::new, |time| {
                format!(" · Nächster Versuch: {}", time.format("%H:%M"))
            });
        lines.push(format!("{}{retry}", cause.step));
    }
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
        assert_eq!(
            account_lines(&state, &first),
            ["Zuletzt erfolgreich: Noch nie"]
        );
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
        assert!(text.contains("HTTP 429") && text.contains("Versuch"));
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
        let lines = account_lines(&state, marker).join("\n");
        assert!(lines.contains("Konfiguration") && !lines.contains("verbinden"));
        state
            .diagnostics
            .record(marker, None, Some(Failure::Reconnect), 2, None);
        assert!(
            account_lines(&state, marker)
                .join("\n")
                .contains("verbinden")
        );
    }
}
