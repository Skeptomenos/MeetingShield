//! Native Save sheet. The production host supplies the UI handle; demos never open it.

use std::cell::RefCell;
use std::io::{self, Write};
use std::path::Path;

use rune::{AppHandle, El, FileDialogOptions, Tx, col, el, text};

use super::controls::{self, Tok};
use crate::state::State;

thread_local! {
    static HOST: RefCell<Option<AppHandle<State>>> = const { RefCell::new(None) };
}

pub fn install_diagnostic_export(app: AppHandle<State>) {
    HOST.with_borrow_mut(|slot| *slot = Some(app));
}

const SAVING: &str = "Bericht wird gespeichert…";
const FAILED: &str =
    "Speichern fehlgeschlagen. Wähle einen neuen Dateinamen oder einen anderen Ordner.";

pub(super) fn section(state: &State, p: Tok) -> El {
    let status = state.edit.diagnostic_export_status.as_deref();
    let button = el()
        .key("export-diagnostics")
        .role("button")
        .label("Anonymen Diagnosebericht sichern")
        .focusable(true)
        .disabled(status == Some(SAVING))
        .h(32.)
        .center()
        .radius(7.)
        .hover(p.track)
        .child(
            text("Anonymen Bericht sichern…")
                .font(rune::TextStyle::new(14., 450.))
                .color(p.accent)
                .a11y_hidden(),
        )
        .on_press(|s: &mut State, tx: &mut Tx| {
            let Some(app) = HOST.with_borrow(Clone::clone) else {
                s.edit.diagnostic_export_status =
                    Some("Im Demomodus ist der Export deaktiviert.".into());
                return;
            };
            request(s, tx, move |path, report| {
                std::thread::Builder::new()
                    .name("diagnostic-export".into())
                    .spawn(move || {
                        let result = write_report(&path, &report);
                        app.update(move |state, _| {
                            state.edit.diagnostic_export_status = Some(
                                match result {
                                    Ok(()) => "Bericht gespeichert.",
                                    Err(_) => FAILED,
                                }
                                .into(),
                            );
                        });
                    })
                    .is_ok()
            });
        });
    let mut body = col().w_full().gap(4.).child(controls::row_with(
        p,
        "diagnostic-export-row",
        "Kalenderabgleich",
        Some("Ohne Namen, Adressen oder Termine."),
        button,
    ));
    if let Some(message) = status {
        body = body.child(controls::caption(p, "diagnostic-export-status", message));
    }
    controls::section(p, "diagnostic-export", "Diagnose", [body])
}

fn request(
    s: &mut State,
    tx: &mut Tx,
    start: impl FnOnce(std::path::PathBuf, String) -> bool + 'static,
) {
    if s.edit.diagnostic_export_status.as_deref() == Some(SAVING) {
        return;
    }
    s.edit.diagnostic_export_status = None;
    let options = FileDialogOptions {
        title: "Anonymen Diagnosebericht sichern".into(),
        file_name: Some("Meeting-Shield-Diagnose.txt".into()),
        ..FileDialogOptions::new()
            .filter("Text", &["txt"])
            .add_to_recent(false)
    };
    tx.save_file(options, move |state: &mut State, answer, _| {
        state.edit.diagnostic_export_status = match answer {
            Ok(None) => None,
            Ok(Some(path)) if path.is_absolute() => {
                let started = start(path, crate::diagnostics::report(state));
                Some(if started { SAVING } else { FAILED }.into())
            }
            _ => Some(FAILED.into()),
        };
    });
}

fn write_report(path: &Path, report: &str) -> io::Result<()> {
    // Never truncate an existing file or follow a replacement symlink.
    let mut file = std::fs::File::create_new(path)?;
    file.write_all(report.as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn existing_files_are_never_overwritten_and_only_the_chosen_report_is_saved() {
        let destination = std::env::temp_dir().join(format!(
            "meeting-shield-export-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let report = crate::diagnostics::report(&crate::demo::state());
        write_report(&destination, &report).unwrap();
        assert_eq!(
            write_report(&destination, "other").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), report);
        std::fs::remove_file(destination).unwrap();
    }

    #[test]
    fn picker_is_inert_until_confirmation_and_exports_only_the_anonymous_report() {
        use std::{cell::RefCell, rc::Rc};
        let mut state = crate::demo::state();
        let private = "private@example.invalid";
        state.warnings.status = Some(private.into());
        state.accounts[0].email = private.into();
        let expected = crate::diagnostics::report(&state);
        assert!(!expected.contains(private));
        let mut rt = Runtime::new(state, |_, _| el(), (800., 560.), Env::new(false, 1.));
        rt.frame(0.);
        let calls = Rc::new(RefCell::new(Vec::new()));
        for choice in [
            None,
            Some("relative.txt".into()),
            Some(std::env::temp_dir().join("chosen.txt")),
        ] {
            let sent = calls.clone();
            rt.update(move |s, tx| {
                request(s, tx, move |path, body| {
                    sent.borrow_mut().push((path, body));
                    true
                })
            });
            rt.frame(0.);
            let (kind, options) = rt.file_dialog().unwrap();
            assert_eq!(kind, rune::FileDialogKind::Save);
            assert!(options.directory.is_none());
            assert!(calls.borrow().is_empty());
            rt.resolve_file_dialog(choice).unwrap();
            rt.frame(0.);
        }
        assert_eq!(
            *calls.borrow(),
            vec![(std::env::temp_dir().join("chosen.txt"), expected)]
        );
    }
}
