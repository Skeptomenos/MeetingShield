# Quality Discipline

## No Slop

Do not ship rushed, pattern-matched, or unverified work. Meeting Shield is a reliability product: a small false confidence can become a missed meeting.

Quality means:

- The implemented behavior matches `_planning/product-spec.md`.
- The exact changed path has been exercised.
- Failure modes are handled deliberately, especially sleep/wake, stale cache, notification permissions, browser/profile launch, snooze, dismiss, and auth expiry.
- Privacy-sensitive data is not logged or retained casually.

## Always Works Protocol

Before claiming completion, answer yes to all applicable checks:

1. Did I build or test the changed code?
2. Did I trigger the exact feature I changed?
3. Did I observe the expected result myself through tests, logs, UI, or a manual run?
4. Did I check for errors, warnings, crashes, permission prompts, and stale state?
5. Would I trust this during a real meeting start?

If any answer is no, say exactly what was not verified and why.

## Regression evidence and quality gates

Reproduce the defect with a failing test before the fix. For immediate data harm or a blocked pipeline, contain it first and document the exception. Record the failing assertion and command, the cause, the smallest fix, the sibling paths searched and why existing checks missed it. Prefer types that rule out the invalid state. Otherwise guard the whole defect class and keep the specific regression. A test added later cannot establish red-first order.

For visual changes, capture the same synthetic scene and viewport before and after. Label the build, surface and size. Check clipping, contrast, focus and control placement. Exercise the action separately: a screenshot cannot establish its effect.

- Rust: `script/test_rust_quality.sh` challenges the restrictions with forbidden operations and hidden lint overrides. Require the exact picker exception or remove it with its allowance. Check inactive source as well as compiled targets.
- Swift: `script/swift_quality.swift` checks forced unwraps, casts and tries in `Sources/` by path, scope and expression. The exception list may only shrink. Reject additions, substitutions, duplicates and stale entries. Remove an allowance with its last matching use.
- Runtime: queue Join and Reopen, then change or expire the occurrence before dispatch. Assert no browser call or acknowledgement. Pair a successful refresh with failed inventory recovery. Verify incomplete coverage remains visible and paused accounts cannot supply protection for active ones.

## Required Verification By Change Type

| Change | Required verification |
| --- | --- |
| Calendar logic | Unit tests for eligible/ineligible events and edge cases. |
| Snooze/dismiss | Tests proving per-occurrence state and no snooze past `start - 10s`. |
| Link extraction | Tests for Meet, Zoom, Teams, Webex, generic links, malformed links, and no-link events. |
| Browser/profile launch | Resolver tests plus manual launch check where the browser exists locally. |
| Full-screen alert UI | Manual run that shows alert windows on available displays. |
| Menu/settings UI | Manual interaction with the changed controls. |
| Cache/recovery | Tests or controlled manual run for stale/offline/auth-expired behavior. |
| Security/privacy | Inspect logs/storage paths for tokens, event titles, descriptions, attendees, and links. |

## Rune verification

From the app directory, run `script/validate.sh` for the combined Rust and Swift gate. For focused tests, use `cargo test --manifest-path engine/Cargo.toml` and `cargo test --locked`. Repeat the combined gate after runtime changes.

The combined gate includes the surface checker regression tests and headless window checks. For focused verification, build with `cargo build --locked` first. The demo scripts use synthetic state and temporary homes. Keep `--demo` explicit for manual previews. A plain launch can read real state and contact Google.

- `script/rune_smoke.sh` captures a headless demo snapshot and tree.
- `script/rune_window_check.sh` runs eight headless Rune cases, including multi-client settings. Use `script/rune_window_check.sh --surface alert-timeline` for the 1,440 × 900 pt timeline, `--surface alert-stress` for the 900 × 720 pt overlap case and `--surface compact` for the 470 × 304 pt alert. The earlier visible Swift test covers only the reference app. Inspect Rune snapshots and trees separately. Native Rune interaction still requires its own check.
- For a manual Rune check, run `target/debug/meeting-shield --demo --fullscreen-alert`. It shows one full-screen alert on the primary display using a synthetic noon scenario. Press **Escape** to quit. This check is separate from the Swift reference test.
- `script/rune_native_window_check.sh` opens a real demo fallback window on macOS and checks its size and natural exit.
- `script/rune_app.sh` assembles a local bundle. Use `script/rune_app.sh --verify-only` to recheck it without rebuilding.
- `bash script/test_rune_app.sh` checks synthetic signed and unsigned bundles for unexpected OAuth files, invalid icon headers and invalid signature records.

For the [compact agenda target](TECH.md#compact-agenda-target), verify the German panel at 340 × 480 pt with synthetic data. Check long titles, time, countdown and **Beitreten** for clipping. Trigger multiple warnings and verify one orange control beside the month opens all statuses and remedies. Check the clear state, calendar dot details, **Heute**, toolbar hover labels and keyboard access.

For Orbit v6, check these behaviors with synthetic fixtures:

- At 1,440 × 900 pt, check that the clock, title and button group each center at x = 720. Resize across the point where the right agenda fits. Verify no overlap or horizontal shift, scrolling near **Jetzt** and access to every reminder with the agenda hidden.
- Test tray labels just below, at and above 2, 2½, 3 and 4 hours. Inspect rendered Orbit, Agenda and Compact countdowns for stray seconds. Check **<1 Min.** before start and **Jetzt** at start.
- Verify that only active reminders can change selection. Include ongoing and overlapping agenda-only meetings, incomplete history and midnight crossings. Run the engine’s `sidebar_fetch_spans_elapsed_and_remaining_hours_on_dst_days` regression for both 23- and 25-hour days.
- Check flat agenda rows and quiet secondary controls in idle, hover and keyboard focus states. Test hidden titles in the right agenda.
- Use a fake clock and sound runner for Glocke, Impuls, silence and every repeat option. Check that disabling sound stops repeats. Simulate browser failure with prompting on and off, retry, system-browser choice and a changed meeting. Reject stale actions.
- Verify the notification shortcut requires an explicit press, stays inert in demo and preview, and reports an opening failure. Record actual sound playback, browser launch and macOS permission behavior separately if approved.
- Select dates inside and outside the visibility window. Verify the day list changes without widening the sync request or changing reminder eligibility. Include simultaneous events from identically named calendars on different accounts. Toggle one calendar and verify the other survives reload unchanged.
- With a fake launcher, verify a missing Chrome profile opens nothing on retry, keeps the alert due and requires an explicit system-browser choice. Confirm a one-time choice preserves the saved profile. Exercise JSON import, cancellation and rejection with isolated storage.
- Test short-press confirmation, interrupted holds and the three-second threshold. Verify that dismissing one occurrence leaves overlapping reminders active.
- For the planned one-minute default, test a fresh store separately from a saved two-minute preference and a calendar override. Check the scheduled alert time after reload.

Native verification target: confirm `script/build_and_run.sh` selects Rune by default. For each native scenario, use `target/debug/meeting-shield --demo --runtime-check <scenario>` with `timeout`, `close`, `reopen`, `dismiss` or `overlap`. Verify the strip lifecycle and that remaining or subsequent alerts stay reachable. Run legacy Swift checks only by explicit selection and label their evidence separately.

Open the Settings preview and compare it with the shared Rune Shield. Confirm that preview actions neither launch a browser nor alter live reminders. `script/rune_native_window_check.sh` alone covers only strip size and exit. Headless checks cannot establish menu bar anchoring, focus dismissal, settings window behavior or overlay placement across displays.

### Window recovery and diagnostics

Check quiet login, missing tray recovery and repeated Finder reopen with Settings hidden and visible. Reopen during a Shield, strip or browser recovery must wait without dismissing it. Close preview with the native window control and verify normal agenda actions resume.

Raise a problem, open the agenda status and choose **Diagnoseexport …**. Verify **Allgemein** opens without a picker. Without a problem, verify the agenda shows no status panel. Choose **Anonymer Diagnosebericht → Sichern…**, cancel, then repeat and save locally. Verify cancellation creates no report. Check exported content separately with synthetic privacy markers.

### Calendar refresh

Use synthetic pages for the [refresh rules](TECH.md#calendar-refresh). Check a missing summary, equivalent offset and IANA timestamps, and recurring occurrence identity. Reject ambiguous or nonexistent times, invalid dates, missing IDs and malformed pages. Compare a valid empty `items` array with a missing or null array.

With yesterday’s fetch window and repeated failures, check that today retains known meetings and **Beitreten**. Verify compact warnings, reachable remedies and a distinct out-of-range notice beyond the requested dates. Compare the German diagnosis with the allowlisted report code. Include malformed HTTP 200 responses and synthetic privacy markers. Never request a raw calendar response to diagnose a live failure.

### Multiple Google desktop clients

Use synthetic providers, temporary stores and fake Keychain services for [client isolation](TECH.md#google-desktop-clients). The following regression cases are defined in source. Record execution results separately.

- `src/storage.rs` and `src/google/` cover legacy ownership, unbound accounts and separate token stores. Check restart with and without a saved client ID. Inspect synthetic persistence for leaked desktop secrets, JSON and paths.
- `src/production/tests/clients.rs` exercises two clients with two accounts each, one agenda, isolated cancellation, wrong targets and removal across restart. `src/production/sync/tests.rs` covers held and failed refreshes and preservation of other clients’ cached meetings.
- Verify identical calendar names and shared IDs remain independently selectable. Trigger simultaneous alerts across clients and dismiss only one. Exercise same-ID reimport, wrong-client JSON, duplicate manual submission and cancellation with late callbacks.
- Exercise restart without reimport, same-ID rotation, denied writes, absent secrets and client versus account removal with a fake Keychain. Deny deletion, restart, re-add the ID and restore access. Verify cleanup precedes reuse and the next rotation survives restart. Open preview during a new import. Check both closing preview and quitting before registration, including failed settings writes.
- Simulate a missing secret and HTTP 403. Verify the affected account’s German remedy and unchanged last success. Check that peer success cannot advance it. Run `rune-tests/diagnostic_privacy.rs` against synthetic markers and inspect structured logs separately.

Live checks remain open: with separate approval, connect accounts under distinct clients, relaunch without reimport, confirm Keychain recovery and verify combined reminders while one client needs reconnection.

Follow the [Rune isolation constraints](TECH.md#rune-rewrite). Only with separate approval, verify [production setup](../README.md#connect-google-calendar-in-rune), browser consent, Keychain persistence across relaunch, calendar refresh and recovery after network loss. Check notification delivery and multi-display behavior on macOS separately. Record outcomes without credentials, calendar data or meeting links. Leave unexercised paths open.

## Reality Checks

- Do not write "should work" unless you also state what remains unverified.
- Do not rely on reading code as proof of UI behavior.
- Do not mark browser/profile behavior done without testing the actual launch command or API.
- Do not mark sleep/wake behavior done without either a manual wake test or a small injectable clock/system-event test around the recovery logic.
- Do not suppress full-screen alerts from weak heuristics; missed real meetings are worse than extra visible alerts.

## Error Handling Standard

Meeting Shield should fail visibly and recoverably:

- Calendar refresh failure keeps using the 24-hour cache and marks stale state.
- Auth expiry prompts re-auth without full-screen takeover.
- Missing browser profile asks the user when non-urgent, or opens the default profile with a warning when urgent.
- Disabled notification permission warns because Presentation mode depends on macOS notifications.
- Linkless events still alert and use `Open Event`.

## Logging Standard

Default logs may include operational state such as refresh success/failure, scheduler decisions, and anonymized counts.

Default logs must not include:

- OAuth tokens.
- Meeting titles.
- Event descriptions.
- Attendee names/emails.
- Meeting links.
- Raw calendar response bodies.

Use redacted IDs or compact fingerprints when debugging reminder state.
