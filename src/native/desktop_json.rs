//! One JSON file, chosen by the person in the macOS file dialog.
//!
//! The picker runs the fixed `/usr/bin/osascript` with one fixed script. No path, no file name
//! and no byte of the chosen file is ever an argument to any program, and no other program reads
//! the file: `choose file` returns one alias, and this module reads that file in process.
//!
//! The dialog result is untrusted input, so everything after it fails closed. A cancelled dialog
//! is a decision (`Ok(None)`); a failed run, a malformed answer, a link, a folder, a missing
//! file, an empty file and a file above [`LIMIT`] are all refused before any byte reaches the
//! caller.
//!
//! [`pick`] blocks until the person decides, so call it from a worker thread, never the UI
//! thread. It is compiled only outside tests: no test starts the dialog, and the tests drive
//! `pick_with` through a synthetic launcher and self-made fixture files.
//!
//! Nothing here logs. A client export can hold a credential, so the error is `()`: a path, an
//! `io::Error` or the dialog's own message could reach a log line or a UI string.

use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// The only program this module starts.
const PROGRAM: &str = "/usr/bin/osascript";

/// The complete dialog script.
///
/// It is a constant, so nothing can be interpolated into it. `choose file` shows the person one
/// file of type `public.json`, and the script prints only that file's POSIX path. A cancelled
/// dialog answers an empty result with exit status 0, so cancel stays a decision; every other
/// AppleScript error keeps a non-zero exit status and fails closed.
const SCRIPT: &str = "set chosenFile to missing value
try
\tset chosenFile to choose file with prompt \"Choose your Google OAuth Desktop app JSON file\" of type {\"public.json\"}
on error number -128
\tset chosenFile to missing value
end try
if chosenFile is missing value then
\treturn \"\"
end if
return POSIX path of chosenFile
";

/// The exact arguments `osascript` receives: the fixed script and nothing else.
///
/// It takes no input on purpose. There is no parameter through which a path or a file could
/// become an argument, so the argument list cannot grow one later by accident.
fn arguments() -> [&'static str; 2] {
    ["-e", SCRIPT]
}

/// Largest file this picker returns.
///
/// A desktop client export is a few hundred bytes. 64 KiB leaves ample room and bounds what one
/// dialog can pull into a worker's memory.
pub(crate) const LIMIT: u64 = 64 * 1024;

/// Longest dialog result accepted. macOS paths stay far below this.
const MAX_RESULT: usize = 4096;

/// One finished dialog run, reduced to the two facts the picker needs.
///
/// No `Debug`: the result is a path, and a derived formatter is one of the ways a path reaches a
/// log.
struct Launched {
    success: bool,
    stdout: Vec<u8>,
}

/// Starts the dialog and answers with its result.
///
/// Tests inject a synthetic launcher, so no test starts a process.
trait Launch {
    fn launch(&self) -> std::io::Result<Launched>;
}

/// Opens the dialog and returns the bytes of the chosen file.
///
/// `Ok(None)` means the person cancelled. `Err(())` is every other outcome, with no detail; see
/// the module note on logging. Blocks until the person decides, so call it from a worker thread.
// The unit error is the point: any payload could carry a path, an `io::Error` or the dialog's own
// message into a log or a UI string.
#[allow(clippy::result_unit_err)]
#[cfg(not(test))]
pub(crate) fn pick() -> Result<Option<Vec<u8>>, ()> {
    pick_with(&Dialog)
}

/// The live launcher. Named rather than defaulted, so reaching the host is a choice.
#[cfg(not(test))]
struct Dialog;

#[cfg(not(test))]
impl Launch for Dialog {
    fn launch(&self) -> std::io::Result<Launched> {
        let output = super::exec::child_command(PROGRAM)
            .args(arguments())
            .output()?;
        // The finished run's stderr is dropped here and never stored or shown: it repeats the
        // dialog's own error text, which can quote the path.
        Ok(Launched {
            success: output.status.success(),
            stdout: output.stdout,
        })
    }
}

/// The picker behind [`pick`], with the dialog injected.
fn pick_with(launch: &dyn Launch) -> Result<Option<Vec<u8>>, ()> {
    let launched = launch.launch().map_err(|_| ())?;
    if !launched.success {
        return Err(());
    }
    match chosen_path(&launched.stdout)? {
        Some(path) => read_bounded(&path).map(Some),
        None => Ok(None),
    }
}

/// Reads the dialog's result into a path: an empty answer is a cancel, all else must be one
/// absolute path.
fn chosen_path(stdout: &[u8]) -> Result<Option<PathBuf>, ()> {
    if stdout.len() > MAX_RESULT {
        return Err(());
    }
    // The dialog prints a POSIX path as UTF-8. A result that is not valid UTF-8 cannot be that
    // path, so refuse it instead of guessing with replacement characters.
    let text = std::str::from_utf8(stdout).map_err(|_| ())?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    let text = text.strip_suffix('\r').unwrap_or(text);
    if text.is_empty() {
        return Ok(None);
    }
    // The script prints one line. An embedded break, NUL or trailing blank means the answer is
    // not that single path.
    if text.contains('\n') || text.contains('\r') || text.contains('\0') {
        return Err(());
    }
    let path = Path::new(text);
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return Err(());
    }
    Ok(Some(path.to_path_buf()))
}

/// Reads one regular file of bounded size.
///
/// The type is checked on the path itself, so a link is refused rather than followed, and again
/// on the opened handle: the handle must be the same file the path named, so a link or a
/// replacement created in between is refused. Both sizes and the bytes actually read must agree,
/// so a file that grows, shrinks or is replaced while the worker reads it is refused instead of
/// returning a partial export. An empty file cannot be an export, so it is refused too.
fn read_bounded(path: &Path) -> Result<Vec<u8>, ()> {
    let found = fs::symlink_metadata(path).map_err(|_| ())?;
    let kind = found.file_type();
    if kind.is_symlink() || !kind.is_file() {
        return Err(());
    }
    if found.len() > LIMIT {
        return Err(());
    }
    let file = fs::File::open(path).map_err(|_| ())?;
    let opened = file.metadata().map_err(|_| ())?;
    if !opened.is_file() || opened.dev() != found.dev() || opened.ino() != found.ino() {
        return Err(());
    }
    if opened.len() != found.len() || opened.len() > LIMIT {
        return Err(());
    }
    let mut bytes = Vec::new();
    (&file)
        .take(LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 != opened.len()
        || bytes.is_empty()
        || file.metadata().map_err(|_| ())?.len() != opened.len()
    {
        return Err(());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    enum Reply {
        Once(Launched),
        Broken,
    }

    struct Fake(Reply);

    impl Launch for Fake {
        fn launch(&self) -> io::Result<Launched> {
            match &self.0 {
                Reply::Once(launched) => Ok(Launched {
                    success: launched.success,
                    stdout: launched.stdout.clone(),
                }),
                Reply::Broken => Err(io::Error::other("synthetic launcher failure")),
            }
        }
    }

    fn answered(stdout: &[u8]) -> Fake {
        Fake(Reply::Once(Launched {
            success: true,
            stdout: stdout.to_vec(),
        }))
    }

    fn failed() -> Fake {
        Fake(Reply::Once(Launched {
            success: false,
            stdout: Vec::new(),
        }))
    }

    fn broken() -> Fake {
        Fake(Reply::Broken)
    }

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    /// A private, self-made directory for one test. Removed when the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "meeting-shield-picker-{}-{serial}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }

        fn folder(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// What the dialog prints for a chosen file.
    fn stdout_for(path: &Path) -> Vec<u8> {
        let mut bytes = path.to_str().unwrap().as_bytes().to_vec();
        bytes.push(b'\n');
        bytes
    }

    #[test]
    fn the_dialog_runs_one_fixed_script() {
        let args = arguments();

        assert_eq!(PROGRAM, "/usr/bin/osascript");
        assert_eq!(args, ["-e", SCRIPT]);
        assert!(SCRIPT.contains("choose file"));
        assert!(SCRIPT.contains("of type {\"public.json\"}"));
        assert!(SCRIPT.contains("POSIX path of"));
        assert!(!SCRIPT.contains("do shell script"));
        assert!(!SCRIPT.contains('&'));
    }

    #[test]
    fn a_chosen_file_arrives_as_bytes() {
        let scratch = Scratch::new();
        let bytes: &[u8] = br#"{"installed":{"client_id":"synthetic"}}"#;
        let path = scratch.file("client.json", bytes);

        let picked = pick_with(&answered(&stdout_for(&path))).unwrap();

        assert_eq!(picked.as_deref(), Some(bytes));
    }

    #[test]
    fn cancelling_answers_nothing() {
        for stdout in [&b""[..], b"\n"] {
            assert_eq!(pick_with(&answered(stdout)), Ok(None));
        }
    }

    #[test]
    fn a_failed_launch_fails_closed() {
        assert_eq!(pick_with(&failed()), Err(()));
        assert_eq!(pick_with(&broken()), Err(()));
    }

    #[test]
    fn a_relative_or_malformed_answer_is_rejected() {
        let scratch = Scratch::new();
        let folder = scratch.folder("nested");
        scratch.file("nested/client.json", b"{}");
        // A path that exists but is not the single absolute path the script prints.
        let roundabout = format!("{}/../nested/client.json\n", folder.display());
        assert!(Path::new(roundabout.trim()).exists());

        let overlong = vec![b'x'; MAX_RESULT + 1];
        let replies: [&[u8]; 6] = [
            b"synthetic.json\n",
            b"/tmp/two\nlines.json\n",
            b"/tmp/nul\0.json\n",
            &[0xff, b'/', b't', b'm', b'p', b'\n'],
            &overlong,
            roundabout.as_bytes(),
        ];

        for stdout in replies {
            assert_eq!(pick_with(&answered(stdout)), Err(()), "{stdout:?}");
        }
    }

    #[test]
    fn a_large_file_is_rejected() {
        let scratch = Scratch::new();
        let at_limit = scratch.file("at-limit.json", &vec![b'x'; LIMIT as usize]);
        let over_limit = scratch.file("over-limit.json", &vec![b'x'; LIMIT as usize + 1]);

        assert_eq!(
            pick_with(&answered(&stdout_for(&at_limit))),
            Ok(Some(vec![b'x'; LIMIT as usize]))
        );
        assert_eq!(pick_with(&answered(&stdout_for(&over_limit))), Err(()));
    }

    #[test]
    fn an_empty_file_is_rejected() {
        let scratch = Scratch::new();
        let path = scratch.file("empty.json", b"");

        assert_eq!(pick_with(&answered(&stdout_for(&path))), Err(()));
    }

    #[test]
    fn a_link_is_rejected() {
        let scratch = Scratch::new();
        let target = scratch.file("target.json", b"{}");
        let link = scratch.0.join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert_eq!(pick_with(&answered(&stdout_for(&link))), Err(()));
    }

    #[test]
    fn a_folder_or_missing_file_is_rejected() {
        let scratch = Scratch::new();
        let folder = scratch.folder("folder.json");
        let missing = scratch.0.join("missing.json");

        assert_eq!(pick_with(&answered(&stdout_for(&folder))), Err(()));
        assert_eq!(pick_with(&answered(&stdout_for(&missing))), Err(()));
    }
}
