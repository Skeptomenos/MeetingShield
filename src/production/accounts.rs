//! Account connection: the injected Google provider, run off the Rune thread.
//!
//! Owner: accounts worker. `src/production.rs` (production worker) declares `pub mod
//! accounts;`, holds one [`Runtime`] per session and drives it. Nothing else may call the
//! provider's account methods directly.
//!
//! The provider itself is [`crate::google::Provider`], published in
//! `_planning/plans/rune-google-contract.md`: `accounts`, `connect`, `remove`, `transport`
//! and `reconnect_required`. This module owns the thread, the queue and the session-facing
//! reporting. It never constructs the production provider; the session injects it.
//!
//! # Contract for the production worker
//!
//! ```ignore
//! let provider: Arc<dyn google::Provider> = /* one per session */;
//! let mut accounts = accounts::Runtime::new(
//!     Arc::clone(&provider),
//!     Arc::new(|url| browser.open_url(url).is_ok()), // the authorization URL, once
//! );
//! accounts.set_wake(waker);            // optional: end the host's idle wait
//! accounts.recover();                  // launch: read the local account inventory
//! accounts.connect(None);              // a new sign-in
//! accounts.connect(Some(id));          // renew one account
//! accounts.remove(id);                 // a confirmed removal
//! accounts.cancel();                   // the person pressed Cancel
//! while let Some(completion) = accounts.take() { /* apply, then request a refresh */ }
//! let working = accounts.busy();       // retain the provider until all operations settle
//! let transport = accounts.provider().transport(); // hand to sync::Runtime::new
//! ```
//!
//! * [`Runtime::recover`], [`Runtime::connect`], [`Runtime::remove`], [`Runtime::take`],
//!   [`Runtime::busy`] and [`Runtime::cancel`] never block and never call the provider.
//!   Every provider call runs on one worker thread, so the person can always act.
//! * `accounts()` reads the inventory, `connect` may wait for the browser and the OAuth
//!   callback, and `remove` is local. All three are blocking calls and all three are off
//!   the Rune thread.
//! * Requests are **serialized**: exactly one provider call runs at a time. They are also
//!   **coalesced** per subject. A connect already queued or running is replaced by the next
//!   connect, a removal by the next removal of the same account, a recovery by the next
//!   recovery. An attempt a later one replaced is skipped when the worker reaches it, not
//!   called: a double-click cannot open two sign-in windows.
//! * Every sign-in carries its **own** [`google::Cancel`] handle, as the provider contract
//!   requires. [`Runtime::cancel`] signals the handles of the sign-ins that are still
//!   outstanding, running or queued, and nothing else: an inventory read and a confirmed
//!   removal carry no handle and are never cancelled, so they always answer.
//! * A sign-in cancelled before the worker reached it is answered [`Error::Cancelled`]
//!   without touching the provider. Once started, the provider determines whether
//!   cancellation beat the durable save. A previous attempt's successful commit
//!   updates inventory without ending a newer sign-in.
//! * The completion is queued and then the host wake runs, on the worker thread. The hook
//!   must be cheap and must not touch [`crate::state::State`].
//! * If the worker ends — a panic inside the provider, or a thread that could not start —
//!   every outstanding request is answered [`Error::Timeout`], because the attempt will
//!   never complete, and later requests return `false`. The runtime fails closed; it never
//!   reports work it cannot do.
//! * Dropping the runtime closes the job channel and ends the worker after the call in
//!   flight. It never joins, so quitting cannot block on a sign-in.
//!
//! # Publishing the inventory
//!
//! [`Completion::Recovered`] is the only inventory this runtime reports; a successful
//! [`Completion::Connected`] names the one account the provider published, and the session
//! adds it. Nothing here invents, renames or deletes a record. `remove` is local and scoped
//! to the account id the session confirmed; a failure keeps the previous inventory.
//!
//! # What this module does not do
//!
//! No credentials, no Keychain, no browser, no network, no OAuth, no transport. The
//! provider does all of that behind [`crate::google::Provider`]; this module moves it off
//! the UI thread and reports what it answered. The tests inject a synthetic provider and
//! touch nothing.

use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use shield_engine::sync::Account;

use super::sync::Wake;
use crate::google::{Cancel, Error, Provider};

/// What one request answered, for the session to apply.
///
/// `Connected` echoes the account the session asked for (`None` for a new sign-in,
/// `Some(id)` for a renewal), so a late answer can never be applied to another account.
#[derive(Clone, Debug, PartialEq)]
pub enum Completion {
    /// The local inventory the provider reports.
    Recovered(Result<Vec<Account>, Error>),
    /// A sign-in or renewal, with the account the session asked to renew.
    Connected(Option<String>, Result<Account, Error>),
    /// An older attempt committed before the next sign-in could run.
    PreviousCommit(Option<String>, Account),
    /// A removal, with the account id the session confirmed.
    Removed(String, Result<(), Error>),
}

/// Which pending request a generation belongs to.
///
/// A new request replaces an older one of the same subject; different subjects never
/// supersede each other. A connect is one subject whatever the expected account: the person
/// signs in to one account at a time, and a new intent replaces the old.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Subject {
    Recover,
    Connect,
    Remove(String),
}

/// One unit of work for the worker thread.
struct Job {
    generation: u64,
    request: Request,
}

enum Request {
    Recover,
    Connect {
        expected: Option<String>,
        attempt: Cancel,
    },
    Remove {
        id: String,
    },
}

impl Request {
    fn subject(&self) -> Subject {
        match self {
            Self::Recover => Subject::Recover,
            Self::Connect { .. } => Subject::Connect,
            Self::Remove { id } => Subject::Remove(id.clone()),
        }
    }
}

/// One outstanding request of a subject.
#[derive(Clone, Debug)]
struct Pending {
    generation: u64,
    /// The account a connect was asked to renew; `None` for a new sign-in.
    expected: Option<String>,
}

/// One worker answer, tagged with the generation that produced it.
struct Done {
    generation: u64,
    completion: Completion,
}

/// The non-blocking account runtime.
///
/// Construct once per session, then drive from the host's poll. See the module docs for the
/// contract.
pub struct Runtime {
    provider: Arc<dyn Provider>,
    jobs: Sender<Job>,
    completions: Receiver<Done>,
    /// Kept so the worker is named and its lifetime is explicit; dropping the sender ends
    /// it. The runtime never joins on drop, so quitting cannot block on a sign-in.
    _worker: Option<JoinHandle<()>>,
    wake: Arc<Mutex<Option<Wake>>>,
    /// The newest generation per subject. An empty map means nothing is outstanding.
    latest: Arc<Mutex<BTreeMap<Subject, Pending>>>,
    /// Every sign-in attempt still outstanding, by generation.
    ///
    /// `cancel` reaches these and nothing else; an entry is dropped when its answer is
    /// taken. Cancellation never rolls back an earlier commit.
    attempts: BTreeMap<u64, Cancel>,
    generation: u64,
    /// Answers synthesised after the worker was lost, already accepted.
    synthesised: VecDeque<Completion>,
    /// The worker ended or never started. No provider call can run.
    lost: bool,
}

impl Runtime {
    /// A runtime over the session's provider and the host's way of opening a URL.
    ///
    /// `open` receives the authorization URL once per sign-in and returns whether the
    /// browser accepted it. It must not log or retain the URL. The provider is cloned for
    /// the worker; the runtime keeps it for [`Runtime::provider`].
    ///
    /// A thread that cannot start leaves the runtime lost: every later request returns
    /// `false`, and an outstanding request is answered [`Error::Timeout`].
    pub fn new(provider: Arc<dyn Provider>, open: Arc<dyn Fn(&str) -> bool + Send + Sync>) -> Self {
        let (jobs, job_receiver) = mpsc::channel::<Job>();
        let (done_sender, completions) = mpsc::channel::<Done>();
        let wake: Arc<Mutex<Option<Wake>>> = Arc::new(Mutex::new(None));
        let latest: Arc<Mutex<BTreeMap<Subject, Pending>>> = Arc::new(Mutex::new(BTreeMap::new()));

        let worker_provider = Arc::clone(&provider);
        let worker_latest = Arc::clone(&latest);
        let worker_wake = Arc::clone(&wake);
        let worker = thread::Builder::new()
            .name("meeting-shield-accounts".to_string())
            .spawn(move || {
                run(
                    worker_provider,
                    open,
                    job_receiver,
                    done_sender,
                    worker_latest,
                    worker_wake,
                )
            })
            .ok();

        let lost = worker.is_none();
        Self {
            provider,
            jobs,
            completions,
            _worker: worker,
            wake,
            latest,
            attempts: BTreeMap::new(),
            generation: 0,
            synthesised: VecDeque::new(),
            lost,
        }
    }

    /// The provider this runtime drives, for `transport()` and `reconnect_required()`.
    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    /// Registers the host wake, called on the worker thread after a completion is queued.
    pub fn set_wake(&mut self, wake: Wake) {
        *lock(&self.wake) = Some(wake);
    }

    /// Asks the provider for the local account inventory, without blocking.
    ///
    /// Returns `true` when the request was queued. A later recovery replaces an older read.
    pub fn recover(&mut self) -> bool {
        self.enqueue(Request::Recover)
    }

    /// Asks the provider to sign in (`None`) or renew `expected`, without blocking.
    ///
    /// Queued attempts are replaced. An already running attempt can still commit.
    pub fn connect(&mut self, expected: Option<String>) -> bool {
        self.enqueue(Request::Connect {
            expected,
            attempt: Cancel::default(),
        })
    }

    /// Asks the provider to remove `id`'s local record, without blocking.
    ///
    /// Returns `true` when the request was queued. A removal queued for the same account is
    /// replaced by this one.
    pub fn remove(&mut self, id: String) -> bool {
        self.enqueue(Request::Remove { id })
    }

    /// Cancels every outstanding sign-in: the one in flight and the ones still queued.
    ///
    /// Each attempt's own [`Cancel`] handle is signalled, so a blocking network wait can
    /// stop. The provider reports the outcome of an in-progress save. An inventory read and a
    /// confirmed removal carry no handle and are never cancelled: they always answer.
    pub fn cancel(&mut self) {
        for attempt in std::mem::take(&mut self.attempts).into_values() {
            attempt.cancel();
        }
    }

    /// Takes the next completion for the session, without blocking.
    ///
    /// Superseded attempts can still report a durable commit.
    pub fn take(&mut self) -> Option<Completion> {
        // A worker that already ended answered everything it could; its synthesised
        // answers come first and the channel behind them is dead.
        if let Some(completion) = self.synthesised.pop_front() {
            return Some(completion);
        }
        loop {
            match self.completions.try_recv() {
                Ok(done) => {
                    if let Some(completion) = self.accept(done) {
                        return Some(completion);
                    }
                }
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    self.note_worker_lost();
                    return self.synthesised.pop_front();
                }
            }
        }
    }

    /// Keep the provider until every operation has settled on the host. Even
    /// inventory recovery can write cleanup metadata. Never filter by subject:
    /// the serial worker finishes an older job before its replacement can settle.
    /// Sign-in UI uses `warnings.connecting` independently.
    pub fn busy(&self) -> bool {
        !self.synthesised.is_empty() || !lock(&self.latest).is_empty()
    }

    /// Waits for exactly one worker answer and applies the same filtering as
    /// [`Runtime::take`]. Test builds only.
    ///
    /// This is an event wait, not a sleep or a poll: each job produces exactly one answer, so
    /// a test that awaited the provider's start settles deterministically.
    #[cfg(test)]
    pub fn settle(&mut self) -> Option<Completion> {
        if let Some(completion) = self.synthesised.pop_front() {
            return Some(completion);
        }
        if self.lost {
            return None;
        }
        match self.completions.recv_timeout(SETTLE_TIMEOUT) {
            Ok(done) => self.accept(done),
            Err(_) => {
                self.note_worker_lost();
                self.synthesised.pop_front()
            }
        }
    }

    // -- internals ------------------------------------------------------------------

    /// Queues one request and remembers it as the newest of its subject.
    fn enqueue(&mut self, request: Request) -> bool {
        if self.lost {
            return false;
        }
        let generation = self.generation.wrapping_add(1);
        self.generation = generation;
        let subject = request.subject();
        let expected = match &request {
            Request::Connect { expected, .. } => expected.clone(),
            _ => None,
        };
        if let Request::Connect { attempt, .. } = &request {
            self.attempts.insert(generation, attempt.clone());
        }
        lock(&self.latest).insert(
            subject,
            Pending {
                generation,
                expected,
            },
        );
        if self
            .jobs
            .send(Job {
                generation,
                request,
            })
            .is_err()
        {
            self.note_worker_lost();
            return false;
        }
        true
    }

    /// Keep a newer attempt pending when an older write succeeds.
    fn accept(&mut self, done: Done) -> Option<Completion> {
        let subject = match &done.completion {
            Completion::Recovered(_) => Subject::Recover,
            Completion::Connected(..) => Subject::Connect,
            Completion::PreviousCommit(..) => return None,
            Completion::Removed(id, _) => Subject::Remove(id.clone()),
        };
        self.attempts.remove(&done.generation);
        let mut latest = lock(&self.latest);
        if latest.get(&subject).map(|pending| pending.generation) != Some(done.generation) {
            return match done.completion {
                Completion::Connected(expected, Ok(account)) => {
                    Some(Completion::PreviousCommit(expected, account))
                }
                _ => None,
            };
        }
        latest.remove(&subject);
        drop(latest);
        Some(done.completion)
    }

    /// Answers every outstanding request because no provider call can run again.
    fn note_worker_lost(&mut self) {
        if self.lost {
            return;
        }
        self.lost = true;
        self.attempts.clear();
        let mut latest = lock(&self.latest);
        for (subject, pending) in latest.iter() {
            self.synthesised.push_back(match subject {
                Subject::Recover => Completion::Recovered(Err(Error::Timeout)),
                Subject::Connect => {
                    Completion::Connected(pending.expected.clone(), Err(Error::Timeout))
                }
                Subject::Remove(id) => Completion::Removed(id.clone(), Err(Error::Timeout)),
            });
        }
        latest.clear();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long [`Runtime::settle`] waits for the worker. Test builds only.
#[cfg(test)]
const SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The worker: one provider call at a time, for as long as jobs arrive.
///
/// A job whose subject a later request replaced is skipped without a call. A sign-in whose
/// attempt was cancelled before the worker reached it is answered without a call; nothing
/// else is ever cancelled.
fn run(
    provider: Arc<dyn Provider>,
    open: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    jobs: Receiver<Job>,
    done: Sender<Done>,
    latest: Arc<Mutex<BTreeMap<Subject, Pending>>>,
    wake: Arc<Mutex<Option<Wake>>>,
) {
    while let Ok(job) = jobs.recv() {
        if !is_current(&latest, &job) {
            continue;
        }
        let completion = answer(provider.as_ref(), open.as_ref(), &job.request);
        if done
            .send(Done {
                generation: job.generation,
                completion,
            })
            .is_err()
        {
            break;
        }
        if let Some(wake) = lock(&wake).clone() {
            wake();
        }
    }
}

/// Whether this job is still the newest request of its subject.
fn is_current(latest: &Mutex<BTreeMap<Subject, Pending>>, job: &Job) -> bool {
    lock(latest)
        .get(&job.request.subject())
        .map(|pending| pending.generation)
        == Some(job.generation)
}

/// Runs one request against the provider. Blocking; worker thread only.
///
/// Only a sign-in consults a cancellation handle. An inventory read and a confirmed removal
/// always run and always answer.
fn answer(
    provider: &dyn Provider,
    open: &(dyn Fn(&str) -> bool + Send + Sync),
    request: &Request,
) -> Completion {
    match request {
        Request::Recover => Completion::Recovered(provider.accounts()),
        Request::Connect { expected, attempt } => {
            if attempt.is_cancelled() {
                return Completion::Connected(expected.clone(), Err(Error::Cancelled));
            }
            let mut open = |url: &str| open(url);
            let answer = provider.connect(expected.as_deref(), attempt, &mut open);
            Completion::Connected(expected.clone(), answer)
        }
        Request::Remove { id } => Completion::Removed(id.clone(), provider.remove(id)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread::{self, ThreadId};
    use std::time::Duration;

    use shield_engine::sync::Account;

    use super::{Completion, Runtime, Wake};
    use crate::google::{Cancel, Error, Provider};

    /// Generous: only a broken implementation waits this long.
    const WAIT: Duration = Duration::from_secs(10);
    /// The authorization URL the synthetic provider asks the host to open.
    const AUTH_URL: &str = "https://accounts.example.test/authorize?state=synthetic";
    /// The id the synthetic provider invents when no expected account was given.
    const NEW: &str = "acct-new";

    /// Releases the one call the fake is holding at its gate.
    #[derive(Clone, Copy, Debug)]
    enum Gate {
        Release,
    }

    /// What the synthetic provider answers when it is not cancelled.
    #[derive(Clone, Default)]
    struct Answers {
        inventory: Vec<Account>,
        recover_error: Option<Error>,
        connect_error: Option<Error>,
        remove_error: Option<Error>,
    }

    /// The test's hold on the next provider call.
    ///
    /// [`GateSlot::hold`] arms exactly one block; a call that finds nothing armed answers
    /// immediately. A test that needs ordering arms it before its request and releases it
    /// after it has observed everything it needs.
    #[derive(Clone)]
    struct GateSlot {
        receiver: Arc<StdMutex<Option<Receiver<Gate>>>>,
        sender: Arc<StdMutex<Option<Sender<Gate>>>>,
    }

    impl GateSlot {
        fn new() -> Self {
            Self {
                receiver: Arc::new(StdMutex::new(None)),
                sender: Arc::new(StdMutex::new(None)),
            }
        }

        fn hold(&self) {
            let (sender, receiver) = mpsc::channel();
            *self.receiver.lock().unwrap() = Some(receiver);
            *self.sender.lock().unwrap() = Some(sender);
        }

        fn release(&self) {
            if let Some(sender) = self.sender.lock().unwrap().take() {
                let _ = sender.send(Gate::Release);
            }
        }

        /// Blocks until the test releases the call, when one was armed.
        fn wait(&self) {
            if let Some(receiver) = self.receiver.lock().unwrap().take() {
                let _ = receiver.recv_timeout(WAIT);
            }
        }
    }

    /// A synthetic account service that records calls and can be held mid-call.
    struct Fake {
        records: Arc<StdMutex<Vec<String>>>,
        threads: Arc<StdMutex<HashSet<ThreadId>>>,
        live: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        started: Sender<()>,
        gate: GateSlot,
        answers: Arc<StdMutex<Answers>>,
        panic: Arc<AtomicBool>,
    }

    impl Provider for Fake {
        fn accounts(&self) -> Result<Vec<Account>, Error> {
            self.record("accounts".to_string());
            // One lock for both arms: the guard of a match scrutinee lives through the
            // whole match, so locking again in an arm would deadlock.
            let answers = self.answers.lock().unwrap();
            let answer = match answers.recover_error {
                Some(error) => Err(error),
                None => Ok(answers.inventory.clone()),
            };
            drop(answers);
            self.run(answer)
        }

        fn connect(
            &self,
            expected: Option<&str>,
            cancel: &Cancel,
            open: &mut dyn FnMut(&str) -> bool,
        ) -> Result<Account, Error> {
            self.record(format!("connect:{}", expected.unwrap_or("-")));
            let opened = open(AUTH_URL);
            let answer = if !opened {
                Err(Error::Browser)
            } else {
                match self.answers.lock().unwrap().connect_error {
                    Some(error) => Err(error),
                    None => Ok(account(expected.unwrap_or(NEW))),
                }
            };
            let result = self.run(answer);
            if cancel.is_cancelled() {
                Err(Error::Cancelled)
            } else {
                result
            }
        }

        fn remove(&self, account: &str) -> Result<(), Error> {
            self.record(format!("remove:{account}"));
            let answer = match self.answers.lock().unwrap().remove_error {
                Some(error) => Err(error),
                None => Ok(()),
            };
            self.run(answer)
        }

        fn transport(&self) -> Box<dyn shield_engine::sync::Transport + Send> {
            panic!("the account runtime never builds a transport");
        }

        fn reconnect_required(&self) -> Vec<String> {
            Vec::new()
        }
    }

    impl Fake {
        fn record(&self, call: String) {
            self.threads.lock().unwrap().insert(thread::current().id());
            self.records.lock().unwrap().push(call);
        }

        /// Counts the call in flight, optionally holds it at the gate, then answers.
        fn run<T>(&self, answer: Result<T, Error>) -> Result<T, Error> {
            let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(live, Ordering::SeqCst);
            let _ = self.started.send(());
            if self.panic.load(Ordering::SeqCst) {
                // A synthetic provider failure. Expected stderr in the lost-worker test.
                panic!("synthetic account provider failure");
            }
            self.gate.wait();
            self.live.fetch_sub(1, Ordering::SeqCst);
            answer
        }
    }

    /// The test's end of the fake: call records, the gate, the host's `open` and the
    /// provider the runtime was given.
    struct Handles {
        records: Arc<StdMutex<Vec<String>>>,
        threads: Arc<StdMutex<HashSet<ThreadId>>>,
        peak: Arc<AtomicUsize>,
        started: Receiver<()>,
        gate: GateSlot,
        answers: Arc<StdMutex<Answers>>,
        panic: Arc<AtomicBool>,
        opened: Arc<StdMutex<Vec<String>>>,
        accept_open: Arc<AtomicBool>,
        provider: Arc<dyn Provider>,
    }

    impl Handles {
        fn build() -> (Runtime, Self) {
            let records: Arc<StdMutex<Vec<String>>> = Arc::default();
            let threads: Arc<StdMutex<HashSet<ThreadId>>> = Arc::default();
            let live = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let answers: Arc<StdMutex<Answers>> = Arc::default();
            let panic = Arc::new(AtomicBool::new(false));
            let opened: Arc<StdMutex<Vec<String>>> = Arc::default();
            let accept_open = Arc::new(AtomicBool::new(true));
            let (started, started_rx) = mpsc::channel();
            let gate = GateSlot::new();
            let fake = Fake {
                records: Arc::clone(&records),
                threads: Arc::clone(&threads),
                live,
                peak: Arc::clone(&peak),
                started,
                gate: gate.clone(),
                answers: Arc::clone(&answers),
                panic: Arc::clone(&panic),
            };
            let provider: Arc<dyn Provider> = Arc::new(fake);
            let sink = Arc::clone(&opened);
            let accept = Arc::clone(&accept_open);
            let open: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |url: &str| {
                sink.lock().unwrap().push(url.to_string());
                accept.load(Ordering::SeqCst)
            });
            let runtime = Runtime::new(Arc::clone(&provider), open);
            let handles = Self {
                records,
                threads,
                peak,
                started: started_rx,
                gate,
                answers,
                panic,
                opened,
                accept_open,
                provider,
            };
            (runtime, handles)
        }

        /// Blocks until the provider has entered its next call.
        fn started(&self) {
            self.started
                .recv_timeout(WAIT)
                .expect("the provider was never called");
        }

        /// Arms the gate so the next provider call blocks until [`Handles::release`].
        fn hold(&self) {
            self.gate.hold();
        }

        /// Lets the call held at the gate answer.
        fn release(&self) {
            self.gate.release();
        }

        fn calls(&self) -> Vec<String> {
            self.records.lock().unwrap().clone()
        }
    }

    fn account(id: &str) -> Account {
        Account {
            id: id.to_string(),
            display_name: "Synthetic Account".to_string(),
        }
    }

    /// The host wake plus the channel that observes it.
    fn wake_channel() -> (Wake, Receiver<()>) {
        let (sender, receiver) = mpsc::channel();
        let wake: Wake = Arc::new(move || {
            let _ = sender.send(());
        });
        (wake, receiver)
    }

    #[test]
    fn an_idle_runtime_reports_nothing() {
        let (mut runtime, _handles) = Handles::build();
        assert!(!runtime.busy());
        assert_eq!(runtime.take(), None);
    }

    #[test]
    fn the_runtime_drives_the_session_provider() {
        let (runtime, handles) = Handles::build();
        assert!(
            Arc::ptr_eq(runtime.provider(), &handles.provider),
            "the session hands its one provider to the runtime"
        );
    }

    #[test]
    fn connect_runs_off_the_rune_thread_and_echoes_the_expectation() {
        let (mut runtime, handles) = Handles::build();
        let (wake, woken) = wake_channel();
        runtime.set_wake(wake);

        assert!(runtime.connect(Some("acct-work".to_string())));
        assert!(runtime.busy(), "a queued connect is outstanding");
        woken
            .recv_timeout(WAIT)
            .expect("the worker never woke the host");

        assert_eq!(handles.calls(), vec!["connect:acct-work"]);
        assert!(
            !handles
                .threads
                .lock()
                .unwrap()
                .contains(&thread::current().id()),
            "the provider must not run on the Rune thread"
        );
        assert_eq!(
            runtime.take(),
            Some(Completion::Connected(
                Some("acct-work".to_string()),
                Ok(account("acct-work"))
            ))
        );
        assert!(!runtime.busy());
        assert_eq!(runtime.take(), None, "one call, one completion");
    }

    #[test]
    fn the_host_opens_the_authorization_url_once() {
        let (mut runtime, handles) = Handles::build();

        assert!(runtime.connect(None));
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(None, Ok(account(NEW))))
        );
        assert_eq!(
            handles.opened.lock().unwrap().clone(),
            vec![AUTH_URL.to_string()],
            "the provider asks the host to open the link, exactly once"
        );
    }

    #[test]
    fn a_refused_authorization_url_fails_the_sign_in() {
        let (mut runtime, handles) = Handles::build();
        handles.accept_open.store(false, Ordering::SeqCst);

        assert!(runtime.connect(None));
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(None, Err(Error::Browser))),
            "a browser that refused the link fails closed"
        );
    }

    #[test]
    fn connect_returns_before_the_provider_answers() {
        let (mut runtime, handles) = Handles::build();
        handles.hold();

        assert!(runtime.connect(None), "the request is queued, not awaited");
        handles.started();
        assert!(runtime.busy(), "the call is still in flight");

        handles.release();
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(None, Ok(account(NEW)))),
            "the new account is reported once the provider answers"
        );
        assert!(!runtime.busy());
    }

    #[test]
    fn a_remove_waits_for_a_running_connect() {
        let (mut runtime, handles) = Handles::build();
        handles.hold();

        assert!(runtime.connect(Some("acct-work".to_string())));
        handles.started();
        assert!(runtime.remove("acct-old".to_string()));
        assert_eq!(
            handles.calls(),
            vec!["connect:acct-work"],
            "nothing runs alongside the blocked connect"
        );

        handles.release();
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(
                Some("acct-work".to_string()),
                Ok(account("acct-work"))
            ))
        );
        assert_eq!(
            runtime.settle(),
            Some(Completion::Removed("acct-old".to_string(), Ok(())))
        );
        assert_eq!(
            handles.peak.load(Ordering::SeqCst),
            1,
            "one provider call at a time"
        );
        assert_eq!(
            handles.calls(),
            vec!["connect:acct-work", "remove:acct-old"]
        );
        assert!(!runtime.busy());
    }

    #[test]
    fn a_superseded_commit_does_not_finish_the_new_attempt() {
        let (mut runtime, handles) = Handles::build();
        handles.hold();

        assert!(runtime.connect(Some("acct-a".to_string())));
        handles.started();
        assert!(runtime.connect(Some("acct-b".to_string())));

        handles.release();
        assert!(matches!(
            runtime.settle(),
            Some(Completion::PreviousCommit(..))
        ));
        assert!(runtime.busy(), "the newest connect is still outstanding");
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(
                Some("acct-b".to_string()),
                Ok(account("acct-b"))
            )),
            "only the newest connect reaches the session"
        );
        assert!(!runtime.busy());
    }

    #[test]
    fn a_queued_connect_superseded_before_it_starts_never_reaches_the_provider() {
        let (mut runtime, handles) = Handles::build();
        handles.hold();

        assert!(runtime.connect(Some("acct-a".to_string())));
        handles.started();
        assert!(runtime.connect(Some("acct-b".to_string())));
        assert!(runtime.connect(Some("acct-c".to_string())));

        handles.release();
        assert!(matches!(
            runtime.settle(),
            Some(Completion::PreviousCommit(..))
        ));
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(
                Some("acct-c".to_string()),
                Ok(account("acct-c"))
            ))
        );
        assert_eq!(
            handles.calls(),
            vec!["connect:acct-a", "connect:acct-c"],
            "a connect replaced before it starts is skipped, not queued twice"
        );
    }

    #[test]
    fn cancel_reaches_a_running_attempt() {
        let (mut runtime, handles) = Handles::build();
        handles.hold();

        assert!(runtime.connect(None));
        handles.started();
        runtime.cancel();
        handles.release();

        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(None, Err(Error::Cancelled))),
            "the cancelled attempt answers, so the session can clear its indicator"
        );
        assert!(!runtime.busy());
    }

    #[test]
    fn cancel_suppresses_queued_work_without_calling_the_provider() {
        let (mut runtime, handles) = Handles::build();
        handles.hold();

        assert!(runtime.connect(Some("acct-a".to_string())));
        handles.started();
        assert!(runtime.connect(Some("acct-b".to_string())));
        runtime.cancel();
        handles.release();

        assert_eq!(runtime.settle(), None, "the replaced attempt is discarded");
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(
                Some("acct-b".to_string()),
                Err(Error::Cancelled)
            )),
            "the queued attempt is cancelled, not started"
        );
        assert_eq!(
            handles.calls(),
            vec!["connect:acct-a"],
            "cancelled queued work never reaches the provider"
        );
    }

    #[test]
    fn cancel_after_a_queued_success_preserves_the_commit() {
        let (mut runtime, handles) = Handles::build();
        let (wake, woken) = wake_channel();
        runtime.set_wake(wake);

        assert!(runtime.connect(Some("acct-work".to_string())));
        woken
            .recv_timeout(WAIT)
            .expect("the completion never reached the queue");

        runtime.cancel();
        assert_eq!(
            runtime.take(),
            Some(Completion::Connected(
                Some("acct-work".into()),
                Ok(account("acct-work"))
            )),
            "a committed sign-in must agree with the next launch"
        );
        assert!(!runtime.busy(), "the cancelled attempt is settled");
        assert_eq!(handles.calls(), vec!["connect:acct-work"]);
    }

    #[test]
    fn cancel_does_not_touch_a_confirmed_removal() {
        let (mut runtime, handles) = Handles::build();
        handles.hold();

        assert!(runtime.remove("acct-old".to_string()));
        handles.started();
        runtime.cancel();
        handles.release();

        assert_eq!(
            runtime.settle(),
            Some(Completion::Removed("acct-old".to_string(), Ok(()))),
            "a confirmed removal is local and must finish, whatever happens to a sign-in"
        );
    }

    #[test]
    fn cancel_does_not_touch_inventory_recovery() {
        let (mut runtime, handles) = Handles::build();
        handles.hold();
        let inventory = vec![account("acct-work")];
        handles.answers.lock().unwrap().inventory = inventory.clone();

        assert!(runtime.recover());
        handles.started();
        runtime.cancel();
        handles.release();

        assert_eq!(
            runtime.settle(),
            Some(Completion::Recovered(Ok(inventory))),
            "an inventory read is never cancelled by a sign-in cancel"
        );
    }

    #[test]
    fn a_removal_after_a_cancel_still_runs() {
        let (mut runtime, _handles) = Handles::build();

        runtime.cancel();
        assert!(runtime.remove("acct-old".to_string()));
        assert_eq!(
            runtime.settle(),
            Some(Completion::Removed("acct-old".to_string(), Ok(()))),
            "a cancel is about a sign-in, not about the next removal"
        );
    }

    #[test]
    fn a_connect_after_cancel_starts_a_fresh_attempt() {
        let (mut runtime, handles) = Handles::build();
        handles.hold();

        assert!(runtime.connect(None));
        handles.started();
        runtime.cancel();
        handles.release();
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(None, Err(Error::Cancelled)))
        );
        assert!(!handles.opened.lock().unwrap().is_empty());

        assert!(runtime.connect(Some("acct-work".to_string())));
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(
                Some("acct-work".to_string()),
                Ok(account("acct-work"))
            )),
            "a later connect is not born cancelled"
        );
    }

    #[test]
    fn cancel_while_idle_does_not_poison_the_next_attempt() {
        let (mut runtime, _handles) = Handles::build();

        runtime.cancel();
        assert!(runtime.connect(Some("acct-work".to_string())));
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(
                Some("acct-work".to_string()),
                Ok(account("acct-work"))
            ))
        );
    }

    #[test]
    fn recover_reads_the_inventory_off_the_rune_thread() {
        let (mut runtime, handles) = Handles::build();
        handles.hold();
        let inventory = vec![account("acct-work"), account("acct-home")];
        handles.answers.lock().unwrap().inventory = inventory.clone();

        assert!(runtime.recover());
        handles.started();
        assert!(runtime.busy(), "recovery can still update the store");
        handles.release();

        assert_eq!(
            runtime.settle(),
            Some(Completion::Recovered(Ok(inventory))),
            "the inventory is reported once the provider answers"
        );
        assert!(!runtime.busy(), "nothing is left outstanding");
        assert!(
            !handles
                .threads
                .lock()
                .unwrap()
                .contains(&thread::current().id()),
            "the inventory is read off the Rune thread"
        );
    }

    #[test]
    fn superseded_recovery_stays_busy_until_the_last_answer_is_taken() {
        let (mut runtime, handles) = Handles::build();
        let (wake, woken) = wake_channel();
        runtime.set_wake(wake);
        handles.hold();
        assert!(runtime.recover());
        handles.started();
        assert!(runtime.recover());
        handles.release();
        woken.recv_timeout(WAIT).unwrap();
        assert_eq!(runtime.settle(), None);
        assert!(runtime.busy());
        woken.recv_timeout(WAIT).unwrap();
        assert!(
            runtime.busy(),
            "queued completion still belongs to the provider"
        );
        assert!(matches!(runtime.take(), Some(Completion::Recovered(Ok(_)))));
        assert!(!runtime.busy());
    }

    #[test]
    fn a_recovery_error_keeps_the_previous_inventory() {
        let (mut runtime, handles) = Handles::build();
        handles.answers.lock().unwrap().recover_error = Some(Error::Storage);

        assert!(runtime.recover());
        assert_eq!(
            runtime.settle(),
            Some(Completion::Recovered(Err(Error::Storage))),
            "an unreadable inventory is reported, never replaced with an empty one"
        );

        handles.answers.lock().unwrap().recover_error = None;
        handles
            .answers
            .lock()
            .unwrap()
            .inventory
            .push(account("acct-work"));
        assert!(runtime.recover());
        assert_eq!(
            runtime.settle(),
            Some(Completion::Recovered(Ok(vec![account("acct-work")])))
        );
    }

    #[test]
    fn errors_reach_the_session_unchanged() {
        let (mut runtime, handles) = Handles::build();

        handles.answers.lock().unwrap().connect_error = Some(Error::Denied);
        assert!(runtime.connect(None));
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(None, Err(Error::Denied)))
        );

        handles.answers.lock().unwrap().remove_error = Some(Error::Reconnect);
        assert!(runtime.remove("acct-1".to_string()));
        assert_eq!(
            runtime.settle(),
            Some(Completion::Removed(
                "acct-1".to_string(),
                Err(Error::Reconnect)
            ))
        );
    }

    #[test]
    fn a_lost_worker_fails_closed() {
        let (mut runtime, handles) = Handles::build();
        handles.panic.store(true, Ordering::SeqCst);

        assert!(runtime.connect(Some("acct-work".to_string())));
        assert_eq!(
            runtime.settle(),
            Some(Completion::Connected(
                Some("acct-work".to_string()),
                Err(Error::Timeout)
            )),
            "an outstanding request is answered when the worker is gone, for the account it named"
        );
        assert!(!runtime.busy(), "nothing is left to wait for");
        assert!(
            !runtime.connect(None),
            "no request is accepted without a worker"
        );
    }
}
