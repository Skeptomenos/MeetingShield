//! Read-only refresh. Jobs own their inputs; only the coordinator commits results.
use crate::calendar::{GoogleCalendarSummary, NormalizedEvent};
use crate::preferences::{Preferences, VisibilityWindow};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub mod cache;
pub mod google;
pub mod timing;
pub use cache::{Snapshot, SyncCache};
pub use google::{Request, Transport};
pub use timing::Health;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub display_name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub start: i64,
    pub end: i64,
}

/// Closed categories only: provider text never crosses this boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthFailure {
    InvalidRequest,
    /// Request context only; this does not establish why Google rejected it.
    InvalidRequestWithoutSecret,
    Malformed,
    MissingScope,
    MissingField,
    Rejected,
    TooLarge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalendarFailure {
    Page,
    Identity,
    Fields,
    Date,
    EmptyCatalogue,
}

/// Why one account's refresh did not produce a snapshot.
///
/// The classes a host shows a person must tell apart are separate values: a peer
/// that answered carries its exact [`Failure::Http`] status, a transport that never
/// answered is [`Failure::Timeout`], [`Failure::Network`] or [`Failure::Offline`],
/// and a local problem is [`Failure::Configuration`], [`Failure::Reconnect`] or
/// [`Failure::Storage`]. A caller can classify without a second inspection of the
/// response, and never has to guess a status from a coarse class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    OAuth {
        status: Option<u16>,
        reason: OAuthFailure,
    },
    CalendarPayload {
        status: Option<u16>,
        events: bool,
    },
    /// The parser receives a body only. Never infer a successful HTTP status.
    CalendarData {
        events: bool,
        reason: CalendarFailure,
    },
    /// No route to the peer. The request never left this machine or found no network.
    Offline,
    /// The peer could not serve the read. Kept for callers that predate [`Failure::Http`].
    Unavailable,
    /// The peer asked to slow down. Kept for callers that predate [`Failure::Http`].
    RateLimited,
    InvalidResponse,
    Pagination,
    Conflict,
    InvalidWindow,
    /// The client configuration cannot be used: a missing or malformed client id,
    /// secret or redirect. Nothing was sent, and a retry cannot succeed.
    Configuration,
    /// The account's stored grant is no longer usable. Only a new sign-in helps.
    Reconnect,
    /// A local store could not be read or written: the cache, or the credential store.
    /// The read may have succeeded, but its result could not be kept.
    Storage,
    /// The peer answered nothing inside the request bound.
    Timeout,
    /// The request failed in transit for another reason: a reset connection, name
    /// resolution, a TLS refusal or a truncated body.
    Network,
    /// The peer answered with an HTTP error status other than 401.
    ///
    /// `status` is the status exactly as received and `rate_limited` says whether the
    /// answer is Google's rate limit (429, or a 403 carrying a quota reason), so a host
    /// can report the answer and choose its next action without re-reading the body.
    /// A 401 is not this variant: it is a retryable authentication answer.
    Http {
        status: u16,
        rate_limited: bool,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Inputs {
    accounts: BTreeMap<String, Account>,
    selection: Option<BTreeSet<String>>,
    visibility: VisibilityWindow,
}

impl Inputs {
    fn new(accounts: &[Account], prefs: &Preferences) -> Result<Self, Failure> {
        let mut enabled = BTreeMap::new();
        for account in accounts {
            if !prefs.is_account_enabled(&account.id) {
                continue;
            }
            if account.id.is_empty()
                || enabled
                    .insert(account.id.clone(), account.clone())
                    .is_some()
            {
                return Err(Failure::Conflict);
            }
        }
        Ok(Self {
            accounts: enabled,
            selection: prefs
                .has_explicit_calendar_selection()
                .then(|| prefs.selected_calendar_ids().clone()),
            visibility: prefs.visibility_window.clone(),
        })
    }

    fn selected(&self, calendar: &GoogleCalendarSummary) -> bool {
        self.selection
            .as_ref()
            .map_or(calendar.is_selected, |ids| ids.contains(&calendar.id))
    }
}

/// Move this value off the UI thread. It has no access to the coordinator's cache.
#[must_use]
pub struct Job {
    generation: Arc<()>,
    inputs: Inputs,
    window: Window,
}

struct Fetch {
    calendars: Vec<GoogleCalendarSummary>,
    events: Result<Vec<NormalizedEvent>, Failure>,
}

/// Opaque, single-use result. It cannot be constructed by a transport.
#[must_use]
pub struct Completed {
    generation: Arc<()>,
    window: Window,
    accounts: BTreeMap<String, Result<Fetch, Failure>>,
}

impl Job {
    pub fn run(self, transport: &mut dyn Transport) -> Completed {
        let mut results = BTreeMap::new();
        for account in self.inputs.accounts.values() {
            let result = google::calendars(transport, account).and_then(|calendars| {
                // No catalogue is not evidence that the person deselected every calendar.
                if calendars.is_empty() {
                    return Err(Failure::CalendarData {
                        events: false,
                        reason: CalendarFailure::EmptyCatalogue,
                    });
                }
                let events = calendars
                    .iter()
                    .filter(|calendar| self.inputs.selected(calendar))
                    .try_fold(Vec::new(), |mut events, calendar| {
                        events.extend(google::events(transport, calendar, self.window)?);
                        Ok(events)
                    });
                Ok(Fetch { calendars, events })
            });
            results.insert(account.id.clone(), result);
        }
        Completed {
            generation: self.generation,
            window: self.window,
            accounts: results,
        }
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Running {
        generation: Arc<()>,
        pending: Pending,
    },
}

#[derive(Clone, Copy)]
enum Pending {
    None,
    Refresh,
    Replace,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Disposition {
    Applied,
    Stale,
}

#[must_use]
pub struct Completion {
    pub disposition: Disposition,
    pub next: Option<Job>,
    pub scheduling_error: Option<Failure>,
}

pub struct AccountStatus {
    pub health: Health,
    pub failure: Option<Failure>,
    /// Consecutive failed refreshes for this account, as the coordinator counts them.
    ///
    /// `0` means the last attempt or the last fetch succeeded. The count belongs to one
    /// account and is cleared by that account's own success, never by another account's;
    /// it is the same number that decides [`Health::Stale`] at
    /// [`timing::FAILURE_STALE_THRESHOLD`].
    pub failure_count: u32,
    pub fetched_at: Option<i64>,
    pub coverage_complete: bool,
}

#[derive(Default)]
pub struct View {
    pub calendars: Vec<GoogleCalendarSummary>,
    pub events: Vec<NormalizedEvent>,
    pub accounts: BTreeMap<String, AccountStatus>,
    pub persistence_failed: bool,
}

impl View {
    pub fn degraded(&self) -> bool {
        self.persistence_failed
            || self.accounts.values().any(|status| {
                status.failure.is_some()
                    || status.health != Health::Fresh
                    || !status.coverage_complete
            })
    }

    pub fn provider_defaults(&self) -> BTreeSet<String> {
        self.calendars
            .iter()
            .filter(|c| c.is_selected)
            .map(|c| c.id.clone())
            .collect()
    }
}

#[derive(Default)]
pub struct Coordinator {
    phase: Phase,
    inputs: Inputs,
    cache: SyncCache,
    failures: BTreeMap<String, (Failure, u32)>,
    catalogs: BTreeMap<String, Vec<GoogleCalendarSummary>>,
    persistence_failed: bool,
    next_refresh: Option<i64>,
}

impl Coordinator {
    pub fn new(cache: SyncCache) -> Self {
        Self {
            cache,
            ..Self::default()
        }
    }

    pub fn cache(&self) -> &SyncCache {
        &self.cache
    }

    pub fn next_refresh_at(&self) -> Option<i64> {
        self.next_refresh
    }

    pub fn save(&mut self, path: &std::path::Path) -> Result<(), crate::storage::StorageError> {
        let result = self.cache.save(path);
        self.persistence_failed = result.is_err();
        result
    }

    /// Drop every account outside `keep`: its snapshot, catalogue and failure count.
    ///
    /// A caller that owns several coordinators over one merged cache file uses this to
    /// retire exactly one client's accounts without touching another client's data. The
    /// running generation is left alone, so a result still in flight is either applied
    /// for an account that survived or rejected with the account it named.
    pub fn retain_accounts(&mut self, keep: &BTreeSet<String>) {
        self.cache.retain_accounts(keep);
        self.catalogs.retain(|id, _| keep.contains(id));
        self.failures.retain(|id, _| keep.contains(id));
    }

    /// Cancel or replace the provider. Late results cannot commit, even if the
    /// next request has identical inputs. A new request may start immediately.
    pub fn cancel(&mut self) {
        self.phase = Phase::Idle;
        self.next_refresh = None;
    }

    /// Call on launch, timer, wake, manual refresh and changes to fetch inputs.
    /// Supply the complete account inventory. `None` means one followup is queued.
    pub fn request(
        &mut self,
        accounts: &[Account],
        prefs: &Preferences,
        now: i64,
    ) -> Result<Option<Job>, Failure> {
        let inputs = Inputs::new(accounts, prefs)?;
        let window =
            timing::protective_window(now, &inputs.visibility).ok_or(Failure::InvalidWindow)?;
        let changed = self.inputs != inputs;
        self.inputs = inputs;
        let enabled = self.inputs.accounts.keys().cloned().collect();
        self.cache.retain_accounts(&enabled);
        self.catalogs.retain(|id, _| enabled.contains(id));
        self.failures.retain(|id, _| enabled.contains(id));
        self.next_refresh = Some(timing::next_refresh_at(now));
        match &mut self.phase {
            Phase::Idle => Ok(Some(self.begin(window))),
            Phase::Running { pending, .. } => {
                *pending = if changed || matches!(pending, Pending::Replace) {
                    Pending::Replace
                } else {
                    Pending::Refresh
                };
                Ok(None)
            }
        }
    }

    fn begin(&mut self, window: Window) -> Job {
        let generation = Arc::new(());
        self.phase = Phase::Running {
            generation: generation.clone(),
            pending: Pending::None,
        };
        Job {
            generation,
            inputs: self.inputs.clone(),
            window,
        }
    }

    /// Apply a completed generation once. Publish `view(now)` before executing `next`.
    pub fn finish(&mut self, completed: Completed, now: i64) -> Completion {
        let mut result = Completion {
            disposition: Disposition::Stale,
            next: None,
            scheduling_error: None,
        };
        let Phase::Running {
            generation,
            pending,
        } = &self.phase
        else {
            return result;
        };
        if !Arc::ptr_eq(generation, &completed.generation) {
            return result;
        }
        let pending = *pending;
        if !matches!(pending, Pending::Replace) {
            for (id, fetched) in completed.accounts {
                let events = fetched.and_then(|fetch| {
                    self.catalogs.insert(id.clone(), fetch.calendars.clone());
                    // The catalogue is authoritative even when event pagination fails.
                    // A reduced permission must also survive the next cache reload.
                    if fetch.events.is_err() {
                        if let Some(mut prior) = self.cache.get(&id).cloned() {
                            prior.covered.retain(|key| {
                                fetch.calendars.iter().any(|calendar| {
                                    calendar.id == *key
                                        && calendar.account == id
                                        && self.inputs.selected(calendar)
                                        && !matches!(
                                            calendar.access_role.as_deref(),
                                            Some("none" | "freeBusyReader")
                                        )
                                })
                            });
                            prior
                                .events
                                .retain(|event| prior.covered.contains(&event.calendar));
                            prior.calendars = fetch.calendars.clone();
                            self.cache.insert(id.clone(), prior);
                        }
                    }
                    fetch.events.map(|events| Snapshot {
                        covered: fetch
                            .calendars
                            .iter()
                            .filter(|calendar| self.inputs.selected(calendar))
                            .map(|calendar| calendar.id.clone())
                            .collect(),
                        calendars: fetch.calendars,
                        events,
                        fetched_at: now,
                        window: completed.window,
                    })
                });
                match events {
                    Ok(snapshot) => {
                        self.failures.remove(&id);
                        self.cache.insert(id, snapshot);
                    }
                    Err(error) => {
                        let count = self
                            .failures
                            .get(&id)
                            .map_or(1, |(_, count)| count.saturating_add(1));
                        self.failures.insert(id, (error, count));
                    }
                }
            }
            result.disposition = Disposition::Applied;
        }
        self.phase = Phase::Idle;
        if let Pending::Refresh | Pending::Replace = pending {
            self.next_refresh = Some(timing::next_refresh_at(now));
            match timing::protective_window(now, &self.inputs.visibility) {
                Some(window) => result.next = Some(self.begin(window)),
                None => result.scheduling_error = Some(Failure::InvalidWindow),
            }
        }
        result
    }

    /// Recompute age even while a refresh is held. A failed account never
    /// borrows another account's fetch time or selection.
    pub fn view(&self, now: i64) -> View {
        let mut view = View {
            persistence_failed: self.persistence_failed,
            ..View::default()
        };
        for id in self.inputs.accounts.keys() {
            let stored = self.cache.get(id);
            let catalog = self
                .catalogs
                .get(id)
                .or_else(|| stored.map(|s| &s.calendars));
            let mut selected = BTreeSet::new();
            if let Some(calendars) = catalog {
                for calendar in calendars {
                    if self.inputs.selected(calendar) {
                        selected.insert(calendar.id.clone());
                    }
                    view.calendars.push(calendar.clone());
                }
            }
            let (failure, count) = self
                .failures
                .get(id)
                .map_or((None, 0), |(error, count)| (Some(*error), *count));
            let fetched_at = stored.map(|s| s.fetched_at);
            let mut prefs = Preferences::default();
            prefs.select_calendars(selected.clone());
            let window = timing::protective_window(now, &self.inputs.visibility);
            let usable = stored.and_then(|s| cache::fallback(s, id, &prefs, window?, now));
            let prefix = format!("{id}::");
            let unresolved = self.inputs.selection.as_ref().is_some_and(|requested| {
                requested
                    .iter()
                    .any(|key| key.starts_with(&prefix) && !selected.contains(key))
            });
            let coverage_complete = !unresolved
                && stored.is_some_and(|snapshot| !snapshot.calendars.is_empty())
                && (selected.is_empty()
                    || usable
                        .as_ref()
                        .is_some_and(|s| selected.is_subset(&s.covered)));
            if let Some(snapshot) = usable {
                view.events.extend(snapshot.events);
            }
            view.accounts.insert(
                id.clone(),
                AccountStatus {
                    health: timing::health(now, fetched_at, count),
                    failure,
                    failure_count: count,
                    fetched_at,
                    coverage_complete,
                },
            );
        }
        view.events.sort_by_key(|event| event.start);
        view
    }
}
