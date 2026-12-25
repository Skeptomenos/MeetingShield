//! Production HTTPS for the Google provider: authorization-code exchange,
//! refresh, and the two read-only Calendar routes.
//!
//! This module is the only place in the app that opens a socket for Google. It
//! implements [`super::Api`] over one `reqwest` blocking client, and it exposes
//! exactly what the provider needs: `super::Api::exchange`, `super::Api::refresh` and
//! the authenticated GET behind `super::Api::get`. Account identity, persistence,
//! the Keychain, the browser and retry live elsewhere; nothing here reads a
//! credential store or spawns a process.
//!
//! # What the client may do
//!
//! | Bound | Value | Why |
//! | --- | --- | --- |
//! | Scheme | `https` only | `https_only(true)`; a downgrade cannot be configured |
//! | Redirects | never followed | `Policy::none()`; a token answer cannot be bounced to another origin |
//! | TLS | native-tls, 1.2 or newer, verified | the system trust store and hostname checks |
//! | Connect | 10 s | a black-holed route fails instead of hanging the sync worker |
//! | Whole request | 30 s | connect, write, wait and body read |
//! | Token body | 16 KiB | a token answer is a few hundred bytes |
//! | Read body | 8 MiB | one `events.list` page of 2 500 events |
//! | Form body | 16 KiB | every grant field is bounded as well |
//!
//! Body bounds are enforced while reading, not only from `Content-Length`, so a
//! peer that omits or lies about the length still cannot make the process
//! allocate past the bound.
//!
//! # The two read routes
//!
//! `super::Api::get` refuses every URL except the two that the engine's
//! `shield_engine::sync::google` transport builds:
//!
//! * `https://www.googleapis.com/calendar/v3/users/me/calendarList` with
//!   `maxResults=250`, `showHidden=true` and an optional `pageToken`.
//! * `https://www.googleapis.com/calendar/v3/calendars/{calendar}/events` with
//!   `singleEvents=true`, `orderBy=startTime`, `timeMin`, `timeMax`,
//!   `showDeleted=true`, `conferenceDataVersion=1`, `maxResults=2500` and an
//!   optional `pageToken`.
//!
//! The check is exact: scheme, host, effective port, user info, fragment, path,
//! every fixed value, no repeated key and no extra key. A URL outside those two
//! routes fails before a request is made, so a bug or an injected URL cannot
//! turn a read into a write, another API or another host.
//!
//! # Least privilege in the grant
//!
//! The exchange sends the desktop client id, the optional client secret, the
//! code, the redirect URI, the PKCE verifier and `grant_type`. It never sends
//! `scope`, `access_type` or `prompt`: Google grants what the consent screen
//! approved, and a token request cannot widen that. The refresh sends the
//! client parameters, the refresh token and `grant_type` only.
//!
//! # Failures are typed and silent
//!
//! [`super::Error`] and [`super::ReadError`] carry no detail, so no response
//! body, URL or credential can escape through an error. This module never logs,
//! and a `Call` in `Debug` prints its method, whether it is authenticated and
//! how many fields it carries — never a URL, a field name or a value.
//!
//! Token outcomes follow Google's `error` code before the status:
//!
//! | Answer | `exchange` | `refresh` |
//! | --- | --- | --- |
//! | `invalid_grant` | `super::Error::Callback` | `Failure::Reconnect` |
//! | `invalid_client`, `unauthorized_client` | `super::Error::Configuration` | `Failure::Configuration` |
//! | `access_denied` | `super::Error::Denied` | `Failure::Reconnect` |
//! | 408, 425, 429, 5xx | `super::Error::Network` | `Failure::Network` |
//! | other rejected or malformed replies | `super::Error::InvalidResponse` | `Failure::OAuth` with status |
//!
//! A read answers [`super::ReadError::Unauthorized`] on 401, so the caller can
//! refresh once, and otherwise carries the peer's answer as [`Failure::Http`]:
//! the status exactly as received, plus whether Google called it a rate limit
//! (429, or a 403 with a quota reason). A transport that never answered is
//! [`Failure::Timeout`], [`Failure::Network`] or [`Failure::Offline`], and a body
//! over the bound or outside UTF-8 on success is [`Failure::CalendarPayload`]. It never
//! retries by itself.
//!
//! # What a granted scope must look like
//!
//! A token answer carries `scope` only when it has something to say about the
//! grant. An omitted field is Google's "unchanged from the request", and that is
//! the one case a refresh inherits the previously verified scope. A field that is
//! present is the grant itself: `null`, an empty string, or a list with a blank
//! or unprintable entry names no scope, so the answer is
//! rejected. Substituting the requested scopes there
//! would report a least-privilege grant the server never gave.
//!
//! # Testing seam
//!
//! `Wire` is the single side effect. `Http::new` installs the reqwest
//! implementation; the test module installs a fake, so every case in this file
//! runs offline against scripted replies with no credential, socket or browser.

use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;

use chrono::DateTime;
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::tls::Version as TlsVersion;
use serde::Deserialize;
use shield_engine::sync::{Failure, OAuthFailure};
use url::Url;

/// The token endpoint, exactly Swift's `AppIdentity.googleOAuthTokenURL`.
pub(super) const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// The Calendar API origin.
const API_HOST: &str = "www.googleapis.com";
/// The Calendar API prefix; both read routes sit under it.
const API_PREFIX: &str = "/calendar/v3";
/// `calendarList.list`.
const CALENDAR_LIST_PATH: &str = "/calendar/v3/users/me/calendarList";
/// `events.list`, split around the calendar id segment.
const EVENTS_PREFIX: &str = "/calendar/v3/calendars/";
const EVENTS_SUFFIX: &str = "/events";

/// Connect-phase bound. A dead route fails fast instead of holding the worker.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Whole-request bound: connect, write, headers and body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// A token answer is small; anything larger is not one.
const MAX_TOKEN_BODY: usize = 16 * 1024;
/// One `events.list` page of 2 500 events, with headroom.
const MAX_READ_BODY: usize = 8 * 1024 * 1024;
/// The whole url-encoded grant.
const MAX_FORM: usize = 16 * 1024;
/// A client id or secret.
pub(super) const MAX_CREDENTIAL: usize = 4 * 1024;
/// An access or refresh token.
const MAX_TOKEN: usize = 8 * 1024;
/// An authorization code.
const MAX_CODE: usize = 8 * 1024;
/// An RFC 7636 verifier is 43 to 128 characters.
const MIN_VERIFIER: usize = 43;
const MAX_VERIFIER: usize = 128;
/// A loopback redirect URI, or any absolute HTTPS URI.
const MAX_URI: usize = 4 * 1024;
/// A granted scope list.
const MAX_SCOPE: usize = 4 * 1024;
/// A page cursor.
const MAX_PAGE_TOKEN: usize = 4 * 1024;
/// A request URL, which the engine builds from a bounded window.
const MAX_URL: usize = 8 * 1024;
/// A `timeMin` or `timeMax` value.
const MAX_TIMESTAMP: usize = 40;
/// Granted lifetime. Google issues at most an hour; a week is the outer bound.
const MAX_EXPIRES_IN: i64 = 7 * 24 * 60 * 60;

/// The only two HTTP methods this module sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Get,
    Post,
}

/// One request, as the wire sees it.
///
/// The field names and values are a secret in two of the three operations, so
/// `Debug` prints neither them nor the URL.
#[derive(Clone)]
struct Call {
    method: Method,
    url: Url,
    bearer: Option<String>,
    fields: Vec<(String, String)>,
}

impl std::fmt::Debug for Call {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Call")
            .field("method", &self.method)
            .field("authenticated", &self.bearer.is_some())
            .field("fields", &self.fields.len())
            .finish()
    }
}

/// One answer, as the wire sees it.
struct Reply {
    status: u16,
    body: Vec<u8>,
}

/// A transport outcome this module classifies itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transport {
    /// The peer did not answer inside the bound.
    Timeout,
    /// No route to the peer.
    Offline,
    /// Any other send or read failure.
    Failed,
    /// The body passed the bound and was abandoned.
    TooLarge(u16),
}

/// The single side effect: one request, one reply.
trait Wire: Send + Sync {
    fn send(&self, call: &Call) -> Result<Reply, Transport>;
}

/// The production transport.
struct Network {
    client: Client,
}

impl Wire for Network {
    fn send(&self, call: &Call) -> Result<Reply, Transport> {
        let mut request = match call.method {
            Method::Get => self.client.get(call.url.clone()),
            Method::Post => self
                .client
                .post(call.url.clone())
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .body(form_encode(&call.fields)),
        };
        if let Some(bearer) = &call.bearer {
            request = request.bearer_auth(bearer);
        }
        let response = request.send().map_err(classify)?;
        let status = response.status().as_u16();
        let limit = match call.method {
            Method::Get => MAX_READ_BODY,
            Method::Post => MAX_TOKEN_BODY,
        };
        let body = read_bounded(response, limit)?;
        Ok(Reply { status, body })
    }
}

/// The Google HTTPS client.
pub(super) struct Http {
    wire: Arc<dyn Wire>,
}

impl Http {
    /// Builds the one lazy production client. Sends nothing.
    pub fn new() -> Result<Self, super::Error> {
        let client = Client::builder()
            .use_native_tls()
            .https_only(true)
            .redirect(Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .min_tls_version(TlsVersion::TLS_1_2)
            .user_agent(concat!("MeetingShield/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| super::Error::Configuration)?;
        Ok(Self {
            wire: Arc::new(Network { client }),
        })
    }
}

impl super::Api for Http {
    fn exchange(
        &self,
        config: &super::Config,
        grant: super::oauth::Grant,
    ) -> Result<super::Issued, super::Error> {
        // The grant is our own PKCE material, so anything malformed means the
        // sign-in attempt cannot be completed: the person must start again.
        if !is_field(&grant.code, MAX_CODE) {
            return Err(super::Error::Callback);
        }
        if !is_verifier(&grant.verifier) {
            return Err(super::Error::Callback);
        }
        if !is_loopback_redirect(&grant.redirect_uri) {
            return Err(super::Error::Callback);
        }
        let mut fields = client_fields(config)?;
        fields.push(("code".to_string(), grant.code));
        fields.push(("redirect_uri".to_string(), grant.redirect_uri));
        fields.push(("code_verifier".to_string(), grant.verifier));
        fields.push(("grant_type".to_string(), "authorization_code".to_string()));
        // Least privilege: no `scope`, `access_type` or `prompt`. Google grants
        // exactly what the consent screen approved.
        let reply = self
            .wire
            .send(&token_call(fields)?)
            .map_err(token_transport)?;
        if !(200..=299).contains(&reply.status) {
            return Err(token_failure(
                Kind::Exchange,
                reply.status,
                google_error(&reply.body).as_deref(),
            ));
        }
        parse_issued(&reply.body).map_err(|_| super::Error::InvalidResponse)
    }

    fn refresh(&self, config: &super::Config, refresh: &str) -> Result<super::Issued, Failure> {
        // A stored refresh token that cannot be used is not a transient
        // failure: that account needs a new sign-in.
        if !is_field(refresh, MAX_TOKEN) {
            return Err(Failure::Reconnect);
        }
        let mut fields = client_fields(config).map_err(super::access_failure)?;
        fields.push(("refresh_token".to_string(), refresh.to_string()));
        fields.push(("grant_type".to_string(), "refresh_token".to_string()));
        let call = token_call(fields).map_err(super::access_failure)?;
        let reply = self.wire.send(&call).map_err(|error| match error {
            Transport::TooLarge(status) => Failure::OAuth {
                status: Some(status),
                reason: OAuthFailure::TooLarge,
            },
            other => super::access_failure(token_transport(other)),
        })?;
        let status = reply.status;
        let oauth = |reason| Failure::OAuth {
            status: Some(status),
            reason,
        };
        if !(200..=299).contains(&status) {
            let code = google_error(&reply.body);
            if status == 400 && code.as_deref() == Some("invalid_request") {
                return Err(oauth(if config.has_secret() {
                    OAuthFailure::InvalidRequest
                } else {
                    OAuthFailure::InvalidRequestWithoutSecret
                }));
            }
            return Err(
                match token_failure(Kind::Refresh, status, code.as_deref()) {
                    super::Error::InvalidResponse => oauth(OAuthFailure::Rejected),
                    error => super::access_failure(error),
                },
            );
        }
        parse_issued(&reply.body).map_err(oauth)
    }

    fn get(&self, access: &str, url: &Url) -> Result<String, super::ReadError> {
        if !is_field(access, MAX_TOKEN) || !is_allowed_read(url) {
            return Err(super::ReadError::Failed(Failure::InvalidResponse));
        }
        let call = Call {
            method: Method::Get,
            url: url.clone(),
            bearer: Some(access.to_string()),
            fields: Vec::new(),
        };
        let events = url.path() != CALENDAR_LIST_PATH;
        let reply = self
            .wire
            .send(&call)
            .map_err(|error| read_transport(error, events))?;
        if (200..=299).contains(&reply.status) {
            return String::from_utf8(reply.body).map_err(|_| {
                super::ReadError::Failed(Failure::CalendarPayload {
                    status: Some(reply.status),
                    events,
                })
            });
        }
        Err(read_failure(reply.status, &reply.body))
    }
}

fn token_call(fields: Vec<(String, String)>) -> Result<Call, super::Error> {
    if form_encode(&fields).len() > MAX_FORM {
        return Err(super::Error::Configuration);
    }
    Ok(Call {
        method: Method::Post,
        url: Url::parse(TOKEN_URL).map_err(|_| super::Error::Configuration)?,
        bearer: None,
        fields,
    })
}

/// Which token grant produced an answer. The same `error` code means different
/// things to the two flows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Exchange,
    Refresh,
}

// ---- the grant ------------------------------------------------------------

/// The client parameters, in the order Swift sent them.
///
/// An absent or blank secret is omitted, which is what a desktop client
/// without a secret requires. Every value is bounded and printable, so no
/// header or form can be injected through the configuration.
fn client_fields(config: &super::Config) -> Result<Vec<(String, String)>, super::Error> {
    let client_id = config.client_id.trim();
    if !is_field(client_id, MAX_CREDENTIAL) {
        return Err(super::Error::Configuration);
    }
    let mut fields = vec![("client_id".to_string(), client_id.to_string())];
    match config.client_secret.as_deref().map(str::trim) {
        Some(secret) if !secret.is_empty() => {
            if !is_field(secret, MAX_CREDENTIAL) {
                return Err(super::Error::Configuration);
            }
            fields.push(("client_secret".to_string(), secret.to_string()));
        }
        _ => {}
    }
    Ok(fields)
}

/// RFC 7636: 43 to 128 characters from the unreserved set.
fn is_verifier(value: &str) -> bool {
    (MIN_VERIFIER..=MAX_VERIFIER).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'))
}

/// The redirect URI our own loopback listener serves.
///
/// Only loopback HTTP with an explicit port is accepted: that is the URI the
/// authorization request used, so anything else could not match it, and a
/// remote URI would make the token request describe a flow we did not run.
fn is_loopback_redirect(value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_URI || !is_printable(value, MAX_URI) {
        return false;
    }
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port().is_none()
    {
        return false;
    }
    matches!(
        url.host_str(),
        Some("127.0.0.1" | "[::1]" | "::1" | "localhost")
    )
}

// ---- the wire -------------------------------------------------------------

/// Encodes a form body the way OAuth token endpoints expect it.
fn form_encode(fields: &[(String, String)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.extend_pairs(
        fields
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    );
    serializer.finish()
}

/// Classifies a reqwest failure without keeping it: no URL, body or secret.
fn classify(error: reqwest::Error) -> Transport {
    if error.is_timeout() {
        Transport::Timeout
    } else if error.is_connect() {
        Transport::Offline
    } else {
        Transport::Failed
    }
}

/// Reads at most `limit` bytes, whatever the peer advertised.
fn read_bounded(response: reqwest::blocking::Response, limit: usize) -> Result<Vec<u8>, Transport> {
    let status = response.status().as_u16();
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(Transport::TooLarge(status));
    }
    let mut bounded = response.take(limit as u64 + 1);
    let mut body = Vec::new();
    bounded.read_to_end(&mut body).map_err(|error| {
        if error.kind() == std::io::ErrorKind::TimedOut {
            Transport::Timeout
        } else {
            Transport::Failed
        }
    })?;
    if body.len() > limit {
        return Err(Transport::TooLarge(status));
    }
    Ok(body)
}

fn token_transport(transport: Transport) -> super::Error {
    match transport {
        Transport::Timeout => super::Error::Timeout,
        Transport::Offline | Transport::Failed => super::Error::Network,
        Transport::TooLarge(_) => super::Error::InvalidResponse,
    }
}

fn read_transport(transport: Transport, events: bool) -> super::ReadError {
    let failure = match transport {
        Transport::TooLarge(status) if !(200..=299).contains(&status) => {
            return read_failure(status, &[]);
        }
        Transport::Timeout => Failure::Timeout,
        Transport::Offline => Failure::Offline,
        Transport::Failed => Failure::Network,
        Transport::TooLarge(status) => Failure::CalendarPayload {
            status: Some(status),
            events,
        },
    };
    super::ReadError::Failed(failure)
}

// ---- token answers --------------------------------------------------------

#[derive(Deserialize)]
struct Payload {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    /// A granted scope list.
    ///
    /// `None` means Google omitted the field; `Some(None)` means an explicit
    /// `null`. The two are not the same answer, so they stay distinguishable
    /// here instead of collapsing into one absence.
    #[serde(default, deserialize_with = "explicit")]
    scope: Option<Option<String>>,
    token_type: Option<String>,
}

/// Keeps an explicit `null` apart from a field that is not there at all.
///
/// `Option<T>` alone maps both to `None`, which is fine for a value the caller
/// treats identically either way and wrong for `scope`.
fn explicit<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct ErrorBody {
    error: Option<String>,
}

/// The decoded token answer, or a closed failure category.
///
/// An answer is only usable when it names a bearer token, carries a plausible
/// lifetime and keeps every value inside its bound. A `scope` that is present
/// must also be a real list: only an omitted field may be read as "unchanged".
fn parse_issued(body: &[u8]) -> Result<super::Issued, OAuthFailure> {
    let payload: Payload = serde_json::from_slice(body).map_err(|_| OAuthFailure::Malformed)?;
    let token_type = payload.token_type.ok_or(OAuthFailure::MissingField)?;
    if !token_type.eq_ignore_ascii_case("bearer") {
        return Err(OAuthFailure::Malformed);
    }
    let access = payload.access_token.ok_or(OAuthFailure::MissingField)?;
    if !is_field(&access, MAX_TOKEN) {
        return Err(OAuthFailure::Malformed);
    }
    let expires_in = payload.expires_in.ok_or(OAuthFailure::MissingField)?;
    if !(0..=MAX_EXPIRES_IN).contains(&expires_in) {
        return Err(OAuthFailure::Malformed);
    }
    let refresh = match payload.refresh_token {
        None => None,
        Some(token) if token.is_empty() => None,
        Some(token) if is_field(&token, MAX_TOKEN) => Some(token),
        Some(_) => return Err(OAuthFailure::Malformed),
    };
    let scope = match payload.scope {
        // Google omits `scope` when the grant is unchanged from the
        // authorization request. This is the only answer where the caller may
        // assume the scopes it asked for.
        None => None,
        Some(Some(scope)) if is_scope(&scope) => Some(scope),
        // A present field, whether `null` or blank, describes the grant the
        // server actually returned. It names no scope, so it is not an omission
        // to fill in, and the answer cannot be used.
        Some(None) => return Err(OAuthFailure::MissingScope),
        Some(Some(scope)) if scope.trim().is_empty() => return Err(OAuthFailure::MissingScope),
        Some(_) => return Err(OAuthFailure::Malformed),
    };
    Ok(super::Issued {
        access,
        refresh,
        expires_in,
        scope,
    })
}

/// Google's `error` code, bounded and printable, or nothing.
fn google_error(body: &[u8]) -> Option<String> {
    let code = serde_json::from_slice::<ErrorBody>(body).ok()?.error?;
    is_field(&code, 64).then_some(code)
}

/// Classifies a non-2xx token answer.
fn token_failure(kind: Kind, status: u16, code: Option<&str>) -> super::Error {
    match code {
        Some("invalid_grant") => {
            return match kind {
                Kind::Exchange => super::Error::Callback,
                Kind::Refresh => super::Error::Reconnect,
            };
        }
        Some("invalid_client" | "unauthorized_client") => return super::Error::Configuration,
        Some("access_denied") => return super::Error::Denied,
        _ => {}
    }
    match status {
        408 | 425 | 429 => super::Error::Network,
        500..=599 => super::Error::Network,
        _ => super::Error::InvalidResponse,
    }
}

// ---- read answers ---------------------------------------------------------

/// Classifies a non-2xx read answer into the engine's failure class.
///
/// 401 is [`super::ReadError::Unauthorized`] so the caller can refresh once; every
/// other status becomes [`Failure::Http`] carrying the status exactly as received and
/// whether Google called it a rate limit. Nothing here retries or delays.
fn read_failure(status: u16, body: &[u8]) -> super::ReadError {
    if status == 401 {
        return super::ReadError::Unauthorized;
    }
    super::ReadError::Failed(Failure::Http {
        status,
        rate_limited: is_rate_limited_answer(status, body),
    })
}

/// Whether an answered status is Google's rate limit rather than a refusal.
///
/// 429 is the rate-limit status. A 403 is one only when its body names a quota reason;
/// the same body on a 5xx is a server fault, not a request to slow down.
fn is_rate_limited_answer(status: u16, body: &[u8]) -> bool {
    status == 429 || ((400..=499).contains(&status) && is_rate_limited(body))
}

#[derive(Deserialize)]
struct ApiFailure {
    error: Option<ApiFailureBody>,
}

#[derive(Deserialize)]
struct ApiFailureBody {
    errors: Option<Vec<ApiFailureReason>>,
    status: Option<String>,
}

#[derive(Deserialize)]
struct ApiFailureReason {
    reason: Option<String>,
}

/// Whether a 403 is Google's rate limit rather than a permanent refusal.
fn is_rate_limited(body: &[u8]) -> bool {
    let Ok(payload) = serde_json::from_slice::<ApiFailure>(body) else {
        return false;
    };
    let Some(error) = payload.error else {
        return false;
    };
    if error.status.as_deref() == Some("RESOURCE_EXHAUSTED") {
        return true;
    }
    error.errors.unwrap_or_default().iter().any(|reason| {
        matches!(
            reason.reason.as_deref(),
            Some("rateLimitExceeded" | "userRateLimitExceeded")
        )
    })
}

// ---- the two read routes --------------------------------------------------

/// Whether `url` is exactly one of the two routes the engine builds.
fn is_allowed_read(url: &Url) -> bool {
    if url.as_str().len() > MAX_URL
        || url.scheme() != "https"
        || url.host_str() != Some(API_HOST)
        || url.port_or_known_default() != Some(443)
        || !url.path().starts_with(API_PREFIX)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    if url.path() == CALENDAR_LIST_PATH {
        return calendar_list_query(url);
    }
    events_query(url)
}

/// `calendarList.list`: `maxResults=250`, `showHidden=true`, optional cursor.
fn calendar_list_query(url: &Url) -> bool {
    let mut query = Query::parse(url);
    if !query.take_exact("maxResults", "250") {
        return false;
    }
    if !query.take_exact("showHidden", "true") {
        return false;
    }
    if let Some(token) = query.take("pageToken")
        && !is_field(&token, MAX_PAGE_TOKEN)
    {
        return false;
    }
    query.is_empty()
}

/// `events.list`: the Swift query, one calendar segment, optional cursor.
fn events_query(url: &Url) -> bool {
    let Some(rest) = url.path().strip_prefix(EVENTS_PREFIX) else {
        return false;
    };
    let Some(calendar) = rest.strip_suffix(EVENTS_SUFFIX) else {
        return false;
    };
    if calendar.is_empty() || calendar.contains('/') {
        return false;
    }
    let mut query = Query::parse(url);
    for (key, value) in [
        ("singleEvents", "true"),
        ("orderBy", "startTime"),
        ("showDeleted", "true"),
        ("conferenceDataVersion", "1"),
        ("maxResults", "2500"),
    ] {
        if !query.take_exact(key, value) {
            return false;
        }
    }
    let Some(time_min) = query.take("timeMin") else {
        return false;
    };
    let Some(time_max) = query.take("timeMax") else {
        return false;
    };
    if !is_utc_timestamp(&time_min) || !is_utc_timestamp(&time_max) {
        return false;
    }
    if let Some(token) = query.take("pageToken")
        && !is_field(&token, MAX_PAGE_TOKEN)
    {
        return false;
    }
    query.is_empty()
}

/// The query pairs of one URL, consumed one expected key at a time.
///
/// A key that is not consumed stays behind, so an extra, repeated or
/// misspelled parameter fails the `is_empty` check at the end.
struct Query {
    pairs: Vec<(String, String)>,
}

impl Query {
    fn parse(url: &Url) -> Self {
        Self {
            pairs: url
                .query_pairs()
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect(),
        }
    }

    fn take_exact(&mut self, key: &str, value: &str) -> bool {
        let Some(index) = self
            .pairs
            .iter()
            .position(|(candidate, current)| candidate == key && current == value)
        else {
            return false;
        };
        self.pairs.remove(index);
        true
    }

    fn take(&mut self, key: &str) -> Option<String> {
        let index = self
            .pairs
            .iter()
            .position(|(candidate, _)| candidate == key)?;
        Some(self.pairs.remove(index).1)
    }

    fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }
}

// ---- values ---------------------------------------------------------------

/// Non-empty printable ASCII without a space: a credential, cursor or id.
fn is_field(value: &str, maximum: usize) -> bool {
    !value.is_empty()
        && value.len() <= maximum
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

/// Non-empty printable ASCII, spaces allowed.
fn is_printable(value: &str, maximum: usize) -> bool {
    !value.is_empty()
        && value.len() <= maximum
        && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

/// A granted scope list: printable tokens separated by single spaces.
///
/// A blank list, a leading, trailing or doubled space, and a control character
/// each describe an entry that is empty or not printable, so none of them is a
/// scope list. Only a list where every token has content is one.
fn is_scope(value: &str) -> bool {
    is_printable(value, MAX_SCOPE) && value.split(' ').all(|token| !token.is_empty())
}

/// An RFC 3339 instant at UTC, which is the only form the engine sends.
fn is_utc_timestamp(value: &str) -> bool {
    if value.len() > MAX_TIMESTAMP {
        return false;
    }
    DateTime::parse_from_rfc3339(value).is_ok_and(|instant| instant.offset().local_minus_utc() == 0)
}

#[cfg(test)]
impl Http {
    fn with_wire(wire: Arc<dyn Wire>) -> Self {
        Self { wire }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use crate::google::{Api, Config, Error, ReadError};
    use shield_engine::sync::Failure;

    const CLIENT_ID: &str = "1234-desktop.apps.googleusercontent.com";
    const CLIENT_SECRET: &str = "desktop-client-secret";
    const REDIRECT: &str = "http://127.0.0.1:51234/oauth2redirect";
    const VERIFIER: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUV0123456789-_";
    const ACCESS: &str = "ya29.synthetic-access-token";
    const REFRESH: &str = "1//synthetic-refresh-token";

    const LIST_URL: &str = "https://www.googleapis.com/calendar/v3/users/me/calendarList?maxResults=250&showHidden=true";
    const EVENTS_URL: &str = "https://www.googleapis.com/calendar/v3/calendars/work/events?singleEvents=true&orderBy=startTime&timeMin=2027-01-15T08:00:00.000Z&timeMax=2027-01-16T08:00:00.000Z&showDeleted=true&conferenceDataVersion=1&maxResults=2500";

    /// A wire that records what was sent and replays scripted replies.
    struct Fake {
        calls: Mutex<Vec<Call>>,
        replies: Mutex<VecDeque<Result<Reply, Transport>>>,
    }

    impl Fake {
        fn new(replies: Vec<Result<Reply, Transport>>) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.into()),
            })
        }

        fn count(&self) -> usize {
            self.calls.lock().map(|calls| calls.len()).unwrap_or(0)
        }

        fn only(&self) -> Call {
            let calls = self.calls.lock().expect("calls");
            assert_eq!(calls.len(), 1, "expected exactly one request");
            calls[0].clone()
        }

        fn all(&self) -> Vec<Call> {
            self.calls.lock().expect("calls").clone()
        }
    }

    impl Wire for Fake {
        fn send(&self, call: &Call) -> Result<Reply, Transport> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(call.clone());
            }
            self.replies
                .lock()
                .ok()
                .and_then(|mut replies| replies.pop_front())
                .unwrap_or(Err(Transport::Failed))
        }
    }

    fn http(replies: Vec<Result<Reply, Transport>>) -> (Http, Arc<Fake>) {
        let fake = Fake::new(replies);
        let wire: Arc<dyn Wire> = fake.clone();
        (Http::with_wire(wire), fake)
    }

    pub(in crate::google) fn rejected_refresh() -> Http {
        let refusal = r#"{"error":"invalid_request","error_description":"synthetic-private"}"#;
        http(vec![
            reply(400, refusal),
            reply(400, refusal),
            reply(200, r#"{"access_token":"synthetic-renewed","expires_in":3599,"token_type":"Bearer"}"#),
            reply(200, r#"{"items":[{"id":"primary","summary":"Primary","primary":true,"selected":true,"accessRole":"owner"}]}"#),
            reply(200, r#"{"items":[]}"#),
        ]).0
    }

    fn config() -> Config {
        Config {
            client_id: CLIENT_ID.to_string(),
            client_secret: Some(CLIENT_SECRET.to_string()),
        }
    }

    fn grant() -> crate::google::oauth::Grant {
        crate::google::oauth::Grant {
            code: "synthetic-authorization-code".to_string(),
            verifier: VERIFIER.to_string(),
            redirect_uri: REDIRECT.to_string(),
        }
    }

    fn reply(status: u16, body: &str) -> Result<Reply, Transport> {
        Ok(Reply {
            status,
            body: body.as_bytes().to_vec(),
        })
    }

    fn token_body() -> &'static str {
        r#"{"access_token":"ya29.synthetic-access-token","refresh_token":"1//synthetic-refresh-token","expires_in":3599,"scope":"https://www.googleapis.com/auth/calendar.events.readonly https://www.googleapis.com/auth/calendar.calendarlist.readonly","token_type":"Bearer"}"#
    }

    fn url(value: &str) -> Url {
        Url::parse(value).expect("synthetic url parses")
    }

    fn fields(call: &Call) -> Vec<(&str, &str)> {
        call.fields
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect()
    }

    fn token_error(body: &str) -> Result<Reply, Transport> {
        reply(400, body)
    }

    fn read_failed(result: Result<String, ReadError>) -> Failure {
        match result {
            Err(ReadError::Failed(failure)) => failure,
            other => panic!("expected a classified failure, got {other:?}"),
        }
    }

    // ---- exchange: request shape ----------------------------------------

    #[test]
    fn exchange_posts_the_desktop_client_form() {
        let (http, fake) = http(vec![reply(200, token_body())]);

        let issued = http.exchange(&config(), grant()).expect("token");

        assert_eq!(issued.access, ACCESS);
        assert_eq!(issued.refresh.as_deref(), Some(REFRESH));
        assert_eq!(issued.expires_in, 3599);
        assert_eq!(
            issued.scope.as_deref(),
            Some(
                "https://www.googleapis.com/auth/calendar.events.readonly https://www.googleapis.com/auth/calendar.calendarlist.readonly"
            )
        );
        let call = fake.only();
        assert_eq!(call.method, Method::Post);
        assert_eq!(call.url.as_str(), TOKEN_URL);
        assert!(call.bearer.is_none(), "a token request carries no bearer");
        assert_eq!(
            fields(&call),
            vec![
                ("client_id", CLIENT_ID),
                ("client_secret", CLIENT_SECRET),
                ("code", "synthetic-authorization-code"),
                ("redirect_uri", REDIRECT),
                ("code_verifier", VERIFIER),
                ("grant_type", "authorization_code"),
            ]
        );
    }

    #[test]
    fn exchange_never_asks_for_a_scope() {
        let (http, fake) = http(vec![reply(200, token_body())]);

        let _ = http.exchange(&config(), grant()).expect("token");

        let call = fake.only();
        let names: Vec<&str> = call.fields.iter().map(|(k, _)| k.as_str()).collect();
        for forbidden in ["scope", "access_type", "prompt", "include_granted_scopes"] {
            assert!(!names.contains(&forbidden), "{forbidden} must not be sent");
        }
    }

    #[test]
    fn exchange_omits_an_absent_client_secret() {
        let (http, fake) = http(vec![reply(200, token_body())]);
        let config = Config {
            client_id: CLIENT_ID.to_string(),
            client_secret: None,
        };

        let _ = http.exchange(&config, grant()).expect("token");

        let call = fake.only();
        let names: Vec<&str> = call.fields.iter().map(|(k, _)| k.as_str()).collect();
        assert!(!names.contains(&"client_secret"));
    }

    #[test]
    fn exchange_omits_a_blank_client_secret() {
        let (http, fake) = http(vec![reply(200, token_body())]);
        let config = Config {
            client_id: CLIENT_ID.to_string(),
            client_secret: Some("   ".to_string()),
        };

        let _ = http.exchange(&config, grant()).expect("token");

        let call = fake.only();
        let names: Vec<&str> = call.fields.iter().map(|(k, _)| k.as_str()).collect();
        assert!(!names.contains(&"client_secret"));
    }

    #[test]
    fn exchange_trims_the_client_id() {
        let (http, fake) = http(vec![reply(200, token_body())]);
        let config = Config {
            client_id: format!("  {CLIENT_ID}\n"),
            client_secret: None,
        };

        let _ = http.exchange(&config, grant()).expect("token");

        assert_eq!(fields(&fake.only())[0], ("client_id", CLIENT_ID));
    }

    #[test]
    fn exchange_refuses_a_blank_client_id() {
        let (http, fake) = http(vec![]);
        let config = Config {
            client_id: " \t ".to_string(),
            client_secret: None,
        };

        assert_eq!(
            http.exchange(&config, grant()).err(),
            Some(Error::Configuration)
        );
        assert_eq!(fake.count(), 0, "no request without a client id");
    }

    #[test]
    fn exchange_refuses_an_oversized_client_id() {
        let (http, fake) = http(vec![]);
        let config = Config {
            client_id: "a".repeat(MAX_CREDENTIAL + 1),
            client_secret: None,
        };

        assert_eq!(
            http.exchange(&config, grant()).err(),
            Some(Error::Configuration)
        );
        assert_eq!(fake.count(), 0);
    }

    #[test]
    fn exchange_refuses_an_unusable_grant() {
        let cases = [
            crate::google::oauth::Grant {
                code: String::new(),
                ..grant()
            },
            crate::google::oauth::Grant {
                code: "a".repeat(MAX_CODE + 1),
                ..grant()
            },
            crate::google::oauth::Grant {
                verifier: "short".to_string(),
                ..grant()
            },
            crate::google::oauth::Grant {
                verifier: "v".repeat(MAX_VERIFIER + 1),
                ..grant()
            },
            crate::google::oauth::Grant {
                verifier: format!("{VERIFIER}!"),
                ..grant()
            },
            crate::google::oauth::Grant {
                redirect_uri: "http://127.0.0.1.evil.example/oauth2redirect".to_string(),
                ..grant()
            },
            crate::google::oauth::Grant {
                redirect_uri: "https://127.0.0.1:1/oauth2redirect".to_string(),
                ..grant()
            },
            crate::google::oauth::Grant {
                redirect_uri: "meeting-shield:oauth".to_string(),
                ..grant()
            },
            crate::google::oauth::Grant {
                redirect_uri: String::new(),
                ..grant()
            },
        ];
        for case in cases {
            let (http, fake) = http(vec![]);
            assert_eq!(http.exchange(&config(), case).err(), Some(Error::Callback));
            assert_eq!(fake.count(), 0, "invalid grant must not reach the wire");
        }
    }

    #[test]
    fn exchange_rejects_an_explicitly_empty_scope() {
        // Google omits `scope` when the grant is unchanged, and the caller then
        // assumes the scopes it asked for. A field that is present but blank
        // says something different: this is the grant. Folding it into "absent"
        // would make the caller substitute the requested scopes for a grant the
        // server described as empty, which defeats the least-privilege check.
        for scope in [
            r#""""#,
            r#"" ""#,
            r#""   ""#,
            r#"" https://www.googleapis.com/auth/calendar.events.readonly""#,
            r#""https://www.googleapis.com/auth/calendar.events.readonly ""#,
            r#""a\tb""#,
            "null",
        ] {
            let body = format!(
                r#"{{"access_token":"a","expires_in":3599,"token_type":"Bearer","scope":{scope}}}"#
            );
            let (http, _) = http(vec![reply(200, &body)]);
            assert_eq!(
                http.exchange(&config(), grant()).err(),
                Some(Error::InvalidResponse),
                "{body}"
            );
        }

        let oversized = format!(
            r#"{{"access_token":"a","expires_in":3599,"token_type":"Bearer","scope":"{}"}}"#,
            "a".repeat(MAX_SCOPE + 1)
        );
        let (http, _) = http(vec![reply(200, &oversized)]);
        assert_eq!(
            http.exchange(&config(), grant()).err(),
            Some(Error::InvalidResponse),
            "the scope bound still applies"
        );
    }

    #[test]
    fn refresh_rejects_an_explicitly_empty_scope() {
        for scope in [r#""""#, r#""  ""#, "null"] {
            let body = format!(
                r#"{{"access_token":"a","expires_in":3599,"token_type":"Bearer","scope":{scope}}}"#
            );
            let (http, _) = http(vec![reply(200, &body)]);
            assert_eq!(
                http.refresh(&config(), REFRESH).err(),
                Some(Failure::OAuth {
                    status: Some(200),
                    reason: OAuthFailure::MissingScope
                }),
                "{body}"
            );
        }
    }

    #[test]
    fn an_omitted_scope_stays_absent_and_a_granted_one_is_kept_verbatim() {
        let (omitted, _) = http(vec![reply(
            200,
            r#"{"access_token":"a","expires_in":3599,"token_type":"Bearer"}"#,
        )]);
        assert_eq!(
            omitted.exchange(&config(), grant()).expect("token").scope,
            None,
            "an omitted scope is the only absence the caller may fill in"
        );

        let granted = "https://www.googleapis.com/auth/calendar.events.readonly https://www.googleapis.com/auth/calendar.calendarlist.readonly";
        let body = format!(
            r#"{{"access_token":"a","expires_in":3599,"token_type":"Bearer","scope":"{granted}"}}"#
        );
        let (verbatim, _) = http(vec![reply(200, &body)]);
        assert_eq!(
            verbatim
                .exchange(&config(), grant())
                .expect("token")
                .scope
                .as_deref(),
            Some(granted)
        );
    }

    // ---- exchange: answers ----------------------------------------------

    #[test]
    fn exchange_requires_an_access_token() {
        for body in [
            r#"{"expires_in":3599,"token_type":"Bearer"}"#,
            r#"{"access_token":"","expires_in":3599,"token_type":"Bearer"}"#,
            r#"{"access_token":null,"expires_in":3599,"token_type":"Bearer"}"#,
            r#"{"access_token":"a b","expires_in":3599,"token_type":"Bearer"}"#,
            r#"{"access_token":"a\r\nb","expires_in":3599,"token_type":"Bearer"}"#,
        ] {
            let (http, _) = http(vec![reply(200, body)]);
            assert_eq!(
                http.exchange(&config(), grant()).err(),
                Some(Error::InvalidResponse),
                "{body}"
            );
        }
    }

    #[test]
    fn exchange_requires_an_acceptable_token_type() {
        for body in [
            r#"{"access_token":"a","expires_in":3599}"#,
            r#"{"access_token":"a","expires_in":3599,"token_type":null}"#,
            r#"{"access_token":"a","expires_in":3599,"token_type":"MAC"}"#,
        ] {
            let (http, _) = http(vec![reply(200, body)]);
            assert_eq!(
                http.exchange(&config(), grant()).err(),
                Some(Error::InvalidResponse),
                "{body}"
            );
        }
        let (http, _) = http(vec![reply(
            200,
            r#"{"access_token":"a","expires_in":0,"token_type":"bearer"}"#,
        )]);
        assert_eq!(
            http.exchange(&config(), grant())
                .map(|issued| issued.access),
            Ok("a".to_string()),
            "the token type is compared without case"
        );
    }

    #[test]
    fn exchange_requires_a_usable_lifetime() {
        for body in [
            r#"{"access_token":"a","token_type":"Bearer"}"#,
            r#"{"access_token":"a","expires_in":-1,"token_type":"Bearer"}"#,
            r#"{"access_token":"a","expires_in":9223372036854775807,"token_type":"Bearer"}"#,
            r#"{"access_token":"a","expires_in":"3599","token_type":"Bearer"}"#,
        ] {
            let (http, _) = http(vec![reply(200, body)]);
            assert_eq!(
                http.exchange(&config(), grant()).err(),
                Some(Error::InvalidResponse),
                "{body}"
            );
        }
    }

    #[test]
    fn exchange_keeps_no_refresh_token_when_absent() {
        for body in [
            r#"{"access_token":"a","expires_in":3599,"token_type":"Bearer"}"#,
            r#"{"access_token":"a","expires_in":3599,"token_type":"Bearer","refresh_token":null}"#,
            r#"{"access_token":"a","expires_in":3599,"token_type":"Bearer","refresh_token":""}"#,
        ] {
            let (http, _) = http(vec![reply(200, body)]);
            let issued = http.exchange(&config(), grant()).expect("token");
            assert_eq!(issued.refresh, None, "{body}");
            assert_eq!(issued.scope, None, "{body}");
        }
    }

    #[test]
    fn exchange_rejects_a_malformed_body() {
        for body in [
            "",
            "not json",
            "[]",
            r#"{"access_token":"a","expires_in":3599,"token_type":"Bearer","scope":7}"#,
        ] {
            let (http, _) = http(vec![reply(200, body)]);
            assert_eq!(
                http.exchange(&config(), grant()).err(),
                Some(Error::InvalidResponse),
                "{body}"
            );
        }
    }

    #[test]
    fn exchange_rejects_an_oversized_body() {
        let (http, fake) = http(vec![Err(Transport::TooLarge(200))]);
        assert_eq!(
            http.exchange(&config(), grant()).err(),
            Some(Error::InvalidResponse)
        );
        assert_eq!(fake.count(), 1);
    }

    #[test]
    fn exchange_maps_a_rejected_grant_to_callback() {
        let (http, _) = http(vec![token_error(r#"{"error":"invalid_grant"}"#)]);
        assert_eq!(
            http.exchange(&config(), grant()).err(),
            Some(Error::Callback)
        );
    }

    #[test]
    fn exchange_maps_a_rejected_client_to_configuration() {
        for status in [400, 401] {
            for body in [
                r#"{"error":"invalid_client"}"#,
                r#"{"error":"unauthorized_client"}"#,
            ] {
                let (http, _) = http(vec![reply(status, body)]);
                assert_eq!(
                    http.exchange(&config(), grant()).err(),
                    Some(Error::Configuration),
                    "{status} {body}"
                );
            }
        }
    }

    #[test]
    fn exchange_maps_a_denial_to_denied() {
        let (http, _) = http(vec![reply(403, r#"{"error":"access_denied"}"#)]);
        assert_eq!(http.exchange(&config(), grant()).err(), Some(Error::Denied));
    }

    #[test]
    fn exchange_maps_a_transient_answer_to_network() {
        for status in [408, 425, 429, 500, 502, 503] {
            let (http, _) = http(vec![reply(status, "{}")]);
            assert_eq!(
                http.exchange(&config(), grant()).err(),
                Some(Error::Network),
                "{status}"
            );
        }
    }

    #[test]
    fn exchange_maps_an_unclassified_answer_to_invalid_response() {
        for status in [200, 201, 204, 400, 404, 302, 418] {
            let body = if status == 204 {
                ""
            } else {
                "<html>denied</html>"
            };
            let (http, _) = http(vec![reply(status, body)]);
            assert_eq!(
                http.exchange(&config(), grant()).err(),
                Some(Error::InvalidResponse),
                "{status}"
            );
        }
    }

    #[test]
    fn exchange_maps_a_timeout_to_timeout() {
        let (http, _) = http(vec![Err(Transport::Timeout)]);
        assert_eq!(
            http.exchange(&config(), grant()).err(),
            Some(Error::Timeout)
        );
    }

    #[test]
    fn exchange_maps_a_send_failure_to_network() {
        for transport in [Transport::Offline, Transport::Failed] {
            let (http, _) = http(vec![Err(transport)]);
            assert_eq!(
                http.exchange(&config(), grant()).err(),
                Some(Error::Network),
                "{transport:?}"
            );
        }
    }

    // ---- refresh --------------------------------------------------------

    #[test]
    fn id_only_refresh_is_supported_and_only_a_rejection_is_diagnostic() {
        let (http, fake) = http(vec![
            reply(200, token_body()),
            reply(
                400,
                r#"{"error":"invalid_request","error_description":"client_secret is missing."}"#,
            ),
        ]);
        let mut client = config();
        client.client_secret = None;
        assert!(http.refresh(&client, REFRESH).is_ok());
        assert_eq!(
            http.refresh(&client, REFRESH).err(),
            Some(Failure::OAuth {
                status: Some(400),
                reason: OAuthFailure::InvalidRequestWithoutSecret
            })
        );
        assert_eq!(fake.count(), 2);
    }

    #[test]
    fn other_id_only_failures_do_not_blame_the_absent_secret() {
        let mut client = config();
        client.client_secret = None;
        for (status, body, expected) in [
            (400, r#"{"error":"invalid_grant"}"#, Failure::Reconnect),
            (401, r#"{"error":"invalid_client"}"#, Failure::Configuration),
            (
                400,
                r#"{"error":"other","error_description":"invalid_request"}"#,
                Failure::OAuth {
                    status: Some(400),
                    reason: OAuthFailure::Rejected,
                },
            ),
            (503, r#"{"error":"invalid_request"}"#, Failure::Network),
        ] {
            let (http, _) = http(vec![reply(status, body)]);
            assert_eq!(http.refresh(&client, REFRESH).err(), Some(expected));
        }
    }

    #[test]
    fn refresh_retains_status_and_only_closed_failure_categories() {
        use OAuthFailure::*;
        for (status, body, reason) in [
            (
                400,
                r#"{"error":"invalid_request","error_description":"synthetic-private"}"#,
                InvalidRequest,
            ),
            (403, r#"{"error":"synthetic-private"}"#, Rejected),
            (200, "not-json", Malformed),
            (
                201,
                r#"{"access_token":"synthetic-private","token_type":"Bearer"}"#,
                MissingField,
            ),
            (
                200,
                r#"{"access_token":"a","token_type":"Bearer","expires_in":3599,"scope":null}"#,
                MissingScope,
            ),
        ] {
            let (http, _) = http(vec![reply(status, body)]);
            let error = http.refresh(&config(), REFRESH).err();
            assert_eq!(
                error,
                Some(Failure::OAuth {
                    status: Some(status),
                    reason
                })
            );
            assert!(!format!("{error:?}").contains("synthetic-private"));
        }
    }

    #[test]
    fn refresh_posts_the_refresh_grant() {
        let (http, fake) = http(vec![reply(
            200,
            r#"{"access_token":"ya29.next","expires_in":3599,"token_type":"Bearer"}"#,
        )]);

        let issued = http.refresh(&config(), REFRESH).expect("token");

        assert_eq!(issued.access, "ya29.next");
        assert_eq!(
            issued.refresh, None,
            "no rotation means keep the stored one"
        );
        let call = fake.only();
        assert_eq!(call.method, Method::Post);
        assert_eq!(call.url.as_str(), TOKEN_URL);
        assert_eq!(
            fields(&call),
            vec![
                ("client_id", CLIENT_ID),
                ("client_secret", CLIENT_SECRET),
                ("refresh_token", REFRESH),
                ("grant_type", "refresh_token"),
            ]
        );
    }

    #[test]
    fn refresh_returns_a_rotated_refresh_token() {
        let (http, _) = http(vec![reply(
            200,
            r#"{"access_token":"ya29.next","refresh_token":"1//rotated","expires_in":3599,"token_type":"Bearer"}"#,
        )]);

        let issued = http.refresh(&config(), REFRESH).expect("token");

        assert_eq!(issued.refresh.as_deref(), Some("1//rotated"));
    }

    #[test]
    fn refresh_refuses_an_unusable_refresh_token() {
        for token in [
            String::new(),
            " ".to_string(),
            format!("{REFRESH}\r\nX-Injected: 1"),
            "a".repeat(MAX_TOKEN + 1),
            "tökén".to_string(),
        ] {
            let (http, fake) = http(vec![]);
            assert_eq!(
                http.refresh(&config(), &token).err(),
                Some(Failure::Reconnect),
                "{token:?}"
            );
            assert_eq!(fake.count(), 0, "{token:?} must not reach the wire");
        }
    }

    #[test]
    fn refresh_refuses_a_blank_client_id() {
        let (http, fake) = http(vec![]);
        let config = Config {
            client_id: String::new(),
            client_secret: None,
        };
        assert_eq!(
            http.refresh(&config, REFRESH).err(),
            Some(Failure::Configuration)
        );
        assert_eq!(fake.count(), 0);
    }

    #[test]
    fn refresh_maps_invalid_grant_to_reconnect() {
        let (http, _) = http(vec![token_error(r#"{"error":"invalid_grant"}"#)]);
        assert_eq!(
            http.refresh(&config(), REFRESH).err(),
            Some(Failure::Reconnect)
        );
    }

    #[test]
    fn refresh_maps_a_rejected_client_to_configuration() {
        let (http, _) = http(vec![reply(401, r#"{"error":"invalid_client"}"#)]);
        assert_eq!(
            http.refresh(&config(), REFRESH).err(),
            Some(Failure::Configuration)
        );
    }

    #[test]
    fn refresh_maps_a_transient_answer_to_network() {
        for status in [429, 500] {
            let (http, _) = http(vec![reply(status, "{}")]);
            assert_eq!(
                http.refresh(&config(), REFRESH).err(),
                Some(Failure::Network),
                "{status}"
            );
        }
    }

    // ---- reads ----------------------------------------------------------

    #[test]
    fn get_reads_the_calendar_list_with_a_bearer_token() {
        let (http, fake) = http(vec![reply(200, r#"{"items":[]}"#)]);

        let body = http.get(ACCESS, &url(LIST_URL)).expect("body");

        assert_eq!(body, r#"{"items":[]}"#);
        let call = fake.only();
        assert_eq!(call.method, Method::Get);
        assert_eq!(call.url.as_str(), LIST_URL);
        assert_eq!(call.bearer.as_deref(), Some(ACCESS));
        assert!(call.fields.is_empty(), "a read has no form body");
    }

    #[test]
    fn get_reads_events_with_a_page_token() {
        let page = format!("{EVENTS_URL}&pageToken=events-page-2");
        let (http, fake) = http(vec![reply(200, "{}")]);

        let _ = http.get(ACCESS, &url(&page)).expect("body");

        assert_eq!(fake.only().url.as_str(), page);
    }

    #[test]
    fn get_keeps_a_hostile_calendar_id_in_one_segment() {
        let encoded = EVENTS_URL.replace(
            "calendars/work/events",
            "calendars/en.usa%23holiday%40group.v.calendar.google.com/events",
        );
        let (http, fake) = http(vec![reply(200, "{}")]);

        let _ = http.get(ACCESS, &url(&encoded)).expect("body");

        assert_eq!(fake.only().url.as_str(), encoded);
    }

    #[test]
    fn get_refuses_every_url_outside_the_two_read_routes() {
        let list = "https://www.googleapis.com/calendar/v3/users/me/calendarList?maxResults=250&showHidden=true";
        let events = EVENTS_URL;
        let cases = [
            list.replace("https://", "http://"),
            list.replace("www.googleapis.com", "evil.example"),
            list.replace("www.googleapis.com", "www.googleapis.com.evil.example"),
            list.replace("www.googleapis.com", "www.googleapis.com:8443"),
            list.replace("https://", "https://user:pass@"),
            format!("{list}#fragment"),
            format!("{list}/"),
            format!("{list}&fields=items"),
            format!("{list}&key=AIzaSyntheticKey"),
            list.replace("maxResults=250", "maxResults=251"),
            list.replace("maxResults=250", "maxResults=2500"),
            list.replace("&showHidden=true", ""),
            format!("{list}&maxResults=250"),
            format!("{list}&pageToken="),
            format!("{list}&pageToken=one&pageToken=two"),
            format!("{}watch", list.split('?').next().unwrap_or("")),
            events.replace("/events", ""),
            format!("{events}/"),
            events.replace("orderBy=startTime", "orderBy=updated"),
            events.replace("maxResults=2500", "maxResults=250"),
            events.replace("showDeleted=true", "showDeleted=false"),
            events.replace("conferenceDataVersion=1", "conferenceDataVersion=0"),
            events.replace("singleEvents=true", "singleEvents=false"),
            format!("{events}&fields=items"),
            events.replace("timeMin=2027-01-15T08:00:00.000Z", "timeMin=yesterday"),
            events.replace("timeMin=2027-01-15T08:00:00.000Z", ""),
            events.replace("timeMax=2027-01-16T08:00:00.000Z", ""),
            events.replace("timeMin=2027-01-15T08:00:00.000Z&", ""),
            format!("{events}&pageToken="),
            format!("{events}&pageToken=one&pageToken=two"),
            "https://www.googleapis.com/calendar/v3/calendars//events?singleEvents=true&orderBy=startTime&timeMin=2027-01-15T08:00:00.000Z&timeMax=2027-01-16T08:00:00.000Z&showDeleted=true&conferenceDataVersion=1&maxResults=2500".to_string(),
            "https://www.googleapis.com/calendar/v3/calendars/work/events/instances".to_string(),
            "https://www.googleapis.com/calendar/v3/users/me/settings".to_string(),
            "https://www.googleapis.com/calendar/v3/calendars/work/events?singleEvents=true&orderBy=startTime&timeMin=2027-01-15T08:00:00.000Z&timeMax=2027-01-16T08:00:00.000Z&showDeleted=true&conferenceDataVersion=1&maxResults=2500&pageToken=a%0Ab".to_string(),
        ];
        for case in cases {
            let (http, fake) = http(vec![]);
            let result = http.get(ACCESS, &url(&case));
            assert!(
                matches!(result, Err(ReadError::Failed(Failure::InvalidResponse))),
                "must refuse: {case}"
            );
            assert_eq!(fake.count(), 0, "no request for {case}");
        }
    }

    #[test]
    fn get_refuses_an_unusable_access_token() {
        for token in [
            String::new(),
            " ".to_string(),
            format!("{ACCESS}\r\nX-Injected: 1"),
            format!("{ACCESS}\n"),
            "tökén".to_string(),
            "a".repeat(MAX_TOKEN + 1),
        ] {
            let (http, fake) = http(vec![]);
            let result = http.get(&token, &url(LIST_URL));
            assert!(
                matches!(result, Err(ReadError::Failed(Failure::InvalidResponse))),
                "{token:?}"
            );
            assert_eq!(fake.count(), 0, "{token:?} must not reach the wire");
        }
    }

    #[test]
    fn get_answers_unauthorized_on_401() {
        let (http, _) = http(vec![reply(401, r#"{"error":{"code":401}}"#)]);
        assert!(matches!(
            http.get(ACCESS, &url(LIST_URL)),
            Err(ReadError::Unauthorized)
        ));
    }

    #[test]
    fn get_carries_the_exact_status_and_rate_limit_flag() {
        for (status, body) in [
            (429, r#"{"error":{"code":429}}"#.to_string()),
            (
                403,
                r#"{"error":{"code":403,"errors":[{"reason":"rateLimitExceeded"}]}}"#.to_string(),
            ),
            (
                403,
                r#"{"error":{"code":403,"errors":[{"reason":"userRateLimitExceeded"}]}}"#
                    .to_string(),
            ),
            (
                403,
                r#"{"error":{"code":403,"status":"RESOURCE_EXHAUSTED"}}"#.to_string(),
            ),
        ] {
            let (http, _) = http(vec![reply(status, &body)]);
            assert_eq!(
                read_failed(http.get(ACCESS, &url(LIST_URL))),
                Failure::Http {
                    status,
                    rate_limited: true,
                },
                "{status} {body}"
            );
        }
    }

    #[test]
    fn get_carries_the_exact_status_of_a_permanent_rejection() {
        for (status, body) in [
            (
                403,
                r#"{"error":{"code":403,"errors":[{"reason":"forbidden"}]}}"#,
            ),
            (404, r#"{"error":{"code":404}}"#),
            (410, "{}"),
            (400, ""),
            (302, ""),
            (301, ""),
        ] {
            let (http, _) = http(vec![reply(status, body)]);
            assert_eq!(
                read_failed(http.get(ACCESS, &url(LIST_URL))),
                Failure::Http {
                    status,
                    rate_limited: false,
                },
                "{status} {body}"
            );
        }
    }

    #[test]
    fn get_carries_the_exact_status_of_a_server_error() {
        for status in [408, 425, 500, 502, 503, 504] {
            let (http, _) = http(vec![reply(status, "{}")]);
            assert_eq!(
                read_failed(http.get(ACCESS, &url(LIST_URL))),
                Failure::Http {
                    status,
                    rate_limited: false,
                },
                "{status}"
            );
        }
    }

    #[test]
    fn get_separates_timeout_network_and_offline() {
        let cases = [
            (Transport::Timeout, Failure::Timeout),
            (Transport::Failed, Failure::Network),
            (Transport::Offline, Failure::Offline),
            (
                Transport::TooLarge(200),
                Failure::CalendarPayload {
                    status: Some(200),
                    events: false,
                },
            ),
        ];
        for (transport, expected) in cases {
            let (http, _) = http(vec![Err(transport)]);
            assert_eq!(
                read_failed(http.get(ACCESS, &url(LIST_URL))),
                expected,
                "{transport:?}"
            );
        }
    }

    #[test]
    fn oversized_bodies_keep_status_and_route() {
        let (http, _) = http(vec![
            Err(Transport::TooLarge(200)),
            Err(Transport::TooLarge(206)),
            Err(Transport::TooLarge(401)),
        ]);
        assert_eq!(
            http.refresh(&config(), REFRESH).err(),
            Some(Failure::OAuth {
                status: Some(200),
                reason: OAuthFailure::TooLarge
            })
        );
        assert_eq!(
            read_failed(http.get(ACCESS, &url(EVENTS_URL))),
            Failure::CalendarPayload {
                status: Some(206),
                events: true
            }
        );
        assert_eq!(
            http.get(ACCESS, &url(LIST_URL)),
            Err(ReadError::Unauthorized)
        );
    }

    #[test]
    fn get_rejects_a_non_utf8_body() {
        let (http, _) = http(vec![Ok(Reply {
            status: 200,
            body: vec![0xff, 0xfe, 0x00],
        })]);
        assert_eq!(
            read_failed(http.get(ACCESS, &url(LIST_URL))),
            Failure::CalendarPayload {
                status: Some(200),
                events: false
            }
        );
    }

    #[test]
    fn get_accepts_an_empty_success_body() {
        let (http, _) = http(vec![reply(200, "")]);
        assert_eq!(http.get(ACCESS, &url(LIST_URL)), Ok(String::new()));
    }

    // ---- engine requests through the real allowlist ---------------------

    /// The read path as production wires it: an engine-built request goes
    /// through the real allowlist and bearer check, then the scripted wire.
    struct Router {
        http: Http,
        sent: Vec<Url>,
    }

    impl shield_engine::sync::Transport for Router {
        fn get(&mut self, request: &shield_engine::sync::Request) -> Result<String, Failure> {
            self.sent.push(request.url.clone());
            self.http
                .get(ACCESS, &request.url)
                .map_err(|error| match error {
                    ReadError::Unauthorized => Failure::Unavailable,
                    ReadError::Failed(failure) => failure,
                })
        }
    }

    /// Query pairs, decoded and in wire order.
    fn pairs(target: &Url) -> Vec<(String, String)> {
        target
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    fn engine_account() -> shield_engine::sync::Account {
        shield_engine::sync::Account {
            id: "david@example.com".into(),
            display_name: "David".into(),
        }
    }

    fn engine_calendar(source_calendar_id: &str) -> shield_engine::calendar::GoogleCalendarSummary {
        shield_engine::calendar::GoogleCalendarSummary {
            id: format!("david@example.com::{source_calendar_id}"),
            source_calendar_id: source_calendar_id.into(),
            account: "david@example.com".into(),
            account_display_name: "David".into(),
            display_name: "Synthetic".into(),
            is_primary: false,
            is_selected: true,
            color_hex: None,
            access_role: Some("reader".into()),
        }
    }

    fn engine_window() -> shield_engine::sync::Window {
        shield_engine::sync::Window {
            start: 1_800_000_000,
            end: 1_800_086_400,
        }
    }

    fn engine_event(id: &str) -> String {
        format!(
            r#"{{"id":"{id}","summary":"Synthetic","start":{{"dateTime":"2027-01-15T09:00:00Z"}},"end":{{"dateTime":"2027-01-15T09:30:00Z"}}}}"#
        )
    }

    fn engine_page(item: &str, next: Option<&str>) -> String {
        match next {
            Some(token) => format!(r#"{{"items":[{item}],"nextPageToken":"{token}"}}"#),
            None => format!(r#"{{"items":[{item}]}}"#),
        }
    }

    /// Both `calendarList.list` pages the engine builds, first and cursored.
    #[test]
    fn the_engine_calendar_list_pages_pass_the_real_read_allowlist() {
        let (client, fake) = http(vec![
            reply(
                200,
                &engine_page(
                    r#"{"id":"primary","summary":"Primary","primary":true,"selected":true}"#,
                    Some("c-page-2"),
                ),
            ),
            reply(
                200,
                &engine_page(r#"{"id":"team","summary":"Team","selected":true}"#, None),
            ),
        ]);
        let mut router = Router {
            http: client,
            sent: Vec::new(),
        };

        let calendars = shield_engine::sync::google::calendars(&mut router, &engine_account())
            .expect("the engine's own calendar list URLs must pass the read allowlist");

        let calls = fake.all();
        assert_eq!(
            calls.len(),
            2,
            "the first page and the cursored page both reach the wire"
        );
        assert_eq!(calls.len(), router.sent.len());
        for (call, sent) in calls.iter().zip(&router.sent) {
            assert_eq!(&call.url, sent, "the allowlist forwarded the engine's URL");
            assert_eq!(call.method, Method::Get);
            assert_eq!(call.bearer.as_deref(), Some(ACCESS));
            assert_eq!(call.url.scheme(), "https");
            assert_eq!(call.url.host_str(), Some(API_HOST));
            assert_eq!(call.url.path(), CALENDAR_LIST_PATH);
            assert!(call.fields.is_empty(), "a read has no form body");
        }
        assert_eq!(
            pairs(&calls[1].url),
            vec![
                ("maxResults".to_string(), "250".to_string()),
                ("showHidden".to_string(), "true".to_string()),
                ("pageToken".to_string(), "c-page-2".to_string()),
            ],
            "the cursor is the last pair of the paginated request"
        );
        assert_eq!(calendars.len(), 2);
    }

    /// Both `events.list` pages the engine builds: an id that needs encoding and
    /// a cursor the encoder rewrites.
    #[test]
    fn the_engine_events_pages_pass_the_real_read_allowlist_with_an_encoded_calendar_id() {
        // A holiday calendar is the awkward real id: '#' and '@' inside one path
        // segment. A cursor that carries '+', '/' and '=' is the awkward real
        // token: the wire rewrites it, and the allowlist has to read it back.
        let calendar_id = "en.usa#holiday@group.v.calendar.google.com";
        let token = "ev+a/l=2";
        let (client, fake) = http(vec![
            reply(200, &engine_page(&engine_event("a"), Some(token))),
            reply(200, &engine_page(&engine_event("b"), None)),
        ]);
        let mut router = Router {
            http: client,
            sent: Vec::new(),
        };

        let events = shield_engine::sync::google::events(
            &mut router,
            &engine_calendar(calendar_id),
            engine_window(),
        )
        .expect("the engine's own events URLs must pass the read allowlist");

        let calls = fake.all();
        assert_eq!(calls.len(), 2, "both event pages reach the wire");
        assert_eq!(calls.len(), router.sent.len());
        for (page, (call, sent)) in calls.iter().zip(&router.sent).enumerate() {
            assert_eq!(&call.url, sent, "the allowlist forwarded the engine's URL");
            assert_eq!(call.bearer.as_deref(), Some(ACCESS));
            assert_eq!(call.url.host_str(), Some(API_HOST));
            assert!(
                call.url.fragment().is_none(),
                "the '#' of the calendar id must not become a fragment: {}",
                call.url
            );
            let segments: Vec<&str> = call
                .url
                .path_segments()
                .expect("the engine builds a hierarchical path")
                .collect();
            assert_eq!(
                segments.len(),
                5,
                "the id must stay one segment: {segments:?}"
            );
            assert_eq!(segments[0], "calendar");
            assert_eq!(segments[1], "v3");
            assert_eq!(segments[2], "calendars");
            assert_eq!(segments[4], "events");
            assert!(!segments[3].is_empty());
            let mut expected = vec![
                ("singleEvents".to_string(), "true".to_string()),
                ("orderBy".to_string(), "startTime".to_string()),
                (
                    "timeMin".to_string(),
                    "2027-01-15T08:00:00.000Z".to_string(),
                ),
                (
                    "timeMax".to_string(),
                    "2027-01-16T08:00:00.000Z".to_string(),
                ),
                ("showDeleted".to_string(), "true".to_string()),
                ("conferenceDataVersion".to_string(), "1".to_string()),
                ("maxResults".to_string(), "2500".to_string()),
            ];
            if page == 1 {
                expected.push(("pageToken".to_string(), token.to_string()));
            }
            assert_eq!(
                pairs(&call.url),
                expected,
                "the allowlist read the engine's query back unchanged"
            );
        }
        assert_eq!(events.len(), 2);
    }

    /// A peer error reaches the engine unchanged: the exact status and the
    /// rate-limit flag survive the allowlist and the engine's own transport trait.
    #[test]
    fn the_engine_calendar_read_carries_the_peer_status_and_rate_limit() {
        for (status, body, rate_limited) in [
            (429, r#"{"error":{"code":429}}"#, true),
            (403, r#"{"error":{"status":"RESOURCE_EXHAUSTED"}}"#, true),
            (404, r#"{"error":{"code":404}}"#, false),
            (503, "{}", false),
        ] {
            let (client, fake) = http(vec![reply(status, body)]);
            let mut router = Router {
                http: client,
                sent: Vec::new(),
            };
            let result = shield_engine::sync::google::calendars(&mut router, &engine_account());
            assert_eq!(
                result.err(),
                Some(Failure::Http {
                    status,
                    rate_limited,
                }),
                "{status} {body}"
            );
            assert_eq!(fake.count(), 1, "{status} reached the wire once");
        }
    }

    // ---- wire and client ------------------------------------------------

    #[test]
    fn the_form_encoder_is_the_urlencoded_form() {
        let fields = vec![
            ("code".to_string(), "a b+c&d=e".to_string()),
            (
                "redirect_uri".to_string(),
                "http://127.0.0.1:1/oauth2redirect".to_string(),
            ),
            ("note".to_string(), "ümlaut/100%".to_string()),
        ];
        assert_eq!(
            form_encode(&fields),
            "code=a+b%2Bc%26d%3De&redirect_uri=http%3A%2F%2F127.0.0.1%3A1%2Foauth2redirect&note=%C3%BCmlaut%2F100%25"
        );
    }

    #[test]
    fn a_call_never_prints_a_url_or_a_secret() {
        let (http, fake) = http(vec![reply(200, token_body())]);
        let _ = http.exchange(&config(), grant()).expect("token");

        let text = format!("{:?}", fake.only());

        assert!(text.contains("Post"), "{text}");
        assert!(!text.contains(CLIENT_SECRET), "{text}");
        assert!(!text.contains("synthetic-authorization-code"), "{text}");
        assert!(!text.contains(VERIFIER), "{text}");
        assert!(!text.contains("client_secret"), "{text}");
        assert!(!text.contains("oauth2.googleapis.com"), "{text}");
    }

    #[test]
    fn the_client_is_pinned_to_https_without_redirects() {
        let source = include_str!("http.rs");
        for needle in [
            ".use_native_tls()",
            ".https_only(true)",
            ".redirect(Policy::none())",
            ".connect_timeout(CONNECT_TIMEOUT)",
            ".timeout(REQUEST_TIMEOUT)",
            ".min_tls_version(TlsVersion::TLS_1_2)",
        ] {
            assert!(source.contains(needle), "missing client bound: {needle}");
        }
        assert!(CONNECT_TIMEOUT <= Duration::from_secs(30));
        assert!(REQUEST_TIMEOUT <= Duration::from_secs(60));
    }

    #[test]
    fn the_production_client_builds_without_opening_a_socket() {
        assert!(Http::new().is_ok(), "the bounded client config must build");
    }
}
