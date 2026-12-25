//! Native, synthetic Join lifecycle checks. No production session or services.
use super::{overlays, window};
use meeting_shield::{
    demo, shell,
    state::{Action, BrowserKind, Effect, State, Surface},
};
use rune::{AppHandle, WindowHandle};
use std::{
    cell::RefCell,
    process::ExitCode,
    time::{Duration, Instant},
};

const CASES: [&str; 5] = ["timeout", "close", "reopen", "dismiss", "overlap"];
const LATER: &str = "runtime-later";
type Check<T> = Result<T, &'static str>;

fn requested(args: &[String]) -> Check<Option<&'static str>> {
    if !args.iter().any(|a| a.starts_with("--runtime-check")) {
        return Ok(None);
    }
    if let [demo, flag, name] = args
        && demo == "--demo"
        && flag == "--runtime-check"
        && let Some(case) = CASES.into_iter().find(|c| c == name)
    {
        return Ok(Some(case));
    }
    Err("expected --demo --runtime-check timeout|close|reopen|dismiss|overlap")
}

pub(crate) fn run_if_requested(args: &[String]) -> Option<ExitCode> {
    let result = match requested(args) {
        Ok(None) => return None,
        Ok(Some(name)) => run(name),
        Err(reason) => Err(reason),
    };
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("RUNE_CHECK_FAIL {reason}");
            ExitCode::FAILURE
        }
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Initial,
    Strip,
    Closed,
    Later,
}

struct Journey {
    name: &'static str,
    phase: Phase,
    target: String,
    remaining: Vec<String>,
    launches: usize,
    last_open: i64,
    strip_seen: bool,
}

impl Journey {
    fn new(name: &'static str, state: &mut State) -> Check<Self> {
        // Keep only the fixture's due meetings. The third one must be delivered
        // by the scheduler after the strip disappears, not injected as an alert.
        let mut events: Vec<_> = state.alerting().into_iter().cloned().collect();
        events.truncate(if name == "overlap" { 2 } else { 1 });
        let mut later = events.first().ok_or("missing fixture")?.clone();
        later.id = LATER.into();
        later.title = "Folgetermin".into();
        later.start = state.now + chrono::Duration::seconds(136);
        later.end = later.start + chrono::Duration::minutes(20);
        events.push(later);
        state.events = events;
        // Only a launch with a warning shows the strip, so the chosen profile is missing.
        state.settings.browser.browser = BrowserKind::Chrome;
        state.settings.browser.profile = Some("missing-profile".into());
        state.refresh();
        let target = state
            .alert
            .selected_reminder()
            .ok_or("missing initial alert")?
            .event
            .id
            .clone();
        let remaining: Vec<_> = state
            .derived
            .due
            .iter()
            .filter(|id| **id != target)
            .cloned()
            .collect();
        if remaining.len() != usize::from(name == "overlap")
            || state.derived.due.contains(&LATER.to_string())
        {
            return Err("wrong initial reminders");
        }
        Ok(Self {
            name,
            phase: Phase::Initial,
            target,
            remaining,
            launches: 0,
            last_open: 0,
            strip_seen: false,
        })
    }

    fn launch(&mut self, state: &mut State, ms: i64) -> Check<()> {
        let action = if self.launches == 0 {
            Action::Join
        } else {
            Action::FallbackOpenAgainAt(0)
        };
        state.dispatch(action);
        let effects = state.take_effects();
        let url = &state
            .event(&self.target)
            .and_then(|e| e.link())
            .ok_or("missing link")?
            .url;
        let fake = shell::DemoServices::new();
        let report = shell::run_demo_with(&fake, state, effects);
        if fake
            .recorded()
            .iter()
            .filter(|line| line.starts_with("open "))
            .collect::<Vec<_>>()
            != [&format!("open -b com.google.Chrome {url}")]
        {
            return Err("wrong recorded launch");
        }
        let outcome = shell::apply_launch_results(state, &report);
        if !outcome.failed.is_empty()
            || (self.launches == 0 && outcome.accepted != [self.target.clone()])
        {
            return Err("join failed");
        }
        self.launches += 1;
        self.last_open = ms;
        state.refresh();
        if state.fallbacks.len() != 1
            || state.fallbacks[0].shown_at != state.now
            || state.fallbacks[0].state.event_id.as_ref() != Some(&self.target)
            || state.derived.due != self.remaining
        {
            return Err("wrong strip or remaining alerts");
        }
        Ok(())
    }

    // `shown` reports observed native windows, independently of reducer intent.
    fn step(&mut self, state: &mut State, ms: i64, shown: Observation) -> Check<bool> {
        if ms > 24_000 {
            return Err("native lifecycle deadline");
        }
        let overlap = self.name == "overlap";
        if overlap && self.phase != Phase::Initial && !shown.alert {
            return Err("remaining alert disappeared");
        }
        match self.phase {
            Phase::Initial => {
                if ms >= 500 && shown.alert {
                    self.launch(state, ms)?;
                    self.phase = Phase::Strip;
                }
            }
            Phase::Strip => {
                if state.derived.due != self.remaining {
                    return Err("unrelated alert changed");
                }
                let age = ms - self.last_open;
                if state.fallbacks.is_empty() {
                    if age < 10_000 || !self.strip_seen {
                        return Err("early or unseen timeout");
                    }
                    self.phase = Phase::Closed;
                } else {
                    if age >= 10_000 {
                        return Err("late timeout");
                    }
                    if !shown.strip || shown.alert != overlap || (overlap && !shown.above) {
                        if self.strip_seen || age > 3000 {
                            return Err(if !shown.strip {
                                "strip not on screen"
                            } else if shown.alert != overlap {
                                "unexpected shield with strip"
                            } else {
                                "strip behind shield"
                            });
                        }
                        return Ok(false);
                    }
                    self.strip_seen = true;
                    match self.name {
                        "close" | "dismiss" if age >= 500 => {
                            let dismiss = self.name == "dismiss";
                            let effects = state.dispatch(if dismiss {
                                Action::FallbackDismissAt(0)
                            } else {
                                Action::FallbackCloseAt(0)
                            });
                            let cancelled = effects.contains(&Effect::Cancel {
                                event_id: self.target.clone(),
                            });
                            if cancelled != dismiss
                                || !state.fallbacks.is_empty()
                                || state.derived.due != self.remaining
                            {
                                return Err("incorrect strip action");
                            }
                            self.phase = Phase::Closed;
                        }
                        "reopen" if age >= 2000 && self.launches == 1 => self.launch(state, ms)?,
                        "overlap" if age >= 500 && self.launches < 3 => self.launch(state, ms)?,
                        _ => {}
                    }
                }
            }
            Phase::Closed => {
                if !shown.closing
                    && !shown.strip
                    && shown.alert == overlap
                    && !state.derived.due.iter().any(|id| id == LATER)
                {
                    self.phase = Phase::Later;
                }
            }
            Phase::Later => {
                if shown.strip || !state.fallbacks.is_empty() {
                    return Err("strip returned");
                }
                if ms >= 16_500 && shown.alert && shown.later {
                    let expected = match self.name {
                        "overlap" => 3,
                        "reopen" => 2,
                        _ => 1,
                    };
                    if self.launches != expected
                        || state.derived.due.len() != self.remaining.len() + 1
                        || !self
                            .remaining
                            .iter()
                            .all(|id| state.derived.due.contains(id))
                        || !state.alerting().iter().any(|e| e.id == LATER)
                    {
                        return Err("later or overlapping alert lost");
                    }
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[derive(Default, Clone, Copy)]
struct Observation {
    alert: bool,
    strip: bool,
    above: bool,
    later: bool,
    closing: bool,
}

thread_local! {
    static DRIVER: RefCell<Option<Driver>> = const { RefCell::new(None) };
    static LATER_DRAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct Driver {
    app: AppHandle<State>,
    journey: Journey,
    start: Instant,
    noon: chrono::DateTime<chrono::Local>,
    alert: Option<WindowHandle>,
    strip: Option<WindowHandle>,
    closing: Vec<WindowHandle>,
    result: Option<Check<()>>,
}

fn run(name: &'static str) -> Check<()> {
    if !cfg!(target_os = "macos") || rune::is_headless() {
        return Err("native macOS session required");
    }
    let mut state = demo::timeline();
    let noon = state.now;
    let journey = Journey::new(name, &mut state)?;
    let mut spec = super::app_spec(Surface::Alert, &[]);
    spec.poll = Some(poll);
    // Match the production accessory policy without installing its services.
    // A regular app gets default reopen/activation handling for the hidden primary.
    let app = spec.with_state(state).accessory().windowless();
    let handle = app.handle();
    let wake = handle.clone();
    DRIVER.replace(Some(Driver {
        app: handle,
        journey,
        start: Instant::now(),
        noon,
        alert: None,
        strip: None,
        closing: Vec::new(),
        result: None,
    }));
    // A stopped event loop must not leave a full-screen test over the desktop.
    let (done, wait) = std::sync::mpsc::channel::<()>();
    let watchdog = std::thread::Builder::new()
        .spawn(move || {
            if matches!(
                wait.recv_timeout(Duration::from_secs(30)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                eprintln!("RUNE_CHECK_FAIL event loop timeout");
                std::process::exit(1);
            }
        })
        .map_err(|_| "watchdog unavailable")?;
    let result = app
        .on_ready(move |_| wake.wake())
        .on_quit(|_, _| {
            if !DRIVER.with_borrow(|slot| slot.as_ref().is_some_and(|d| d.result == Some(Ok(())))) {
                eprintln!("RUNE_CHECK_FAIL interrupted");
                std::process::exit(1);
            }
        })
        .try_run();
    drop(done);
    watchdog.join().map_err(|_| "watchdog failed")?;
    result.map_err(|_| "native host failed")?;
    DRIVER
        .take()
        .and_then(|d| d.result)
        .unwrap_or(Err("interrupted"))
}

fn poll(state: &mut State, _: f64, tx: &mut rune::Tx) -> bool {
    DRIVER.with_borrow_mut(|slot| {
        let Some(driver) = slot else { return false };
        if driver.result.is_some() {
            return false;
        }
        let result = driver.turn(state);
        match completion(driver.journey.name, result, &mut std::io::stdout()) {
            None => tx.wake_after_key(super::wake::ORBIT, Duration::from_millis(100)),
            Some(Ok(())) => {
                driver.result = Some(Ok(()));
                driver.app.quit();
            }
            Some(Err(reason)) => {
                eprintln!("RUNE_CHECK_FAIL {reason}");
                std::process::exit(1);
            }
        }
        true
    })
}

// Native termination can end the process without returning from try_run.
// Only a fully verified final turn may publish success, before requesting quit.
fn completion(name: &str, result: Check<bool>, out: &mut impl std::io::Write) -> Option<Check<()>> {
    match result {
        Ok(false) => None,
        Err(reason) => Some(Err(reason)),
        Ok(true) => Some(
            writeln!(out, "RUNE_CHECK_PASS {name}")
                .and_then(|_| out.flush())
                .map_err(|_| "completion output failed"),
        ),
    }
}

fn escape(_: &mut State, event: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    if event.key == rune::Key::Escape {
        tx.quit();
    }
    true
}

fn scripted(mut spec: rune::SharedWindowSpec<State>) -> rune::SharedWindowSpec<State> {
    // The scenario owns all actions. Consume pointer/gesture input here, not
    // via click-through (which would send clicks to unrelated applications).
    // Keys still reach the Escape abort hook; lifecycle events pass through.
    spec.on_key_capture = Some(escape);
    spec.on_window_event(|_, event, _| {
        event.is_consumable() && !matches!(event, rune::WindowEvent::Key(_))
    })
}

impl Driver {
    fn turn(&mut self, state: &mut State) -> Check<bool> {
        let ms = self.start.elapsed().as_millis() as i64;
        if !state.effects.is_empty() || state.alert.confirming_dismiss {
            eprintln!(
                "runtime check: ms={ms} effects={} confirming_dismiss={}",
                state.effects.len(),
                state.alert.confirming_dismiss
            );
            return Err("unexpected interaction");
        }
        state.advance(self.noon + chrono::Duration::milliseconds(ms));
        self.closing.retain(|handle| !handle.is_closed());
        let mut shown = observe(self.alert.as_ref(), self.strip.as_ref())?;
        shown.later = LATER_DRAWN.get();
        shown.closing = !self.closing.is_empty();
        let complete = self.journey.step(state, ms, shown).inspect_err(|_| {
            eprintln!("runtime check: ms={ms} age_ms={} launches={} shield={} strip={} above={} closing={}",
                ms - self.journey.last_open, self.journey.launches, shown.alert, shown.strip, shown.above, shown.closing);
            for (name, handle) in [("shield", &self.alert), ("strip", &self.strip)] {
                if let Some(handle) = handle {
                    eprintln!("runtime check: {name} ready={} numbered={} minimized={:?}",
                        handle.is_ready(), handle.window_number().is_some(), handle.is_minimized());
                }
            }
        })?;
        if complete {
            return Ok(self.closing.is_empty());
        }
        // All launch effects ran against DemoServices. Drop persistence, sound
        // and notification requests here; never enter a production poll.
        state.take_effects();
        let desired = window::desired(state, false, false);
        if !desired.strip
            && let Some(strip) = self.strip.take()
        {
            strip.close();
            self.closing.push(strip);
        }
        if !desired.alert
            && let Some(alert) = self.alert.take()
        {
            alert.close();
            self.closing.push(alert);
        }
        if (desired.alert && self.alert.is_none()) || (desired.strip && self.strip.is_none()) {
            let displays = rune::displays();
            let display = overlays::strip_display(&displays).ok_or("no display")?;
            if desired.alert && self.alert.is_none() {
                let mut spec = scripted(overlays::alert_spec(0, display, false));
                spec.view = |state, _| {
                    LATER_DRAWN.set(state.alerting().iter().any(|e| e.id == LATER));
                    meeting_shield::alerts::fullscreen(state)
                };
                self.alert = Some(self.app.open_shared_window(spec));
            }
            if desired.strip && self.strip.is_none() {
                let spec = scripted(overlays::strip_spec(display));
                self.strip = Some(self.app.open_shared_window(spec));
            }
        }
        Ok(false)
    }
}

fn observe(alert: Option<&WindowHandle>, strip: Option<&WindowHandle>) -> Check<Observation> {
    for handle in [alert, strip].into_iter().flatten() {
        if handle.is_closed() || handle.failure().is_some() {
            return Err("native window closed unexpectedly");
        }
    }
    let id = |handle: Option<&WindowHandle>| {
        handle
            .filter(|h| h.is_ready())
            .and_then(WindowHandle::window_number)
    };
    window_order(id(alert), id(strip))
}

#[cfg(not(target_os = "macos"))]
fn window_order(_: Option<u32>, _: Option<u32>) -> Check<Observation> {
    Err("macOS required")
}

// WindowServer lists on-screen IDs front to back. Only compare the two
// handles owned by this process; never capture pixels, titles or owner data.
#[cfg(target_os = "macos")]
fn window_order(alert: Option<u32>, strip: Option<u32>) -> Check<Observation> {
    use std::ffi::c_void;
    type Array = *const c_void;
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGWindowListCreate(options: u32, relative: u32) -> Array;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFArrayGetCount(array: Array) -> isize;
        fn CFArrayGetValueAtIndex(array: Array, index: isize) -> *const c_void;
        fn CFRelease(value: Array);
    }
    let mut result = Observation::default();
    // SAFETY: Create returns an owned immutable CFArray or null. Entries are
    // integer CGWindowIDs, never dereferenced. Access stays within bounds and
    // the single create reference is released after the scan.
    unsafe {
        let ids = CGWindowListCreate(1, 0); // kCGWindowListOptionOnScreenOnly
        if ids.is_null() {
            return Err("WindowServer unavailable");
        }
        for i in 0..CFArrayGetCount(ids) {
            let id = Some(CFArrayGetValueAtIndex(ids, i) as usize as u32);
            if id == alert {
                result.alert = true;
            }
            if id == strip {
                result.strip = true;
                result.above = !result.alert;
            }
        }
        CFRelease(ids);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pass_is_flushed_before_quit_and_never_on_pending_or_failed_turns() {
        let mut bytes = vec![];
        let mut out = std::io::BufWriter::new(&mut bytes);
        assert_eq!(completion("timeout", Ok(false), &mut out), None);
        assert_eq!(
            completion("timeout", Err("missing"), &mut out),
            Some(Err("missing"))
        );
        assert!(out.buffer().is_empty() && out.get_ref().is_empty());
        assert_eq!(completion("timeout", Ok(true), &mut out), Some(Ok(())));
        assert_eq!(out.get_ref().as_slice(), b"RUNE_CHECK_PASS timeout\n");
        assert!(out.buffer().is_empty());
    }

    #[test]
    fn only_explicit_isolated_checks_are_accepted() {
        let parse =
            |args: &[&str]| requested(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(parse(&["--demo"]), Ok(None));
        for scenario in ["timeout", "close", "reopen", "dismiss", "overlap"] {
            assert_eq!(
                parse(&["--demo", "--runtime-check", scenario]),
                Ok(Some(scenario))
            );
        }
        for args in [
            &["--runtime-check", "timeout"][..],
            &["--demo", "--runtime-check"],
            &["--demo", "--runtime-check", "unknown"],
            &["--demo", "--runtime-check", "close", "--production"],
            &["--demo", "--runtime-check", "close", "--snap", "image.png"],
        ] {
            assert!(parse(args).is_err());
        }
    }

    #[test]
    fn each_case_requires_the_original_launch_strip_close_and_later_alert() {
        for name in ["timeout", "close", "reopen", "dismiss", "overlap"] {
            let mut state: State = demo::timeline();
            let result = simulate(name, &mut state);
            assert_eq!(
                result,
                Ok(match name {
                    "overlap" => 3,
                    "reopen" => 2,
                    _ => 1,
                }),
                "{name}"
            );
            assert!(state.fallbacks.is_empty());
            assert!(state.alerting().iter().any(|e| e.id == "runtime-later"));
            assert_eq!(
                state.alerting().len(),
                if name == "overlap" { 2 } else { 1 }
            );
        }
    }

    #[test]
    fn scripted_windows_consume_pointer_presses_without_clicking_through() {
        let display = rune::Display {
            id: None,
            name: None,
            position: (0, 0),
            size: (1440, 900),
            scale: 1.,
            primary: true,
        };
        let mut state = demo::timeline();
        for spec in [
            overlays::alert_spec(0, &display, false),
            overlays::strip_spec(&display),
        ] {
            let spec = scripted(spec);
            assert!(!spec.options.click_through);
            let capture = spec
                .on_window_event
                .expect("external input reaches scripted controls");
            let mut tx = rune::Tx::default();
            for pressed in [true, false] {
                let event = rune::WindowEvent::PointerButton {
                    button: rune::PointerButton::Primary,
                    pressed,
                    position: Some((20., 20.)),
                    mods: Default::default(),
                };
                assert!(capture(&mut state, &event, &mut tx));
            }
            assert!(!capture(
                &mut state,
                &rune::WindowEvent::Focused(false),
                &mut tx
            ));
            assert!(spec.on_key_capture.is_some());
        }
    }

    #[test]
    fn no_pass_for_a_missing_strip_wrong_order_or_missing_later_alert() {
        for (case, expected) in [
            ("hidden", "strip not on screen"),
            ("behind", "strip behind shield"),
            ("early", "early or unseen timeout"),
            ("missing", "native lifecycle deadline"),
            ("gap", "remaining alert disappeared"),
        ] {
            let mut state = demo::timeline();
            let result = drive("overlap", &mut state, |ms, state, observation| match case {
                "hidden" => observation.strip = false,
                "behind" => observation.above = false,
                "early" if ms == 2500 => state.fallbacks.clear(),
                "missing" => observation.later = false,
                "gap" if ms == 13000 => observation.alert = false,
                _ => {}
            });
            assert_eq!(result, Err(expected), "{case}");
        }
    }

    #[test]
    fn one_missing_or_misordered_sample_after_reopen_is_fatal() {
        for name in ["reopen", "overlap"] {
            let result = drive(name, &mut demo::timeline(), |ms, _, shown| {
                if ms == 8000 {
                    if name == "reopen" {
                        shown.strip = false;
                    } else {
                        shown.above = false;
                    }
                }
            });
            assert_eq!(
                result,
                Err(if name == "reopen" {
                    "strip not on screen"
                } else {
                    "strip behind shield"
                })
            );
        }
    }

    fn simulate(name: &'static str, state: &mut State) -> Check<usize> {
        drive(name, state, |_, _, _| {})
    }

    fn drive(
        name: &'static str,
        state: &mut State,
        inject: impl Fn(i64, &mut State, &mut Observation),
    ) -> Check<usize> {
        let mut journey = Journey::new(name, state)?;
        let noon = state.now;
        for ms in (0..=25000).step_by(100) {
            state.advance(noon + chrono::Duration::milliseconds(ms));
            let shown = window::desired(state, false, false);
            let mut observation = Observation {
                alert: shown.alert,
                strip: shown.strip,
                above: true,
                later: state.alerting().iter().any(|e| e.id == LATER),
                closing: false,
            };
            inject(ms, state, &mut observation);
            if journey.step(state, ms, observation)? {
                return Ok(journey.launches);
            }
            state.take_effects();
        }
        Err("incomplete")
    }
}
