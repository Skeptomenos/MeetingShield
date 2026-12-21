//! Google desktop sign-in: authorization code with PKCE (S256) over a loopback redirect.
//!
//! The flow is the one Google documents for installed apps, matching the Swift oracle
//! (`GoogleOAuthClient` and `GoogleOAuthLoopbackServer`): the app listens on
//! `http://127.0.0.1:<port>/oauth2redirect`, sends the person to Google with a fresh PKCE
//! challenge and CSRF state, then accepts exactly one callback that names that state.
//!
//! Scope of this module: building the authorization request, holding the loopback listener and
//! returning the authorization code with its verifier. The token exchange is deliberately not
//! here, so this module never sends the client secret anywhere.
//!
//! Security properties this module must keep:
//!
//! - Only `127.0.0.1` on an ephemeral IPv4 port is bound; the listener is never exposed.
//! - PKCE is S256 with a fresh 32-byte verifier per attempt; the verifier leaves the process
//!   only as the returned [`Grant`].
//! - A callback counts only when the method is `GET`, the `Host` header is exactly this
//!   listener, the path is exactly [`CALLBACK_PATH`], and exactly one `state` parameter equals
//!   the state this attempt generated. Everything else is answered and ignored, so noise
//!   (favicon requests, probes, a forged `state`) cannot abort the real sign-in.
//! - The attempt's cancellation and its absolute deadline are checked throughout, including
//!   between the reads of one trickling request, so a hostile or stalled local client cannot
//!   hold the worker past [`CALLBACK_TIMEOUT`] or hide a cancel. A code is never returned once
//!   the attempt has been cancelled, even if the callback had already been read.
//! - The browser gets a fixed page. Request data is never echoed, so a crafted callback cannot
//!   script the page it returns.
//! - Nothing logs: no URL, no code, no verifier, no state, no query.
//!
//! The listener is a [`CallbackSource`]. Tests drive the wait loop through a scripted source and
//! an in-memory stream, so no test binds a socket or opens a browser.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use oauth2::basic::BasicClient;
use oauth2::{AuthUrl, ClientId, CsrfToken, PkceCodeChallenge, RedirectUrl, Scope, TokenUrl};
use url::form_urlencoded;

use super::{Cancel, Config, Error, http::TOKEN_URL};

/// Google's authorization endpoint for a desktop client.
pub(super) const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";

/// Least-privilege read-only Calendar scopes, unchanged from the Swift oracle.
pub(super) const SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/calendar.events.readonly",
    "https://www.googleapis.com/auth/calendar.calendarlist.readonly",
];

/// The one path the loopback listener answers, matching the Swift oracle.
const CALLBACK_PATH: &str = "/oauth2redirect";
/// The listener host, both in the redirect URI and as the required `Host` header.
const CALLBACK_HOST: &str = "127.0.0.1";

/// How long a person has to finish in the browser. Matches the Swift oracle's 180 seconds.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(180);
/// Idle bound for one callback read or write, so a stalled or trickling client can neither
/// hold the loop nor delay noticing a cancel beyond this slice.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(2);
/// Smallest timeout arm. `set_read_timeout` rejects zero, and rejecting it would leave a
/// longer timeout in place, so the last slice before the deadline is clamped to this.
const MIN_SLICE: Duration = Duration::from_millis(1);
/// Pause between accepted connections; bounds how late cancellation is noticed.
const ACCEPT_PAUSE: Duration = Duration::from_millis(5);
/// Largest request head read from one connection.
const MAX_REQUEST_BYTES: usize = 16 * 1024;
/// Connections answered and ignored before the attempt is abandoned, as in the Swift oracle.
const MAX_IGNORED_CALLBACKS: u32 = 32;
/// Largest authorization code accepted.
const MAX_CODE_BYTES: usize = 4096;

const STATUS_OK: &str = "200 OK";
const STATUS_BAD_REQUEST: &str = "400 Bad Request";
const STATUS_NOT_FOUND: &str = "404 Not Found";
const STATUS_METHOD_NOT_ALLOWED: &str = "405 Method Not Allowed";

const BODY_CONNECTED: &str =
    "Google Calendar is connected. You can close this window and return to Meeting Shield.";
const BODY_CANCELLED: &str =
    "Sign-in was cancelled. You can close this window and return to Meeting Shield.";
const BODY_FAILED: &str =
    "Sign-in did not complete. You can close this window and return to Meeting Shield.";
const BODY_UNEXPECTED: &str = "This sign-in callback does not belong to Meeting Shield.";

/// A completed authorization request: the code for the token exchange, the PKCE verifier that
/// proves it, and the redirect URI the code was issued for.
///
/// Deliberately not `Debug` or `Display`: both fields are credentials and must not reach a log.
pub(super) struct Grant {
    pub code: String,
    pub verifier: String,
    pub redirect_uri: String,
}

/// Run one authorization attempt and return the grant.
///
/// `open` receives the authorization URL once, must hand it to the system browser, and returns
/// whether the browser accepted it. The URL is not logged and is not kept after this call.
///
/// Cancellation and configuration are checked before the listener is bound, so a call that
/// cannot proceed makes no local side effect.
///
/// Errors carry no detail on purpose: `Cancelled` and `Configuration` before any side effect,
/// `Network` when the listener cannot be run, `Browser` when `open` refuses the URL, `Timeout`
/// after [`CALLBACK_TIMEOUT`], `Denied` when the person declines, `InvalidResponse` when the
/// provider's answer cannot be used, and `Callback` after [`MAX_IGNORED_CALLBACKS`] connections
/// that were not ours.
pub(super) fn authorize(
    config: &Config,
    cancel: &Cancel,
    open: &mut dyn FnMut(&str) -> bool,
) -> Result<Grant, Error> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let client_id = client_id(config)?;

    let mut source = Loopback::bind()?;
    let redirect_uri = format!("http://{CALLBACK_HOST}:{}{CALLBACK_PATH}", source.port());
    let prepared = prepare(client_id, &redirect_uri)?;

    if !open(prepared.url.as_str()) {
        return Err(Error::Browser);
    }

    let deadline = Instant::now() + CALLBACK_TIMEOUT;
    let code = wait_for_callback(&mut source, &prepared.state, cancel, deadline)?;
    Ok(Grant {
        code,
        verifier: prepared.verifier,
        redirect_uri,
    })
}

/// The configured client id, trimmed, or [`Error::Configuration`] when it is blank.
fn client_id(config: &Config) -> Result<&str, Error> {
    let client_id = config.client_id.trim();
    if client_id.is_empty() {
        return Err(Error::Configuration);
    }
    Ok(client_id)
}

/// The authorization request for one attempt: what to send the browser, and the two values the
/// callback must be checked against.
struct Prepared {
    url: String,
    state: String,
    verifier: String,
}

/// Build the authorization URL with a fresh CSRF state and a fresh PKCE S256 challenge.
fn prepare(client_id: &str, redirect_uri: &str) -> Result<Prepared, Error> {
    let client = BasicClient::new(ClientId::new(client_id.to_owned()))
        .set_auth_uri(AuthUrl::new(AUTHORIZE_URL.to_owned()).map_err(|_| Error::Configuration)?)
        .set_token_uri(TokenUrl::new(TOKEN_URL.to_owned()).map_err(|_| Error::Configuration)?)
        .set_redirect_uri(
            RedirectUrl::new(redirect_uri.to_owned()).map_err(|_| Error::Configuration)?,
        );

    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, state) = client
        .authorize_url(CsrfToken::new_random)
        .add_scopes(SCOPES.map(|scope| Scope::new(scope.to_owned())))
        .set_pkce_challenge(challenge)
        // Desktop apps need a refresh token, and a consent screen that does not silently
        // reuse an earlier, possibly narrower, grant.
        .add_extra_param("access_type", "offline")
        .add_extra_param("prompt", "consent")
        .url();

    Ok(Prepared {
        url: url.as_str().to_owned(),
        state: state.secret().to_owned(),
        verifier: verifier.secret().to_owned(),
    })
}

/// Where callbacks come from: the real loopback listener, or a scripted source in tests.
trait CallbackSource {
    type Stream: Timing;

    /// The port the redirect URI names; a callback must address exactly this one.
    fn port(&self) -> u16;

    /// The next pending connection, or `None` when none has arrived yet. Returning `None` must
    /// not block for long, so the caller keeps observing cancellation and the deadline.
    fn next(&mut self) -> Result<Option<Self::Stream>, Error>;
}

/// A connection whose blocking reads and writes can be bounded.
///
/// The budget is re-armed before every read and write. That is what stops a trickle from
/// stretching one connection past the absolute deadline: each blocking call is clamped to what
/// is left, and the wait loop re-checks between calls.
trait Timing: Read + Write {
    /// Bound the next read or write to `slice`. A test stream may ignore it; the budget check
    /// between calls still applies.
    fn arm(&mut self, slice: Duration);
}

impl Timing for TcpStream {
    fn arm(&mut self, slice: Duration) {
        let _ = self.set_read_timeout(Some(slice));
        let _ = self.set_write_timeout(Some(slice));
    }
}

/// The attempt's remaining budget: cancellation first, then the absolute deadline.
///
/// Both are observed before every read and write and once more before an outcome is returned,
/// so a cancel that lands after the last byte still wins over the code.
struct Wait<'a> {
    cancel: &'a Cancel,
    deadline: Instant,
}

impl Wait<'_> {
    /// Cancellation outranks the deadline: a withdrawn attempt is `Cancelled`, not `Timeout`.
    fn check(&self) -> Result<(), Error> {
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(Error::Timeout);
        }
        Ok(())
    }

    /// The longest a single blocking read or write may wait: the idle slice, shrunk to what is
    /// left before the deadline, and never zero so the timeout accepts it.
    fn slice(&self) -> Duration {
        self.deadline
            .saturating_duration_since(Instant::now())
            .min(CONNECTION_TIMEOUT)
            .max(MIN_SLICE)
    }
}

/// The loopback listener, bound to an ephemeral IPv4 port on `127.0.0.1`.
struct Loopback {
    listener: TcpListener,
    port: u16,
}

impl Loopback {
    fn bind() -> Result<Self, Error> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .map_err(|_| Error::Network)?;
        listener.set_nonblocking(true).map_err(|_| Error::Network)?;
        let port = listener.local_addr().map_err(|_| Error::Network)?.port();
        Ok(Self { listener, port })
    }
}

impl CallbackSource for Loopback {
    type Stream = TcpStream;

    fn port(&self) -> u16 {
        self.port
    }

    fn next(&mut self) -> Result<Option<Self::Stream>, Error> {
        let (stream, peer) = match self.listener.accept() {
            Ok(accepted) => accepted,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_PAUSE);
                return Ok(None);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(None),
            Err(_) => return Err(Error::Network),
        };
        // The listener is loopback-only; keep the check explicit in case that ever changes.
        if !peer.ip().is_loopback() {
            return Ok(None);
        }
        stream.set_nonblocking(false).map_err(|_| Error::Network)?;
        stream
            .set_read_timeout(Some(CONNECTION_TIMEOUT))
            .map_err(|_| Error::Network)?;
        stream
            .set_write_timeout(Some(CONNECTION_TIMEOUT))
            .map_err(|_| Error::Network)?;
        Ok(Some(stream))
    }
}

/// Wait for the one callback that names `expected_state`, or end the attempt.
///
/// Order matters: cancellation first, then the deadline, then work. The same budget is passed
/// into the connection, so one trickling request cannot outlive it, and it is checked again
/// after the request is served, so a cancel that lands at completion wins over the code. A
/// callback that is not ours is answered and ignored, never fatal.
fn wait_for_callback<S: CallbackSource>(
    source: &mut S,
    expected_state: &str,
    cancel: &Cancel,
    deadline: Instant,
) -> Result<String, Error> {
    let expected_host = format!("{CALLBACK_HOST}:{}", source.port());
    let wait = Wait { cancel, deadline };
    let mut ignored = 0u32;
    loop {
        wait.check()?;
        let Some(mut stream) = source.next()? else {
            continue;
        };
        let served = serve(&mut stream, expected_state, &expected_host, &wait)?;
        // Completion gate: a cancel that landed while the request was parsed or answered still
        // withdraws the attempt, so no outcome, and no code, escapes it.
        wait.check()?;
        match served {
            Served::Code(code) => return Ok(code),
            Served::Denied => return Err(Error::Denied),
            Served::Invalid => return Err(Error::InvalidResponse),
            Served::Ignored => {
                ignored += 1;
                if ignored >= MAX_IGNORED_CALLBACKS {
                    return Err(Error::Callback);
                }
            }
        }
    }
}

/// What one answered connection means for the attempt.
enum Served {
    /// The provider's answer: the authorization code.
    Code(String),
    /// The person declined the consent screen.
    Denied,
    /// Our state, but an answer we cannot use.
    Invalid,
    /// Not our callback. Keep waiting.
    Ignored,
}

/// Read, validate and answer one callback connection.
///
/// The budget travels with the read: a request that arrives too slowly ends the attempt
/// instead of producing an outcome, and a client that goes silent is dropped so it cannot
/// starve the real callback.
fn serve<S: Timing>(
    stream: &mut S,
    expected_state: &str,
    expected_host: &str,
    wait: &Wait<'_>,
) -> Result<Served, Error> {
    let Some(head) = read_head(stream, wait)? else {
        respond(stream, STATUS_BAD_REQUEST, BODY_UNEXPECTED, wait);
        return Ok(Served::Ignored);
    };
    // An outcome is only valid while the attempt still stands. This is what rejects a callback
    // whose last byte arrived before a cancel, and a request that completed after the deadline.
    wait.check()?;
    let Some(request) = parse_head(&head) else {
        respond(stream, STATUS_BAD_REQUEST, BODY_UNEXPECTED, wait);
        return Ok(Served::Ignored);
    };
    if request.method != "GET" {
        respond(stream, STATUS_METHOD_NOT_ALLOWED, BODY_UNEXPECTED, wait);
        return Ok(Served::Ignored);
    }
    // Pinning the Host header is what separates our callback from a DNS-rebinding request.
    if !request.host.eq_ignore_ascii_case(expected_host) {
        respond(stream, STATUS_BAD_REQUEST, BODY_UNEXPECTED, wait);
        return Ok(Served::Ignored);
    }
    let Some((path, query)) = request.target.split_once('?') else {
        respond(stream, STATUS_NOT_FOUND, BODY_UNEXPECTED, wait);
        return Ok(Served::Ignored);
    };
    if path != CALLBACK_PATH {
        respond(stream, STATUS_NOT_FOUND, BODY_UNEXPECTED, wait);
        return Ok(Served::Ignored);
    }

    let pairs = parse_query(query);
    let Some(state) = single(&pairs, "state") else {
        respond(stream, STATUS_BAD_REQUEST, BODY_UNEXPECTED, wait);
        return Ok(Served::Ignored);
    };
    if !constant_time_eq(state.as_bytes(), expected_state.as_bytes()) {
        respond(stream, STATUS_BAD_REQUEST, BODY_UNEXPECTED, wait);
        return Ok(Served::Ignored);
    }

    if let Some(error) = single(&pairs, "error") {
        if error == "access_denied" {
            respond(stream, STATUS_OK, BODY_CANCELLED, wait);
            return Ok(Served::Denied);
        }
        respond(stream, STATUS_BAD_REQUEST, BODY_FAILED, wait);
        return Ok(Served::Invalid);
    }
    let Some(code) = single(&pairs, "code") else {
        respond(stream, STATUS_BAD_REQUEST, BODY_FAILED, wait);
        return Ok(Served::Invalid);
    };
    if !looks_like_code(code) {
        respond(stream, STATUS_BAD_REQUEST, BODY_FAILED, wait);
        return Ok(Served::Invalid);
    }
    respond(stream, STATUS_OK, BODY_CONNECTED, wait);
    Ok(Served::Code(code.to_owned()))
}

/// The valid parts of a callback request head.
struct Head<'a> {
    method: &'a str,
    target: &'a str,
    host: &'a str,
}

/// Parse the request line and the `Host` header. Anything unexpected is `None`.
fn parse_head(head: &str) -> Option<Head<'_>> {
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?;
    let target = request_line.next()?;
    let version = request_line.next()?;
    if request_line.next().is_some() {
        return None;
    }
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return None;
    }
    if !target.starts_with('/') {
        return None;
    }

    let mut host = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("host") {
            // Two Host headers are a request-smuggling shape, not a callback.
            if host.is_some() {
                return None;
            }
            let value = value.trim();
            if value.is_empty() {
                return None;
            }
            host = Some(value);
        }
    }
    Some(Head {
        method,
        target,
        host: host?,
    })
}

/// Read the request head, or `None` when it is unreadable, empty or oversized.
///
/// Every read is clamped to the remaining budget and preceded by a cancellation and deadline
/// check, so a trickle is bounded by the deadline and a cancel is noticed within one idle
/// slice. A read that times out abandons just that connection, as before, so one silent client
/// cannot starve the real callback for the rest of the attempt.
fn read_head<S: Timing>(stream: &mut S, wait: &Wait<'_>) -> Result<Option<String>, Error> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        wait.check()?;
        stream.arm(wait.slice());
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(read) => {
                if buffer.len() + read > MAX_REQUEST_BYTES {
                    return Ok(None);
                }
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(end) = head_end(&buffer) {
                    buffer.truncate(end);
                    return Ok(String::from_utf8(buffer).ok());
                }
            }
            // A signal interrupted the read: re-check the budget and try again.
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            // The idle slice expired, so this client has stopped sending. Abandon this
            // connection; the attempt itself continues until the deadline.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None);
            }
            Err(_) => return Ok(None),
        }
    }
}

/// Byte offset just past the blank line that ends the request head.
fn head_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == &b"\r\n\r\n"[..])
        .map(|index| index + 4)
}

/// Decode the query into ordered name/value pairs.
fn parse_query(query: &str) -> Vec<(String, String)> {
    form_urlencoded::parse(query.as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

/// The value of `name`, or `None` when it is absent or given more than once.
///
/// A repeated parameter is ambiguous, so it never wins.
fn single<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let mut found: Option<&'a str> = None;
    for (key, value) in pairs {
        if key != name {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(value.as_str());
    }
    found
}

/// Whether a value can be an authorization code at all.
fn looks_like_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= MAX_CODE_BYTES
        && !code
            .bytes()
            .any(|byte| byte < 0x21 || byte == 0x7f || byte >= 0x80)
}

/// Compare in time independent of the content. The length is not secret.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Answer the browser with a fixed page and close the connection.
///
/// `message` is always one of the constants above; nothing from the request is echoed. Each
/// write is bounded by the budget, and a page is abandoned once the attempt has ended, so a
/// stalled reader cannot extend the attempt.
fn respond<S: Timing>(stream: &mut S, status: &str, message: &str, wait: &Wait<'_>) {
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>Meeting Shield</title></head><body><p>{message}</p></body></html>"
    );
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\
         X-Content-Type-Options: nosniff\r\n\r\n",
        body.len()
    );
    for part in [head.as_bytes(), body.as_bytes()] {
        if wait.check().is_err() {
            return;
        }
        stream.arm(wait.slice());
        let _ = stream.write_all(part);
    }
    if wait.check().is_ok() {
        stream.arm(wait.slice());
        let _ = stream.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io::{self, Cursor, Read, Write};
    use std::rc::Rc;

    use oauth2::{PkceCodeChallenge, PkceCodeVerifier};
    use url::Url;

    use super::super::{Cancel, Config, Error};
    use super::*;

    const PORT: u16 = 51_234;
    const STATE: &str = "expected-state";
    const HOST: &str = "127.0.0.1:51234";

    // -- fixtures ---------------------------------------------------------------------------

    fn config() -> Config {
        Config::new("client-id.apps.googleusercontent.com".to_owned(), None)
    }

    fn get(target: &str) -> Vec<u8> {
        get_with_host(target, HOST)
    }

    fn get_with_host(target: &str, host: &str) -> Vec<u8> {
        format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: test\r\n\r\n").into_bytes()
    }

    fn callback(state: &str) -> Vec<u8> {
        get(&format!("/oauth2redirect?code=the-code&state={state}"))
    }

    /// An in-memory connection: scripted bytes in, everything written collected out.
    struct MemoryStream {
        input: Cursor<Vec<u8>>,
        output: Rc<RefCell<Vec<u8>>>,
    }

    impl MemoryStream {
        fn new(input: Vec<u8>) -> Self {
            Self {
                input: Cursor::new(input),
                output: Rc::new(RefCell::new(Vec::new())),
            }
        }

        fn written(&self) -> String {
            String::from_utf8(self.output.borrow().clone()).expect("response is utf-8")
        }
    }

    impl Read for MemoryStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.input.read(buffer)
        }
    }

    impl Write for MemoryStream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.output.borrow_mut().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Timing for MemoryStream {
        fn arm(&mut self, _slice: Duration) {}
    }

    /// A scripted callback source: no socket, no browser, no sleep.
    struct Scripted {
        connections: VecDeque<Vec<u8>>,
        outputs: Vec<Rc<RefCell<Vec<u8>>>>,
        failure: Option<Error>,
    }

    impl Scripted {
        fn new(connections: Vec<Vec<u8>>) -> Self {
            Self {
                connections: connections.into(),
                outputs: Vec::new(),
                failure: None,
            }
        }

        fn failing(error: Error) -> Self {
            Self {
                connections: VecDeque::new(),
                outputs: Vec::new(),
                failure: Some(error),
            }
        }

        /// Every page written back, in connection order.
        fn responses(&self) -> Vec<String> {
            self.outputs
                .iter()
                .map(|output| {
                    String::from_utf8(output.borrow().clone()).expect("response is utf-8")
                })
                .collect()
        }
    }

    impl CallbackSource for Scripted {
        type Stream = MemoryStream;

        fn port(&self) -> u16 {
            PORT
        }

        fn next(&mut self) -> Result<Option<Self::Stream>, Error> {
            if let Some(error) = self.failure.take() {
                return Err(error);
            }
            let Some(input) = self.connections.pop_front() else {
                return Ok(None);
            };
            let stream = MemoryStream::new(input);
            self.outputs.push(Rc::clone(&stream.output));
            Ok(Some(stream))
        }
    }

    /// A connection that yields one byte per read after a pause, and can cancel the
    /// attempt part-way through, so a test can cross the budget *inside* `read_head`.
    struct Slow {
        input: Cursor<Vec<u8>>,
        output: Rc<RefCell<Vec<u8>>>,
        /// Pause before the first read only; simulates a slow start.
        stall: Option<Duration>,
        /// Pause before every read.
        delay: Duration,
        /// Cancel the attempt once this many bytes have been read.
        cancel_at: Option<(usize, Cancel)>,
        /// Report the idle-slice timeout on every read, as a client that stopped sending.
        idle: bool,
    }

    impl Read for Slow {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.idle {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            if self.input.position() as usize >= self.input.get_ref().len() {
                return Ok(0);
            }
            if let Some(stall) = self.stall.take() {
                std::thread::sleep(stall);
            }
            std::thread::sleep(self.delay);
            let take = buffer.len().min(1);
            let read = self.input.read(&mut buffer[..take])?;
            if let Some((at, cancel)) = &self.cancel_at
                && self.input.position() as usize >= *at
            {
                cancel.cancel();
            }
            Ok(read)
        }
    }

    impl Write for Slow {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.output.borrow_mut().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Timing for Slow {
        fn arm(&mut self, _slice: Duration) {}
    }

    /// A source handing out its [`Slow`] connections in order.
    struct SlowSource {
        connections: VecDeque<Slow>,
        outputs: Vec<Rc<RefCell<Vec<u8>>>>,
    }

    impl SlowSource {
        fn new(input: Vec<u8>, delay: Duration, cancel_at: Option<(usize, Cancel)>) -> Self {
            let mut source = Self {
                connections: VecDeque::new(),
                outputs: Vec::new(),
            };
            source.push(input, delay, cancel_at);
            source
        }

        fn push(&mut self, input: Vec<u8>, delay: Duration, cancel_at: Option<(usize, Cancel)>) {
            let output = Rc::new(RefCell::new(Vec::new()));
            self.connections.push_back(Slow {
                input: Cursor::new(input),
                output: Rc::clone(&output),
                stall: None,
                delay,
                cancel_at,
                idle: false,
            });
            self.outputs.push(output);
        }

        fn stalled(input: Vec<u8>, stall: Duration) -> Self {
            let mut source = Self::new(input, Duration::from_millis(1), None);
            source
                .connections
                .front_mut()
                .expect("one connection")
                .stall = Some(stall);
            source
        }

        /// A silent client first, then the real callback behind it.
        fn idle_then(input: Vec<u8>, delay: Duration) -> Self {
            let mut source = Self::new(input, delay, None);
            let output = Rc::new(RefCell::new(Vec::new()));
            source.connections.push_front(Slow {
                input: Cursor::new(Vec::new()),
                output: Rc::clone(&output),
                stall: None,
                delay: Duration::ZERO,
                cancel_at: None,
                idle: true,
            });
            source.outputs.push(output);
            source
        }

        fn responses(&self) -> Vec<String> {
            self.outputs
                .iter()
                .map(|output| output.borrow().clone())
                .filter(|written| !written.is_empty())
                .map(|written| String::from_utf8(written).expect("response is utf-8"))
                .collect()
        }
    }

    impl CallbackSource for SlowSource {
        type Stream = Slow;

        fn port(&self) -> u16 {
            PORT
        }

        fn next(&mut self) -> Result<Option<Self::Stream>, Error> {
            Ok(self.connections.pop_front())
        }
    }

    /// Serve one request and return the outcome with the page written back.
    fn serve_once(input: Vec<u8>) -> (Served, String) {
        let cancel = Cancel::default();
        let mut stream = MemoryStream::new(input);
        let wait = Wait {
            cancel: &cancel,
            deadline: future_deadline(),
        };
        let served = serve(&mut stream, STATE, HOST, &wait).expect("the budget remains");
        (served, stream.written())
    }

    fn past_deadline() -> Instant {
        Instant::now() - Duration::from_secs(1)
    }

    fn future_deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    // -- authorization request --------------------------------------------------------------

    #[test]
    fn prepare_requests_a_desktop_pkce_code() {
        let prepared = prepare("client-id", "http://127.0.0.1:51234/oauth2redirect")
            .expect("prepare succeeds");

        let url = Url::parse(&prepared.url).expect("url parses");
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("accounts.google.com"));
        assert_eq!(url.path(), "/o/oauth2/v2/auth");

        let pairs = parse_query(url.query().unwrap_or_default());
        assert_eq!(single(&pairs, "response_type"), Some("code"));
        assert_eq!(single(&pairs, "client_id"), Some("client-id"));
        assert_eq!(
            single(&pairs, "redirect_uri"),
            Some("http://127.0.0.1:51234/oauth2redirect")
        );
        assert_eq!(single(&pairs, "code_challenge_method"), Some("S256"));
        assert_eq!(single(&pairs, "access_type"), Some("offline"));
        assert_eq!(single(&pairs, "prompt"), Some("consent"));
        assert_eq!(
            single(&pairs, "scope"),
            Some(&SCOPES.join(" ")[..]),
            "the least-privilege scope set is sent unchanged"
        );
        assert_eq!(
            pairs.iter().filter(|(key, _)| key == "state").count(),
            1,
            "exactly one CSRF state"
        );
        assert_eq!(single(&pairs, "state"), Some(&prepared.state[..]));
        assert!(!prepared.state.is_empty());
        assert!(!prepared.verifier.is_empty());
    }

    #[test]
    fn prepare_challenge_is_the_sha256_of_the_verifier() {
        let prepared = prepare("client-id", "http://127.0.0.1:51234/oauth2redirect")
            .expect("prepare succeeds");
        let challenge = single(
            &parse_query(
                Url::parse(&prepared.url)
                    .expect("url parses")
                    .query()
                    .unwrap_or_default(),
            ),
            "code_challenge",
        )
        .expect("challenge is present")
        .to_owned();

        let verifier = PkceCodeVerifier::new(prepared.verifier.clone());
        let recomputed = PkceCodeChallenge::from_code_verifier_sha256(&verifier);
        assert_eq!(
            recomputed.as_str(),
            challenge,
            "S256, not the plain transformation"
        );
        assert_eq!(challenge.len(), 43, "32 random bytes as unpadded base64url");
        assert_ne!(challenge, prepared.verifier);
    }

    #[test]
    fn prepare_makes_a_fresh_state_and_verifier_per_attempt() {
        let first = prepare("client-id", "http://127.0.0.1:51234/oauth2redirect")
            .expect("prepare succeeds");
        let second = prepare("client-id", "http://127.0.0.1:51234/oauth2redirect")
            .expect("prepare succeeds");
        assert_ne!(first.state, second.state);
        assert_ne!(first.verifier, second.verifier);
    }

    #[test]
    fn client_id_is_trimmed() {
        let config = Config::new("  client-id  ".to_owned(), Some("secret".to_owned()));
        assert_eq!(client_id(&config), Ok("client-id"));
    }

    #[test]
    fn client_id_rejects_a_blank_configuration() {
        for blank in ["", "   ", "\n\t"] {
            let config = Config::new(blank.to_owned(), None);
            assert_eq!(client_id(&config), Err(Error::Configuration));
        }
    }

    #[test]
    fn authorize_returns_cancelled_before_opening_the_browser() {
        let cancel = Cancel::default();
        cancel.cancel();
        let mut opened = false;
        let result = authorize(&config(), &cancel, &mut |_url: &str| {
            opened = true;
            true
        });
        assert_eq!(result.err(), Some(Error::Cancelled));
        assert!(!opened, "no browser, and no listener, after cancellation");
    }

    // -- callback validation ----------------------------------------------------------------

    #[test]
    fn serve_returns_the_code_with_a_fixed_page() {
        let (served, page) = serve_once(callback(STATE));
        assert!(matches!(served, Served::Code(ref code) if code == "the-code"));
        assert!(page.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(page.contains("Content-Length: "));
        assert!(page.contains("Connection: close"));
        assert!(page.contains(BODY_CONNECTED));
        assert!(page.contains("charset=utf-8"));
    }

    #[test]
    fn serve_never_echoes_request_data() {
        let (served, page) = serve_once(get(
            "/oauth2redirect?code=%3Cscript%3Ealert(1)%3C%2Fscript%3E&state=expected-state",
        ));
        assert!(matches!(served, Served::Code(_)));
        assert!(!page.contains("script"));
        assert!(!page.contains("alert"));
        assert!(!page.contains("the-code"));
        assert!(!page.contains(STATE));
    }

    #[test]
    fn serve_reports_a_denied_consent() {
        let (served, page) = serve_once(get(&format!(
            "/oauth2redirect?error=access_denied&state={STATE}"
        )));
        assert!(matches!(served, Served::Denied));
        assert!(page.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(page.contains(BODY_CANCELLED));
        assert!(!page.contains(BODY_CONNECTED));
    }

    #[test]
    fn serve_treats_an_unknown_provider_error_as_an_invalid_answer() {
        let (served, page) = serve_once(get(&format!(
            "/oauth2redirect?error=server_error&state={STATE}"
        )));
        assert!(matches!(served, Served::Invalid));
        assert!(page.contains(BODY_FAILED));
        assert!(!page.contains("server_error"));
    }

    #[test]
    fn serve_ignores_any_other_state() {
        for state in ["other-state", "expected-sta", "expected-state2", ""] {
            let (served, page) =
                serve_once(get(&format!("/oauth2redirect?code=the-code&state={state}")));
            assert!(
                matches!(served, Served::Ignored),
                "state {state:?} must not be accepted"
            );
            assert!(page.starts_with("HTTP/1.1 400 Bad Request\r\n"));
            assert!(!page.contains("the-code"));
        }
    }

    #[test]
    fn serve_ignores_a_missing_state() {
        let (served, _page) = serve_once(get("/oauth2redirect?code=the-code"));
        assert!(matches!(served, Served::Ignored));
    }

    #[test]
    fn serve_ignores_a_repeated_state() {
        let (served, _page) = serve_once(get(&format!(
            "/oauth2redirect?code=the-code&state={STATE}&state={STATE}"
        )));
        assert!(matches!(served, Served::Ignored));
    }

    #[test]
    fn serve_rejects_a_repeated_code() {
        let (served, _page) = serve_once(get(&format!(
            "/oauth2redirect?code=one&code=two&state={STATE}"
        )));
        assert!(matches!(served, Served::Invalid));
    }

    #[test]
    fn serve_rejects_an_empty_or_unusable_code() {
        for query in ["code=", "code=%00", "code=%20", "code=%C3%A9"] {
            let (served, page) = serve_once(get(&format!("/oauth2redirect?{query}&state={STATE}")));
            assert!(
                matches!(served, Served::Invalid),
                "query {query:?} must not yield a code"
            );
            assert!(page.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        }
    }

    #[test]
    fn serve_rejects_a_callback_without_a_code_or_an_error() {
        let (served, _page) = serve_once(get(&format!("/oauth2redirect?state={STATE}")));
        assert!(matches!(served, Served::Invalid));
    }

    #[test]
    fn serve_ignores_any_other_path() {
        for target in ["/", "/favicon.ico", "/oauth2redirect/", "/oauth2redirectx"] {
            let (served, page) = serve_once(get(&format!("{target}?code=c&state={STATE}")));
            assert!(
                matches!(served, Served::Ignored),
                "path {target:?} must not be accepted"
            );
            assert!(page.starts_with("HTTP/1.1 404 Not Found\r\n"));
        }
    }

    #[test]
    fn serve_requires_its_own_host_header() {
        for host in [
            "localhost:51234",
            "127.0.0.1",
            "127.0.0.1:51235",
            "[::1]:51234",
        ] {
            let (served, _page) = serve_once(get_with_host(
                &format!("/oauth2redirect?code=c&state={STATE}"),
                host,
            ));
            assert!(
                matches!(served, Served::Ignored),
                "host {host:?} must not be accepted"
            );
        }
    }

    #[test]
    fn serve_ignores_a_request_without_a_host_header() {
        let request = format!("GET /oauth2redirect?code=c&state={STATE} HTTP/1.1\r\n\r\n");
        let (served, _page) = serve_once(request.into_bytes());
        assert!(matches!(served, Served::Ignored));
    }

    #[test]
    fn serve_ignores_a_repeated_host_header() {
        let request = format!(
            "GET /oauth2redirect?code=c&state={STATE} HTTP/1.1\r\nHost: {HOST}\r\nHost: {HOST}\r\n\r\n"
        );
        let (served, _page) = serve_once(request.into_bytes());
        assert!(matches!(served, Served::Ignored));
    }

    #[test]
    fn serve_ignores_a_method_other_than_get() {
        let request = format!(
            "POST /oauth2redirect?code=c&state={STATE} HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: 0\r\n\r\n"
        );
        let (served, page) = serve_once(request.into_bytes());
        assert!(matches!(served, Served::Ignored));
        assert!(page.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
    }

    #[test]
    fn serve_ignores_a_malformed_request() {
        for request in [
            "".as_bytes().to_vec(),
            b"garbage".to_vec(),
            b"GET\r\n\r\n".to_vec(),
            format!("GET /oauth2redirect?code=c&state={STATE} HTTP/2.0\r\nHost: {HOST}\r\n\r\n")
                .into_bytes(),
            format!("GET http://evil/oauth2redirect?code=c&state={STATE} HTTP/1.1\r\nHost: {HOST}\r\n\r\n")
                .into_bytes(),
            format!("GET /oauth2redirect?code=c&state={STATE} HTTP/1.1\r\nBrokenHeader\r\n\r\n")
                .into_bytes(),
        ] {
            let (served, page) = serve_once(request);
            assert!(matches!(served, Served::Ignored));
            assert!(page.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        }
    }

    #[test]
    fn serve_accepts_http_1_0() {
        let request = format!(
            "GET /oauth2redirect?code=the-code&state={STATE} HTTP/1.0\r\nHost: {HOST}\r\n\r\n"
        );
        let (served, _page) = serve_once(request.into_bytes());
        assert!(matches!(served, Served::Code(ref code) if code == "the-code"));
    }

    #[test]
    fn serve_ignores_an_oversized_request() {
        let mut request = format!("GET /oauth2redirect?state={STATE}&padding=").into_bytes();
        request.extend(std::iter::repeat_n(b'a', MAX_REQUEST_BYTES + 1));
        let (served, page) = serve_once(request);
        assert!(matches!(served, Served::Ignored));
        assert!(page.starts_with("HTTP/1.1 400 Bad Request\r\n"));
    }

    // -- waiting ----------------------------------------------------------------------------

    #[test]
    fn wait_for_callback_ignores_noise_before_the_real_callback() {
        let mut source = Scripted::new(vec![
            get("/favicon.ico"),
            get_with_host(
                &format!("/oauth2redirect?code=c&state={STATE}"),
                "localhost:51234",
            ),
            callback("some-other-state"),
            callback(STATE),
        ]);
        let cancel = Cancel::default();
        let code = wait_for_callback(&mut source, STATE, &cancel, future_deadline())
            .expect("the real callback is accepted");
        assert_eq!(code, "the-code");
        assert_eq!(source.responses().len(), 4, "every connection is answered");
    }

    #[test]
    fn wait_for_callback_reports_a_denied_consent() {
        let mut source = Scripted::new(vec![get(&format!(
            "/oauth2redirect?error=access_denied&state={STATE}"
        ))]);
        let cancel = Cancel::default();
        assert_eq!(
            wait_for_callback(&mut source, STATE, &cancel, future_deadline()).err(),
            Some(Error::Denied)
        );
    }

    #[test]
    fn wait_for_callback_reports_an_unusable_answer() {
        let mut source = Scripted::new(vec![get(&format!("/oauth2redirect?state={STATE}"))]);
        let cancel = Cancel::default();
        assert_eq!(
            wait_for_callback(&mut source, STATE, &cancel, future_deadline()).err(),
            Some(Error::InvalidResponse)
        );
    }

    #[test]
    fn wait_for_callback_stops_as_soon_as_it_is_cancelled() {
        let mut source = Scripted::new(vec![callback(STATE)]);
        let cancel = Cancel::default();
        cancel.cancel();
        assert_eq!(
            wait_for_callback(&mut source, STATE, &cancel, future_deadline()).err(),
            Some(Error::Cancelled)
        );
        assert!(
            source.responses().is_empty(),
            "a cancelled attempt touches no connection"
        );
    }

    #[test]
    fn wait_for_callback_times_out() {
        let mut source = Scripted::new(vec![callback(STATE)]);
        let cancel = Cancel::default();
        assert_eq!(
            wait_for_callback(&mut source, STATE, &cancel, past_deadline()).err(),
            Some(Error::Timeout)
        );
        assert!(source.responses().is_empty());
    }

    #[test]
    fn wait_for_callback_gives_up_after_too_much_noise() {
        let noise = vec![get("/favicon.ico"); MAX_IGNORED_CALLBACKS as usize];
        let mut source = Scripted::new(noise);
        let cancel = Cancel::default();
        assert_eq!(
            wait_for_callback(&mut source, STATE, &cancel, future_deadline()).err(),
            Some(Error::Callback)
        );
        assert_eq!(source.responses().len(), MAX_IGNORED_CALLBACKS as usize);
    }

    #[test]
    fn wait_for_callback_reports_a_listener_failure() {
        let mut source = Scripted::failing(Error::Network);
        let cancel = Cancel::default();
        assert_eq!(
            wait_for_callback(&mut source, STATE, &cancel, future_deadline()).err(),
            Some(Error::Network)
        );
    }

    // -- budget: cancellation and the absolute deadline inside a connection ----------------

    /// A deadline crossed while the request is still arriving must end the attempt.
    #[test]
    fn a_deadline_reached_mid_request_ends_the_attempt() {
        let mut source = SlowSource::new(callback(STATE), Duration::from_millis(5), None);
        let cancel = Cancel::default();
        let deadline = Instant::now() + Duration::from_millis(40);
        assert_eq!(
            wait_for_callback(&mut source, STATE, &cancel, deadline).err(),
            Some(Error::Timeout)
        );
        assert!(
            source.responses().is_empty(),
            "no page is written after the attempt has ended"
        );
    }

    /// A cancel that lands while the request is arriving must end the attempt.
    #[test]
    fn a_cancel_mid_request_stops_the_attempt() {
        let cancel = Cancel::default();
        let mut source = SlowSource::new(
            callback(STATE),
            Duration::from_millis(5),
            Some((10, cancel.clone())),
        );
        assert_eq!(
            wait_for_callback(&mut source, STATE, &cancel, future_deadline()).err(),
            Some(Error::Cancelled)
        );
        assert!(
            source.responses().is_empty(),
            "a cancelled attempt answers no page"
        );
    }

    /// A cancel that lands after the last byte but before the attempt completes still wins.
    #[test]
    fn a_cancel_at_completion_wins_over_the_code() {
        let request = callback(STATE);
        let cancel = Cancel::default();
        let mut source = SlowSource::new(
            request.clone(),
            Duration::from_millis(5),
            Some((request.len(), cancel.clone())),
        );
        assert_eq!(
            wait_for_callback(&mut source, STATE, &cancel, future_deadline()).err(),
            Some(Error::Cancelled)
        );
        assert!(
            source.responses().is_empty(),
            "the browser is never told the sign-in connected"
        );
    }

    /// A stalled client must not stretch the attempt past its absolute deadline.
    #[test]
    fn a_stalled_read_cannot_outlive_the_deadline() {
        let mut source = SlowSource::stalled(callback(STATE), Duration::from_millis(80));
        let cancel = Cancel::default();
        let deadline = Instant::now() + Duration::from_millis(20);
        assert_eq!(
            wait_for_callback(&mut source, STATE, &cancel, deadline).err(),
            Some(Error::Timeout)
        );
        assert!(source.responses().is_empty());
    }

    /// A silent client is dropped after the idle slice, so it cannot starve the real callback
    /// for the rest of the attempt.
    #[test]
    fn a_silent_connection_is_abandoned_for_the_real_callback() {
        let mut source = SlowSource::idle_then(callback(STATE), Duration::from_millis(1));
        let cancel = Cancel::default();
        let code = wait_for_callback(&mut source, STATE, &cancel, future_deadline())
            .expect("the real callback still arrives");
        assert_eq!(code, "the-code");
        assert_eq!(
            source.responses().len(),
            2,
            "the silent client is answered bad request, then the real callback"
        );
    }

    /// Every outcome a request can produce must respect the deadline, not only success.
    #[test]
    fn every_callback_outcome_observes_the_deadline() {
        let requests = [
            callback(STATE),
            get(&format!(
                "/oauth2redirect?error=access_denied&state={STATE}"
            )),
            get(&format!("/oauth2redirect?state={STATE}")),
            get("/favicon.ico"),
        ];
        for request in requests {
            let mut source = SlowSource::new(request, Duration::from_millis(5), None);
            let cancel = Cancel::default();
            let deadline = Instant::now() + Duration::from_millis(40);
            assert_eq!(
                wait_for_callback(&mut source, STATE, &cancel, deadline).err(),
                Some(Error::Timeout),
                "every outcome stops at the deadline"
            );
            assert!(source.responses().is_empty(), "and answers no page");
        }
    }

    /// Every outcome a request can produce must respect cancellation as well.
    #[test]
    fn every_callback_outcome_observes_cancellation() {
        let requests = [
            callback(STATE),
            get(&format!(
                "/oauth2redirect?error=access_denied&state={STATE}"
            )),
            get(&format!("/oauth2redirect?state={STATE}")),
            get("/favicon.ico"),
        ];
        for request in requests {
            let cancel = Cancel::default();
            let mut source = SlowSource::new(
                request,
                Duration::from_millis(5),
                Some((10, cancel.clone())),
            );
            assert_eq!(
                wait_for_callback(&mut source, STATE, &cancel, future_deadline()).err(),
                Some(Error::Cancelled),
                "every outcome stops when cancelled"
            );
            assert!(source.responses().is_empty(), "and answers no page");
        }
    }

    // -- helpers ----------------------------------------------------------------------------

    #[test]
    fn constant_time_comparison_is_exact() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }
}
