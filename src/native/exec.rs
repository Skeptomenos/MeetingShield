//! Process boundary for native services.
//!
//! Every service that shells out (browser launch, alert sound) takes a [`Runner`], so tests
//! observe the exact program and arguments without starting anything on the host. No test in
//! this crate starts a process: [`SystemRunner`] is the single live boundary, it is constructed
//! only by the product's live adapter, and its two methods are the only untested code here.

use std::io;
use std::process::{Command, Stdio};

/// Result of one finished child process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// Decodes a finished process's parts. Kept separate from [`SystemRunner`] so the decoding
    /// is tested with synthetic bytes and a synthetic status instead of a real program.
    fn from_parts(success: bool, code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> Self {
        Self {
            success,
            code,
            stdout: String::from_utf8_lossy(stdout).into_owned(),
            stderr: String::from_utf8_lossy(stderr).into_owned(),
        }
    }
}

/// Runs and spawns child processes. Implemented by [`SystemRunner`] in the app and by
/// recording fakes in tests and previews.
pub trait Runner: Send + Sync {
    fn run(&self, program: &str, args: &[String]) -> io::Result<Output>;

    /// Starts `program` without waiting and without inheriting this process's standard handles.
    fn spawn_detached(&self, program: &str, args: &[String]) -> io::Result<()>;
}

/// The real host process runner.
///
/// No `Default`: reaching the host must be a named choice (`SystemRunner::live()`), never an
/// ambient one that a preview can fall into.
#[derive(Clone, Copy, Debug)]
pub struct SystemRunner;

impl SystemRunner {
    /// Names the live boundary. Not `new`, so there is no `Default` shortcut into the host.
    pub const fn live() -> Self {
        Self
    }
}

pub(super) fn child_command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_remove("MEETING_SHIELD_GOOGLE_CLIENT_SECRET")
        .env_remove("MEETING_SHIELD_GOOGLE_CLIENT_ID");
    command
}

impl Runner for SystemRunner {
    fn run(&self, program: &str, args: &[String]) -> io::Result<Output> {
        let output = child_command(program).args(args).output()?;
        Ok(Output::from_parts(
            output.status.success(),
            output.status.code(),
            &output.stdout,
            &output.stderr,
        ))
    }

    fn spawn_detached(&self, program: &str, args: &[String]) -> io::Result<()> {
        let mut child = child_command(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // Reap the child off the UI thread; a browser forwarder exits immediately.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn children_never_inherit_desktop_client_configuration() {
        let command = child_command("synthetic");
        for key in [
            "MEETING_SHIELD_GOOGLE_CLIENT_SECRET",
            "MEETING_SHIELD_GOOGLE_CLIENT_ID",
        ] {
            assert!(
                command
                    .get_envs()
                    .any(|(name, value)| name == key && value.is_none())
            );
        }
    }

    // These tests never start a process: they exercise the decoding with synthetic status and
    // bytes. A missing-program error is `std::process`'s and the live methods stay untested
    // here; `script/rune_smoke.sh` runs the packaged binary as the end-to-end check.

    #[test]
    fn decodes_a_successful_run() {
        let output = Output::from_parts(true, Some(0), b"meeting-shield\n", b"");

        assert!(output.success);
        assert_eq!(output.code, Some(0));
        assert_eq!(output.stdout, "meeting-shield\n");
        assert_eq!(output.stderr, "");
    }

    #[test]
    fn decodes_a_failing_run() {
        let output = Output::from_parts(false, Some(1), b"", b"not found\n");

        assert!(!output.success);
        assert_eq!(output.code, Some(1));
        assert_eq!(output.stderr, "not found\n");
    }

    #[test]
    fn decodes_a_signal_termination_without_a_code() {
        let output = Output::from_parts(false, None, b"", b"");

        assert!(!output.success);
        assert_eq!(output.code, None);
    }

    #[test]
    fn keeps_non_utf8_output_as_replacement_text() {
        let output = Output::from_parts(true, Some(0), &[b'a', 0xff, b'b'], &[0xf0]);

        assert_eq!(output.stdout, "a\u{fffd}b");
        assert_eq!(output.stderr, "\u{fffd}");
    }

    #[test]
    fn accepts_empty_output() {
        let output = Output::from_parts(true, Some(0), b"", b"");

        assert_eq!(output.stdout, "");
        assert_eq!(output.stderr, "");
    }
}
