//! Read-only Google Calendar list and event pages, ported from the Swift
//! `GoogleCalendarProvider` without its session.
//!
//! The Swift actor owned its HTTP session, its OAuth client and the Keychain
//! behind them. This module owns none of that. It takes an injected
//! [`Transport`], which performs one GET and returns the body, and it adds no
//! credential to the request: the `account` field on [`Request`] is the only
//! hint the transport gets, and the transport alone resolves it. Nothing here
//! opens a socket, spawns a process or reads a secret store, so a caller can
//! drive the real parser from a synthetic fixture with no live access.
//!
//! # Public API
//!
//! | Item | Purpose |
//! | --- | --- |
//! | [`Request`] | One read: the account it is for, and the absolute URL to GET. |
//! | [`Transport`] | The single injected side effect: `get(&Request) -> Result<String, Failure>`. |
//! | [`calendars`] | Every `calendarList.list` page for one account, deduplicated and account-scoped. |
//! | [`events`] | Every `events.list` page for one calendar and window. |
//! | [`MAX_PAGES`] | The page bound per fetch, `40`, exactly as Swift's `maxPagesPerFetch`. |
//! | [`MAX_CALENDARS_PER_PAGE`] | The `maxResults` sent to `calendarList.list`, `250`. |
//! | [`MAX_EVENTS_PER_PAGE`] | The `maxResults` sent to `events.list`, `2500`. |
//!
//! # Query parity
//!
//! `calendarList.list` sends `maxResults=250` and `showHidden=true`.
//! `events.list` sends `singleEvents=true`, `orderBy=startTime`, `timeMin` and
//! `timeMax` as UTC RFC 3339 with milliseconds, `showDeleted=true`,
//! `conferenceDataVersion=1` and `maxResults=2500`. A page token, when there is
//! one, is always the last query pair. Both use `https://www.googleapis.com/calendar/v3`
//! and a plain GET with no body, no method override and no extra header.
//!
//! # Pagination rules
//!
//! * A fetch follows `nextPageToken` until the payload has none.
//! * At most [`MAX_PAGES`] requests are made, the same bound the Swift provider
//!   applied. A 40th page that still carries a token fails the fetch.
//! * An empty `nextPageToken` is a failure, not a terminator. Google either
//!   sends no field or a non-empty token; an empty string means the response is
//!   not trustworthy.
//! * A token that repeats within one fetch is a cycle, and fails the fetch.
//!   Tokens are tracked per fetch, so two calendars cannot consume each other's
//!   cursors.
//!
//! # Duplicate rules
//!
//! Google occasionally repeats an item across page boundaries. Two items with
//! the same id and identical content are one item and the repeat is dropped.
//! Two items with the same id and different content are [`Failure::Conflict`]:
//! the fetch cannot decide which copy is current, and guessing would corrupt a
//! later commit. Content comparison is structural, so key order and whitespace
//! in the payload do not matter.
//!
//! # Deliberate deviations from Swift
//!
//! These are typed rather than reproduced, and each carries a test:
//!
//! * Swift threw `invalidResponse` for a page-token cycle, an empty token and
//!   the page bound. Here those three are [`Failure::Pagination`], and a
//!   same-id-different-content duplicate is [`Failure::Conflict`], so a caller
//!   can tell a truncated or cyclic cursor from a corrupt payload.
//! * Swift's `calendarList` returned the calendars it had with
//!   `isComplete: false` when a cursor went wrong, so the app could fall back to
//!   its cache. [`calendars`] fails instead, because its return type has no
//!   completeness flag: a partial list returned as success would be committed
//!   as complete and silently drop calendars. A caller that wants the Swift
//!   behaviour keeps its snapshot on `Err`.
//! * Both endpoints require an `items` array. A malformed page cannot clear a cache.
//!
//! # Scope
//!
//! This module fetches and normalises. It does not select calendars, filter by
//! visibility, apply rules, schedule reminders or persist anything; those live
//! in the rest of the engine. [`events`] returns the events Google sent, in
//! payload order, including cancelled ones, so a caller can apply the rules that
//! need their status.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value};
use url::Url;

use super::{Account, CalendarFailure, Failure, Window};
use crate::calendar::CalendarError;
pub use crate::calendar::{GoogleCalendarSummary, NormalizedEvent};

/// The page bound for one fetch, matching Swift's `maxPagesPerFetch`.
pub const MAX_PAGES: usize = 40;
/// The `maxResults` sent to `calendarList.list`.
pub const MAX_CALENDARS_PER_PAGE: u32 = 250;
/// The `maxResults` sent to `events.list`.
pub const MAX_EVENTS_PER_PAGE: u32 = 2500;

/// The API root both endpoints hang off.
const API_ROOT: &str = "https://www.googleapis.com/calendar/v3";

/// One read-only GET.
///
/// The transport decides what `account` means; this module only fills it in and
/// never inspects credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The account the read is for.
    pub account: String,
    /// The absolute URL to GET.
    pub url: Url,
}

/// The injected side effect: one GET, body or failure.
///
/// A transport must return the response body as UTF-8 text, and must classify
/// its own network, status and rate-limit outcomes into [`Failure`]. Nothing in
/// this module retries, delays or rewrites a transport failure; it is returned
/// to the caller unchanged so one classification exists.
pub trait Transport {
    /// Perform one GET. Called at most [`MAX_PAGES`] times per fetch.
    fn get(&mut self, request: &Request) -> Result<String, Failure>;
}

/// Every calendar of one account.
///
/// Calendar ids are scoped `<account>::<calendar>`, so the same Google calendar
/// in two accounts cannot collide. An empty account id is
/// [`CalendarFailure::Identity`], because scoping would silently produce ids that
/// collide across accounts.
///
/// An empty [`Account::display_name`] falls back to the identity in the payload,
/// which is the Swift `nil` path; the calendar list still works without it.
pub fn calendars(
    transport: &mut dyn Transport,
    account: &Account,
) -> Result<Vec<GoogleCalendarSummary>, Failure> {
    if account.id.is_empty() {
        return Err(data(false, CalendarFailure::Identity));
    }
    let display_name = (!account.display_name.is_empty()).then_some(account.display_name.as_str());
    let mut seen_items = BTreeMap::new();
    let items = read_pages(
        transport,
        &account.id,
        calendar_list_url(None)?,
        false,
        |token| calendar_list_url(Some(token)),
        &mut seen_items,
    )?;
    let body = merged_page(&items);
    crate::calendar::parse_calendar_list(&body, Some(&account.id), display_name)
        .map(|page| page.calendars)
        .map_err(|_| data(false, CalendarFailure::Fields))
}

/// Every event of one calendar inside `window`.
///
/// A window that does not advance fails with [`Failure::InvalidWindow`] before
/// any request. A calendar without an account or source id fails with
/// [`CalendarFailure::Identity`], because the request path would be ambiguous.
///
/// Google does the window and ordering work: `timeMin`, `timeMax` and
/// `orderBy=startTime` are in the query, so this returns the events Google sent,
/// in payload order, with no second filter. Cancelled and multi-day events stay
/// in the result so the caller can apply the rules that need their status.
pub fn events(
    transport: &mut dyn Transport,
    calendar: &GoogleCalendarSummary,
    window: Window,
) -> Result<Vec<NormalizedEvent>, Failure> {
    if window.start >= window.end {
        return Err(Failure::InvalidWindow);
    }
    if calendar.account.is_empty() || calendar.source_calendar_id.is_empty() {
        return Err(data(true, CalendarFailure::Identity));
    }
    let source_id = calendar.source_calendar_id.as_str();
    let mut seen_items = BTreeMap::new();
    let items = read_pages(
        transport,
        &calendar.account,
        events_url(source_id, window, None)?,
        true,
        |token| events_url(source_id, window, Some(token)),
        &mut seen_items,
    )?;
    let body = merged_page(&items);
    crate::calendar::parse_events(&body, &calendar.account, &calendar.id)
        .map(|page| page.events)
        .map_err(|error| {
            data(
                true,
                match error {
                    CalendarError::Decode(_) => CalendarFailure::Fields,
                    CalendarError::InvalidResponse => CalendarFailure::Date,
                },
            )
        })
}

/// The API root both endpoints hang off.
///
/// The constant is a valid absolute URL, so the error arm is unreachable. It is
/// still a failure rather than a panic, and [`Failure::Unavailable`] is the
/// retry-safe class: nothing was read, so a retry cannot lose data.
fn api_root() -> Result<Url, Failure> {
    Url::parse(API_ROOT).map_err(|_| Failure::Unavailable)
}

/// One `calendarList.list` page for `page_token`.
fn calendar_list_url(page_token: Option<&str>) -> Result<Url, Failure> {
    let mut url = api_root()?;
    url.path_segments_mut()
        .map_err(|_| Failure::Unavailable)?
        .extend(["users", "me", "calendarList"]);
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("maxResults", &MAX_CALENDARS_PER_PAGE.to_string());
        query.append_pair("showHidden", "true");
        if let Some(token) = page_token {
            query.append_pair("pageToken", token);
        }
    }
    Ok(url)
}

/// One `events.list` page for `calendar_id` and `page_token`.
fn events_url(calendar_id: &str, window: Window, page_token: Option<&str>) -> Result<Url, Failure> {
    let time_min = iso8601(window.start)?;
    let time_max = iso8601(window.end)?;
    let mut url = api_root()?;
    url.path_segments_mut()
        .map_err(|_| Failure::Unavailable)?
        .extend(["calendars", calendar_id, "events"]);
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("singleEvents", "true");
        query.append_pair("orderBy", "startTime");
        query.append_pair("timeMin", &time_min);
        query.append_pair("timeMax", &time_max);
        query.append_pair("showDeleted", "true");
        query.append_pair("conferenceDataVersion", "1");
        query.append_pair("maxResults", &MAX_EVENTS_PER_PAGE.to_string());
        if let Some(token) = page_token {
            query.append_pair("pageToken", token);
        }
    }
    Ok(url)
}

/// Unix seconds as UTC RFC 3339 with milliseconds, which is what Swift sent.
///
/// A bound outside the representable range is [`Failure::InvalidWindow`]: it
/// cannot be written into the query, so the window it describes is not usable.
fn iso8601(seconds: i64) -> Result<String, Failure> {
    DateTime::<Utc>::from_timestamp(seconds, 0)
        .map(|instant| instant.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .ok_or(Failure::InvalidWindow)
}

/// One decoded page.
///
/// An absent, null or malformed `items` array, and any
/// `nextPageToken` that is not a string, fails to decode.
#[derive(Deserialize)]
struct Page {
    items: Vec<Value>,
    #[serde(default, deserialize_with = "present_string")]
    kind: Option<String>,
    #[serde(default)]
    error: Option<serde::de::IgnoredAny>,
    #[serde(rename = "nextPageToken", default, deserialize_with = "present_string")]
    next_page_token: Option<String>,
}

// Missing metadata is optional. A null cursor cannot certify the last page.
fn present_string<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    String::deserialize(input).map(Some)
}

/// Keep the first copy of every id and reject a conflicting repeat.
///
/// An item without a non-empty string `id` cannot be identified, so it is an
/// [`CalendarFailure::Identity`] rather than a dropped row.
fn take_unique(
    items: Vec<Value>,
    seen: &mut BTreeMap<String, Value>,
    events: bool,
) -> Result<Vec<Value>, Failure> {
    let mut unique = Vec::with_capacity(items.len());
    for item in items {
        let Some(Value::String(id)) = item.get("id") else {
            return Err(data(events, CalendarFailure::Identity));
        };
        if id.trim().is_empty() {
            return Err(data(events, CalendarFailure::Identity));
        }
        match seen.get(id) {
            Some(previous) if previous == &item => continue,
            Some(_) => return Err(Failure::Conflict),
            None => {
                seen.insert(id.clone(), item.clone());
                unique.push(item);
            }
        }
    }
    Ok(unique)
}

/// Re-serialise collected items as one page for the mapper.
fn merged_page(items: &[Value]) -> String {
    let mut page = Map::new();
    page.insert("items".into(), Value::Array(items.to_vec()));
    Value::Object(page).to_string()
}

/// Follow `nextPageToken` from `first` to the last page.
///
/// `next` rebuilds the URL for a token. Errors are [`Failure::Pagination`] for a
/// cycle, an empty token or the page bound, so a caller can tell a bad cursor
/// from a bad payload.
fn read_pages(
    transport: &mut dyn Transport,
    account: &str,
    first: Url,
    events: bool,
    next: impl Fn(&str) -> Result<Url, Failure>,
    seen_items: &mut BTreeMap<String, Value>,
) -> Result<Vec<Value>, Failure> {
    let mut seen_tokens = BTreeSet::new();
    let mut unique = Vec::new();
    let mut url = first;
    let mut pages = 0usize;
    loop {
        if pages >= MAX_PAGES {
            return Err(Failure::Pagination);
        }
        let request = Request {
            account: account.to_string(),
            url,
        };
        let body = transport.get(&request)?;
        // Serde also accepts positional arrays for structs. Only an object from the
        // requested endpoint may certify an empty calendar window.
        if !body.trim_start().starts_with('{') {
            return Err(data(events, CalendarFailure::Page));
        }
        let page =
            serde_json::from_str::<Page>(&body).map_err(|_| data(events, CalendarFailure::Page))?;
        let expected = if events {
            "calendar#events"
        } else {
            "calendar#calendarList"
        };
        if page.error.is_some() || page.kind.as_deref().is_some_and(|kind| kind != expected) {
            return Err(data(events, CalendarFailure::Page));
        }
        unique.extend(take_unique(page.items, seen_items, events)?);
        pages += 1;
        let Some(token) = page.next_page_token else {
            return Ok(unique);
        };
        if token.trim().is_empty() || !seen_tokens.insert(token.clone()) {
            return Err(Failure::Pagination);
        }
        url = next(&token)?;
    }
}

fn data(events: bool, reason: CalendarFailure) -> Failure {
    Failure::CalendarData { events, reason }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// The window used by most tests: 2027-01-15T08:00:00Z for one day.
    const START: i64 = 1_800_000_000;
    const END: i64 = 1_800_086_400;

    /// A transport that replays scripted bodies and records every request.
    struct Scripted {
        responses: VecDeque<Result<String, Failure>>,
        requests: Vec<(String, String)>,
    }

    impl Scripted {
        fn new(responses: Vec<Result<String, Failure>>) -> Self {
            Self {
                responses: responses.into(),
                requests: Vec::new(),
            }
        }

        fn requests(&self) -> &[(String, String)] {
            &self.requests
        }

        fn urls(&self) -> Vec<Url> {
            self.requests
                .iter()
                .map(|(_, url)| Url::parse(url).expect("recorded request url parses"))
                .collect()
        }
    }

    impl Transport for Scripted {
        fn get(&mut self, request: &Request) -> Result<String, Failure> {
            self.requests
                .push((request.account.clone(), request.url.to_string()));
            self.responses
                .pop_front()
                .unwrap_or(Err(Failure::Unavailable))
        }
    }

    fn ok(body: &str) -> Result<String, Failure> {
        Ok(body.to_string())
    }

    fn account() -> Account {
        Account {
            id: "david@example.com".into(),
            display_name: "David".into(),
        }
    }

    fn calendar() -> GoogleCalendarSummary {
        GoogleCalendarSummary {
            id: "david@example.com::work".into(),
            source_calendar_id: "work".into(),
            account: "david@example.com".into(),
            account_display_name: "David".into(),
            display_name: "Work".into(),
            is_primary: true,
            is_selected: true,
            color_hex: None,
            access_role: Some("owner".into()),
        }
    }

    fn window() -> Window {
        Window {
            start: START,
            end: END,
        }
    }

    /// Query pairs, decoded and in wire order.
    fn pairs(url: &Url) -> Vec<(String, String)> {
        url.query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    fn payload(items: &str, next: Option<&str>) -> String {
        match next {
            Some(token) => format!(r#"{{"items":[{items}],"nextPageToken":"{token}"}}"#),
            None => format!(r#"{{"items":[{items}]}}"#),
        }
    }

    fn calendar_item(id: &str, summary: &str) -> String {
        format!(r#"{{"id":"{id}","summary":"{summary}","selected":true}}"#)
    }

    fn event_item(id: &str, summary: &str) -> String {
        format!(
            r#"{{"id":"{id}","summary":"{summary}","description":"Synthetic details","start":{{"dateTime":"2027-01-15T09:00:00Z"}},"end":{{"dateTime":"2027-01-15T09:30:00Z"}}}}"#
        )
    }

    // ---- calendars -------------------------------------------------------

    #[test]
    fn calendar_list_request_is_hidden_and_bounded() {
        let mut transport = Scripted::new(vec![ok(&payload(
            &calendar_item("primary", "Primary"),
            None,
        ))]);
        let calendars = calendars(&mut transport, &account()).expect("calendar list");

        assert_eq!(calendars.len(), 1);
        let url = transport.urls().remove(0);
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("www.googleapis.com"));
        assert_eq!(url.path(), "/calendar/v3/users/me/calendarList");
        assert_eq!(
            pairs(&url),
            vec![
                ("maxResults".to_string(), "250".to_string()),
                ("showHidden".to_string(), "true".to_string()),
            ]
        );
        assert_eq!(transport.requests()[0].0, "david@example.com");
    }

    #[test]
    fn calendar_list_paginates_and_scopes_ids() {
        let mut transport = Scripted::new(vec![
            ok(&payload(
                &calendar_item("primary", "Primary"),
                Some("list-page-2"),
            )),
            ok(&payload(&calendar_item("team", "Team"), None)),
        ]);

        let calendars = calendars(&mut transport, &account()).expect("calendar list");

        let ids: Vec<&str> = calendars.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            ["david@example.com::primary", "david@example.com::team"]
        );
        assert_eq!(calendars[1].source_calendar_id, "team");
        assert_eq!(calendars[1].account, "david@example.com");
        assert_eq!(calendars[1].account_display_name, "David");
        assert_eq!(calendars[1].display_name, "Team");
        assert_eq!(
            pairs(&transport.urls()[1]),
            vec![
                ("maxResults".to_string(), "250".to_string()),
                ("showHidden".to_string(), "true".to_string()),
                ("pageToken".to_string(), "list-page-2".to_string()),
            ]
        );
    }

    #[test]
    fn calendar_list_identical_duplicate_is_dropped() {
        let repeated = calendar_item("primary", "Primary");
        let mut transport = Scripted::new(vec![
            ok(&payload(&repeated, Some("list-page-2"))),
            ok(&payload(
                r#"{"selected":true,"summary":"Primary","id":"primary"}"#,
                None,
            )),
        ]);

        let calendars = calendars(&mut transport, &account()).expect("calendar list");

        assert_eq!(calendars.len(), 1);
        assert_eq!(calendars[0].id, "david@example.com::primary");
    }

    #[test]
    fn calendar_list_conflicting_duplicate_is_a_conflict() {
        let mut transport = Scripted::new(vec![ok(&payload(
            &format!(
                "{},{}",
                calendar_item("primary", "Primary"),
                calendar_item("primary", "Renamed")
            ),
            None,
        ))]);

        assert_eq!(
            calendars(&mut transport, &account()),
            Err(Failure::Conflict)
        );
    }

    #[test]
    fn calendar_list_repeated_page_token_is_a_pagination_failure() {
        let mut transport = Scripted::new(vec![
            ok(&payload(&calendar_item("a", "A"), Some("loop"))),
            ok(&payload(&calendar_item("b", "B"), Some("loop"))),
        ]);

        assert_eq!(
            calendars(&mut transport, &account()),
            Err(Failure::Pagination)
        );
        assert_eq!(transport.requests().len(), 2);
    }

    #[test]
    fn calendar_list_empty_page_token_is_a_pagination_failure() {
        let mut transport = Scripted::new(vec![ok(&payload(&calendar_item("a", "A"), Some("")))]);

        assert_eq!(
            calendars(&mut transport, &account()),
            Err(Failure::Pagination)
        );
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn calendar_list_page_cap_is_a_pagination_failure() {
        let pages = (1..=MAX_PAGES)
            .map(|page| {
                let token = format!("c-page-{page}");
                ok(&payload(
                    &calendar_item(&format!("c{page}"), "C"),
                    Some(&token),
                ))
            })
            .collect();
        let mut transport = Scripted::new(pages);

        assert_eq!(
            calendars(&mut transport, &account()),
            Err(Failure::Pagination)
        );
        assert_eq!(transport.requests().len(), MAX_PAGES);
    }

    #[test]
    fn calendar_list_page_cap_accepts_a_last_page_without_a_token() {
        let mut pages: Vec<Result<String, Failure>> = (1..MAX_PAGES)
            .map(|page| {
                let token = format!("c-page-{page}");
                ok(&payload(
                    &calendar_item(&format!("c{page}"), "C"),
                    Some(&token),
                ))
            })
            .collect();
        pages.push(ok(&payload(&calendar_item("last", "Last"), None)));
        let mut transport = Scripted::new(pages);

        let calendars = calendars(&mut transport, &account()).expect("calendar list");

        assert_eq!(calendars.len(), MAX_PAGES);
        assert_eq!(transport.requests().len(), MAX_PAGES);
    }

    #[test]
    fn refresh_distinguishes_page_identity_and_date_failures() {
        let mut transport = Scripted::new(vec![
            ok(r#"{"kind":"calendar#calendarList","items":[{"summary":"Untitled"}]}"#),
            ok(
                r#"{"kind":"calendar#events","items":[{"id":"abc123","start":{"date":"2026-02-30"},"end":{"date":"2026-03-01"}}]}"#,
            ),
            ok(r#"{"kind":"calendar#events","items":null}"#),
        ]);
        assert_eq!(
            calendars(&mut transport, &account()),
            Err(Failure::CalendarData {
                events: false,
                reason: CalendarFailure::Identity
            })
        );
        assert_eq!(
            events(&mut transport, &calendar(), window()),
            Err(Failure::CalendarData {
                events: true,
                reason: CalendarFailure::Date
            })
        );
        assert_eq!(
            events(&mut transport, &calendar(), window()),
            Err(Failure::CalendarData {
                events: true,
                reason: CalendarFailure::Page
            })
        );
    }

    #[test]
    fn calendar_list_invalid_json_is_an_invalid_response() {
        let mut transport = Scripted::new(vec![ok("not json")]);

        assert_eq!(
            calendars(&mut transport, &account()),
            Err(data(false, CalendarFailure::Page))
        );
    }

    #[test]
    fn calendar_list_non_array_items_is_an_invalid_response() {
        let mut transport = Scripted::new(vec![ok(r#"{"items":{}}"#)]);

        assert_eq!(
            calendars(&mut transport, &account()),
            Err(data(false, CalendarFailure::Page))
        );
    }

    #[test]
    fn synthetic_calendar_and_event_pages_preserve_scoped_ids_and_zoned_time() {
        let mut transport = Scripted::new(vec![
            ok(r#"{"kind":"calendar#calendarList","items":[
                {"id":"de.german#holiday@group.v.calendar.google.com","accessRole":"reader","selected":true}
            ]}"#),
            ok(r#"{"kind":"calendar#events","items":[
                {"id":"abc123_20261222T090000Z","status":"confirmed",
                 "start":{"dateTime":"2026-12-22T10:00:00","timeZone":"Europe/Berlin"},
                 "end":{"dateTime":"2026-12-22T10:30:00","timeZone":"Europe/Berlin"}}
            ]}"#),
        ]);
        let list = calendars(&mut transport, &account()).unwrap();
        assert_eq!(list[0].display_name, "Kalender");
        let rows = events(&mut transport, &list[0], window()).unwrap();
        assert_eq!(rows[0].id, "abc123_20261222T090000Z");
        assert_eq!(rows[0].calendar, list[0].id);
        assert_eq!(rows[0].start, 1_797_930_000); // 09:00 UTC
        assert_eq!(rows[0].end - rows[0].start, 1800);
        assert!(transport.urls()[1].path().contains("german%23holiday"));
    }

    #[test]
    fn malformed_empty_event_pages_are_not_coverage() {
        for body in [
            r#"{"kind":"calendar#events"}"#,
            r#"{"kind":"calendar#events","items":null}"#,
            r#"{"kind":"calendar#calendarList","items":[]}"#,
            r#"{"error":{"code":403},"items":[]}"#,
            r#"{"items":[],"nextPageToken":null}"#,
            r#"{"items":[],"kind":null}"#,
            r#"[[],null]"#,
        ] {
            let mut transport = Scripted::new(vec![ok(body)]);
            assert_eq!(
                events(&mut transport, &calendar(), window()),
                Err(data(true, CalendarFailure::Page))
            );
        }
        let mut transport = Scripted::new(vec![ok(r#"{"kind":"calendar#events","items":[]}"#)]);
        assert_eq!(events(&mut transport, &calendar(), window()), Ok(vec![]));
    }

    #[test]
    fn incomplete_payloads_never_replace_cached_data() {
        for body in ["{}", r#"{"items":null}"#] {
            let mut transport = Scripted::new(vec![ok(body)]);
            assert_eq!(
                calendars(&mut transport, &account()),
                Err(data(false, CalendarFailure::Page))
            );
            let mut transport = Scripted::new(vec![ok(body)]);
            assert_eq!(
                events(&mut transport, &calendar(), window()),
                Err(data(true, CalendarFailure::Page))
            );
        }
    }

    #[test]
    fn calendar_list_item_without_an_id_is_an_invalid_response() {
        let mut transport = Scripted::new(vec![ok(&payload(r#"{"summary":"Nameless"}"#, None))]);

        assert_eq!(
            calendars(&mut transport, &account()),
            Err(data(false, CalendarFailure::Identity))
        );
    }

    #[test]
    fn calendar_list_empty_account_is_an_invalid_response() {
        let blank = Account {
            id: String::new(),
            display_name: "David".into(),
        };
        let mut transport = Scripted::new(vec![ok(&payload(
            &calendar_item("primary", "Primary"),
            None,
        ))]);

        assert_eq!(
            calendars(&mut transport, &blank),
            Err(data(false, CalendarFailure::Identity))
        );
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn calendar_list_transport_failure_is_returned_unchanged() {
        for failure in [Failure::Offline, Failure::Unavailable, Failure::RateLimited] {
            let mut transport = Scripted::new(vec![Err(failure)]);
            assert_eq!(calendars(&mut transport, &account()), Err(failure));
            assert_eq!(transport.requests().len(), 1);
        }
    }

    // ---- events ----------------------------------------------------------

    #[test]
    fn events_request_carries_the_swift_query() {
        let mut transport = Scripted::new(vec![ok(&payload(&event_item("a", "A"), None))]);

        let events = events(&mut transport, &calendar(), window()).expect("events");

        assert_eq!(events.len(), 1);
        let url = transport.urls().remove(0);
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("www.googleapis.com"));
        assert_eq!(url.path(), "/calendar/v3/calendars/work/events");
        assert_eq!(
            pairs(&url),
            vec![
                ("singleEvents".to_string(), "true".to_string()),
                ("orderBy".to_string(), "startTime".to_string()),
                (
                    "timeMin".to_string(),
                    "2027-01-15T08:00:00.000Z".to_string()
                ),
                (
                    "timeMax".to_string(),
                    "2027-01-16T08:00:00.000Z".to_string()
                ),
                ("showDeleted".to_string(), "true".to_string()),
                ("conferenceDataVersion".to_string(), "1".to_string()),
                ("maxResults".to_string(), "2500".to_string()),
            ]
        );
        assert_eq!(transport.requests()[0].0, "david@example.com");
    }

    #[test]
    fn events_url_keeps_a_hostile_calendar_id_in_one_path_segment() {
        let mut hostile = calendar();
        hostile.source_calendar_id = "en.usa#holiday@group.v.calendar.google.com".into();
        let mut transport = Scripted::new(vec![ok(&payload("", None))]);

        events(&mut transport, &hostile, window()).expect("events");

        let url = transport.urls().remove(0);
        let path = url.path();
        assert!(path.starts_with("/calendar/v3/calendars/"), "{path}");
        assert!(path.ends_with("/events"), "{path}");
        assert!(path.contains("holiday"), "{path}");
        assert_eq!(url.fragment(), None);
        assert!(!path.contains('#'), "{path}");
        assert!(!path.contains('?'), "{path}");
    }

    #[test]
    fn events_rejects_an_invalid_window_before_any_request() {
        for window in [
            Window {
                start: START,
                end: START,
            },
            Window {
                start: START,
                end: START - 1,
            },
        ] {
            let mut transport = Scripted::new(vec![ok(&payload("", None))]);
            assert_eq!(
                events(&mut transport, &calendar(), window),
                Err(Failure::InvalidWindow)
            );
            assert!(transport.requests().is_empty());
        }
    }

    #[test]
    fn events_paginates_and_labels_with_account_and_calendar() {
        let mut transport = Scripted::new(vec![
            ok(&payload(&event_item("a", "A"), Some("events-page-2"))),
            ok(&payload(&event_item("b", "B"), None)),
        ]);

        let events = events(&mut transport, &calendar(), window()).expect("events");

        let ids: Vec<&str> = events.iter().map(|event| event.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(events[0].account, "david@example.com");
        assert_eq!(events[0].calendar, "david@example.com::work");
        assert_eq!(events[0].title, "A");
        assert_eq!(events[0].description.as_deref(), Some("Synthetic details"));
        assert_eq!(events[0].start, 1_800_003_600);
        assert_eq!(
            pairs(&transport.urls()[1]),
            vec![
                ("singleEvents".to_string(), "true".to_string()),
                ("orderBy".to_string(), "startTime".to_string()),
                (
                    "timeMin".to_string(),
                    "2027-01-15T08:00:00.000Z".to_string()
                ),
                (
                    "timeMax".to_string(),
                    "2027-01-16T08:00:00.000Z".to_string()
                ),
                ("showDeleted".to_string(), "true".to_string()),
                ("conferenceDataVersion".to_string(), "1".to_string()),
                ("maxResults".to_string(), "2500".to_string()),
                ("pageToken".to_string(), "events-page-2".to_string()),
            ]
        );
    }

    #[test]
    fn events_repeat_across_pages_is_dropped() {
        let mut transport = Scripted::new(vec![
            ok(&payload(&event_item("a", "A"), Some("events-page-2"))),
            ok(&payload(
                r#"{"end":{"dateTime":"2027-01-15T09:30:00Z"},"id":"a","summary":"A","description":"Synthetic details","start":{"dateTime":"2027-01-15T09:00:00Z"}}"#,
                None,
            )),
        ]);

        let events = events(&mut transport, &calendar(), window()).expect("events");

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "a");
    }

    #[test]
    fn events_duplicate_with_changed_content_is_a_conflict() {
        let mut transport = Scripted::new(vec![
            ok(&payload(&event_item("a", "A"), Some("events-page-2"))),
            ok(&payload(&event_item("a", "A rescheduled"), None)),
        ]);

        assert_eq!(
            events(&mut transport, &calendar(), window()),
            Err(Failure::Conflict)
        );
    }

    #[test]
    fn page_tokens_are_tracked_per_calendar() {
        let mut second = calendar();
        second.id = "david@example.com::team".into();
        second.source_calendar_id = "team".into();
        let mut transport = Scripted::new(vec![
            ok(&payload(&event_item("a", "A"), Some("shared"))),
            ok(&payload(&event_item("b", "B"), None)),
            ok(&payload(&event_item("c", "C"), Some("shared"))),
            ok(&payload(&event_item("d", "D"), None)),
        ]);

        let work = events(&mut transport, &calendar(), window()).expect("work events");
        let team = events(&mut transport, &second, window()).expect("team events");

        assert_eq!(work.len(), 2);
        assert_eq!(team.len(), 2);
        assert_eq!(transport.requests().len(), 4);
    }

    #[test]
    fn events_repeated_page_token_is_a_pagination_failure() {
        let mut transport = Scripted::new(vec![
            ok(&payload(&event_item("a", "A"), Some("loop"))),
            ok(&payload(&event_item("b", "B"), Some("loop"))),
        ]);

        assert_eq!(
            events(&mut transport, &calendar(), window()),
            Err(Failure::Pagination)
        );
    }

    #[test]
    fn events_empty_page_token_is_a_pagination_failure() {
        let mut transport = Scripted::new(vec![ok(&payload(&event_item("a", "A"), Some("")))]);

        assert_eq!(
            events(&mut transport, &calendar(), window()),
            Err(Failure::Pagination)
        );
    }

    #[test]
    fn events_page_cap_is_a_pagination_failure() {
        let pages = (1..=MAX_PAGES)
            .map(|page| {
                let token = format!("e-page-{page}");
                ok(&payload(
                    &event_item(&format!("e{page}"), "E"),
                    Some(&token),
                ))
            })
            .collect();
        let mut transport = Scripted::new(pages);

        assert_eq!(
            events(&mut transport, &calendar(), window()),
            Err(Failure::Pagination)
        );
        assert_eq!(transport.requests().len(), MAX_PAGES);
    }

    #[test]
    fn events_unmappable_event_is_an_invalid_response() {
        let mut transport = Scripted::new(vec![ok(&payload(r#"{"id":"a"}"#, None))]);

        assert_eq!(
            events(&mut transport, &calendar(), window()),
            Err(data(true, CalendarFailure::Date))
        );
    }

    #[test]
    fn events_drops_an_unmappable_cancelled_event() {
        let mut transport = Scripted::new(vec![ok(&payload(
            r#"{"id":"a","status":"cancelled"}"#,
            None,
        ))]);

        assert_eq!(
            events(&mut transport, &calendar(), window()),
            Ok(Vec::new())
        );
    }

    #[test]
    fn events_missing_source_calendar_id_is_an_invalid_response() {
        let mut blank = calendar();
        blank.source_calendar_id = String::new();
        let mut transport = Scripted::new(vec![ok(&payload(&event_item("a", "A"), None))]);

        assert_eq!(
            events(&mut transport, &blank, window()),
            Err(data(true, CalendarFailure::Identity))
        );
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn events_empty_account_is_an_invalid_response() {
        let mut blank = calendar();
        blank.account = String::new();
        let mut transport = Scripted::new(vec![ok(&payload(&event_item("a", "A"), None))]);

        assert_eq!(
            events(&mut transport, &blank, window()),
            Err(data(true, CalendarFailure::Identity))
        );
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn events_transport_failure_is_returned_unchanged() {
        for failure in [Failure::Offline, Failure::Unavailable, Failure::RateLimited] {
            let mut transport = Scripted::new(vec![Err(failure)]);
            assert_eq!(events(&mut transport, &calendar(), window()), Err(failure));
            assert_eq!(transport.requests().len(), 1);
        }
    }

    #[test]
    fn events_accepts_a_last_page_without_a_token() {
        let mut pages: Vec<Result<String, Failure>> = (1..MAX_PAGES)
            .map(|page| {
                let token = format!("e-page-{page}");
                ok(&payload(
                    &event_item(&format!("e{page}"), "E"),
                    Some(&token),
                ))
            })
            .collect();
        pages.push(ok(&payload(&event_item("last", "Last"), None)));
        let mut transport = Scripted::new(pages);

        let events = events(&mut transport, &calendar(), window()).expect("events");

        assert_eq!(events.len(), MAX_PAGES);
        assert_eq!(transport.requests().len(), MAX_PAGES);
    }

    // ---- surface ---------------------------------------------------------

    /// The module must stay a pure parser behind one injected GET.
    ///
    /// Needles are assembled at run time so this test cannot match its own
    /// source text.
    #[test]
    fn module_carries_no_credential_or_network_surface() {
        let source = include_str!("google.rs");
        let forbidden = [
            ["Author", "ization"].concat(),
            ["Bear", "er"].concat(),
            ["access", "_token"].concat(),
            ["refresh", "_token"].concat(),
            ["key", "chain"].concat(),
            ["std::", "net"].concat(),
            ["std::", "process"].concat(),
            ["re", "qwest"].concat(),
        ];
        for needle in forbidden {
            assert!(!source.contains(&needle), "forbidden surface: {needle}");
        }
    }
}
