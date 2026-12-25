# Technical Constraints

## Rune rewrite

Orbit v6 uses three native window roles with shared application state:

- **Agenda:** target a transient 340 × 480 pt German panel anchored to the menu bar item when available. Escape or loss of focus closes it. Choosing a day filters loaded occurrences locally. It does not extend the sync range. An empty day outside coverage says nothing about availability.
- **Settings:** an 800 × 560 pt window with a fixed sidebar and heading above scrolling content. **Kalender** shows one card per account with its calendars. A problem and its fix appear on the card. Rare actions sit in the account or calendar options. **Hinzufügen** opens one panel for sign-in, JSON import and client IDs. Keep selections keyed by account and calendar ID even when names match. **Browser** offers **Browserprofil** for Chrome.
- **Shield:** the host creates an overlay per display with shared reminders. A three-second hold dismisses the selected occurrence. A short press offers confirmation. The compact demo uses the same alert surface at a smaller size.

Shield layout target: center the clock, meeting title and button group horizontally at 50% of the full window width. Place the transparent day agenda toward the right only when it fits without overlap or shifting the main controls. Use no divider. Cap the agenda at 340 × 640 pt. Long days scroll and open near **Jetzt**. Only rows matching active reminders switch the alert. Keep overlap navigation when the agenda is hidden or misses a reminder.

Meeting countdowns omit seconds in the tray, Orbit, Agenda and Compact. The tray uses whole-hour thresholds above three hours, half-hour thresholds above two through three hours, and whole remaining minutes at two hours or less. Show **über** only between thresholds. Use **<1 Min.** for the last positive fraction of a minute and **Jetzt** at the start. Keep second-based hold and sound timing independent.

The engine requests at least the full local day alongside the visibility window, lookback and minimum protection horizon. It uses consecutive local midnights so the day can span 23 or 25 hours across daylight saving transitions. The agenda uses loaded events intersecting that day from selected calendars on enabled accounts. Historical and parallel agenda-only events provide context without becoming alerts. The requested range does not guarantee complete history. Keep coverage warnings visible.

**Ton** offers Glocke, Impuls and Aus. When enabled, repetition can be off, every 15 or 30 seconds, or before the start. **Mitteilungen → Öffnen…** opens the macOS notification settings only on an explicit production action outside preview. Permission remains under macOS control.

Rune keeps the alert active after a failed launch or missing Chrome profile. **Bei Fehler nachfragen** defaults on and offers retry or an explicit one-time system-browser launch for the current occurrence. Turning it off suppresses the prompt while retaining the warning. Neither setting authorizes automatic fallback.

The planned initial alert lead is one minute for fresh settings. Preserve saved lead times and calendar overrides. See [Rune verification](QUALITY.md#rune-verification).

Keep the Swift app as the behavioral reference. The Rust executable in `src/` owns Rune surfaces and macOS integration. Keep calendar rules and scheduling in `engine/` (`shield_engine`). Pin `rune` and `rune-notify` to the same revision in `Cargo.toml`.

Target launch behavior: `script/build_and_run.sh` builds and launches Rune by default. Native runtime checks also default to Rune. Require an explicit selection for the legacy Swift path. Settings preview must render the same Shield as a real alert with synthetic data, without opening meeting links or changing live reminders.

### Window recovery and diagnostics

Login stays quiet when the menu bar item is available. If tray setup fails, request Settings on the first poll. Finder reopen brings Settings forward even when already open. Defer focus while a Shield, join strip or browser recovery needs attention. Native close, tray navigation and reopen clear preview state so normal actions resume.

The agenda shows its status panel only while there is a problem. **Diagnoseexport …** opens **Allgemein** without starting a save. Only **Anonymer Diagnosebericht → Sichern…** opens the local save dialog. Cancelling leaves no report.

The account options show the last successful refresh in local time, or **Noch nie aktualisiert**. A failure keeps that time and shows a short German text on the card, with one fix button where a press helps. HTTP and OAuth details stay in the log and the diagnostic export.

Recovery and authentication log fixed operation and result codes. Refresh records add HTTP status, failure count and retry presence. The anonymous report includes issue flags and coarse success ages for enabled accounts. Exclude exact timestamps, identifiers, credentials, URLs, paths, request or response content and meeting details.

### Compact agenda target

Show the next meeting’s title, time, countdown and **Beitreten** action together. Use a colored calendar dot with source details on demand. Place **Heute** in the date navigation. When attention is needed, show one orange warning beside the month. Opening it reveals status and remedies. Give each toolbar icon a German hover label.

### Calendar refresh

Use the calendar override or summary when available, otherwise **Kalender**. Never display the ID as a fallback. An explicit timestamp offset takes precedence. Accept an offsetless event time only when its IANA zone resolves to one instant. Reject invalid dates, unknown zones, daylight-saving gaps and repeated local times without an offset. Missing or null `items` and malformed rows cannot establish empty coverage.

After a failed refresh, keep known meetings and **Beitreten** visible. Mark today’s coverage as unconfirmed or partial when the last fetch no longer covers it. Reserve the range warning for dates outside the requested window. Consolidate duplicate status messages and keep remedies accessible.

Use allowlisted diagnosis codes for OAuth, calendar-list and event failures, including malformed payloads, identity and date errors. Include a valid HTTP status only when available. HTTP success alone does not establish usable data. Never copy provider messages or payloads into diagnostics.

### Google desktop clients

In **Kalender → Hinzufügen → JSON-Datei wählen…**, choose a Google OAuth **Desktop app** export. Select **Verbinden** on the intended client to start sign-in. **JSON erneuern** requires the selected client’s ID. Cancellation, invalid JSON or a mismatched ID leaves existing clients intact. The client ID field in the same panel is for manual setup. It only adds a public ID. Blank input leaves saved clients unchanged.

Preferences retain ordered public IDs and explicit account bindings. Store imported desktop secrets per client in macOS Keychain. Save a replacement before switching providers. A denied write preserves the previous configuration. On restart, a failed read blocks only that client. If the item is absent, a saved ID may use `MEETING_SHIELD_GOOGLE_CLIENT_SECRET` only when `MEETING_SHIELD_GOOGLE_CLIENT_ID` matches exactly. For older clients missing a required secret, use **JSON erneuern** once. Keep both variables out of child processes.

Removing an account retains the client secret. Client removal saves the public ID in `pending_secret_deletions` in the same atomic settings write that removes the client. A denied deletion raises a warning. Rune retries after 30 seconds and on restart. Reuse waits until deletion succeeds and settings record its completion.

For a new JSON import, Rune checks that the Keychain item is absent, then saves a cleanup marker before writing the secret. Registration replaces the marker with the public client ID in one settings write. Workers start after that write succeeds. Alert preview defers registration. If Rune quits before registration, startup cleans up the unfinished import. Rotation of an existing client does not create a cleanup marker.

On first load of legacy Rune settings, the saved single client ID binds its existing accounts and reserves the original Rune Keychain service, `com.skeptomenos.meetingshield.rune.keychain`. Without a saved ID, accounts stay unbound even after adding a client. Other clients use separate Keychain services derived from their public IDs. Removing the original client never transfers its service. Swift tokens remain separate. [Reconnect Swift accounts](../README.md#connect-google-calendar-in-rune) using PKCE, a loopback callback and only `calendar.events.readonly` and `calendar.calendarlist.readonly`.

Each account belongs to one client. Each client has independent sign-in, cancellation, inventory recovery and calendar refresh. The coordinator combines results into one agenda and reminder schedule. A delayed or failed client can leave partial coverage while others refresh. Removing one account requires confirmation and leaves other bindings intact. Only an idle, empty client can be removed.

Use [isolated demo checks](QUALITY.md#rune-verification) for development. Live access, installation and publication require separate approval.

## Architecture

The following module layout describes the Swift reference.

Build Meeting Shield as a native macOS app with clear boundaries:

- SwiftUI for menu, settings, alert content, and normal app surfaces.
- AppKit for menu bar integration where needed, full-screen/topmost windows, notifications bridge points, activation policy, and system-level macOS behavior.
- Calendar providers behind a protocol; Google Calendar is the first implementation.
- Link extraction, eligibility, rules, scheduling, cache, and browser/profile resolution are testable services with no UI dependencies.
- UI observes app state; business logic must not live inside SwiftUI view bodies.

Prefer small types with explicit responsibilities over central manager objects that own everything.

### Module layout

- `Sources/MeetingShieldApp.swift` — `@main` + `AppDelegate` only.
- `Sources/Controllers/MeetingShieldController.swift` — published state + UI callback glue; delegates logic to services.
- `Sources/Services/RefreshCoordinator.swift` — refresh state machine: auth gating, protective fetch window, cache fallback, failure counting, re-entrancy coalescing.
- `Sources/Services/ReminderPipeline.swift` — pure events → due-reminders pipeline + `ReminderPresentationDecision`.
- `Sources/Services/GoogleOAuth/` — OAuth models, PKCE, loopback server, token client, credentials resolver.
- `Sources/Services/GoogleCalendar/` — provider actor, REST mapper, API DTOs.
- `Sources/Services/` — remaining injectable services (eligibility, scheduler, launcher, profiles, cache, state store, notification health, sound policy, timers, system events).
- `Sources/Views/` and `Sources/Views/Settings/` — SwiftUI surfaces and window controllers.

### Validation gate

`script/validate.sh` runs build → tests → smoke (assembled `dist/MeetingShield.app` runs `--smoke-test`) → drift checks. Follow the validation scope in [AGENTS.md](../AGENTS.md#commands); use [QUALITY.md](QUALITY.md) for change-specific acceptance.

## Swift And Concurrency

- Treat Swift 6 concurrency warnings as correctness issues.
- Keep UI mutations on the main actor.
- Keep network, cache, link extraction, and scheduler work off the main actor unless the API requires otherwise.
- Inject clocks, providers, launchers, and stores into services that need deterministic tests.
- Avoid unstructured background tasks that cannot be cancelled or observed.
- Do not block the main thread with calendar refresh, JSON parsing, browser discovery, or cache IO.

## Scheduling

Meeting Shield must be CPU and memory efficient:

- Use one lightweight next-action timer where possible.
- Do not poll the UI.
- Refresh Google Calendar every 60 seconds while awake, plus wake/unlock, network return, and settings changes.
- Schedule from cached normalized events so temporary network loss does not break alerts.
- Recompute reminders after refresh, wake, auth changes, and settings changes.

Snooze must never hide a reminder later than 10 seconds before event start.

## Calendar And Privacy

- Request read-only Google Calendar scopes only.
- Store OAuth tokens in Keychain only.
- Store local event cache with only alert/link/eligibility fields.
- Keep a 24-hour offline-protection cache plus selected visible window, capped at 7 days.
- Do not retain full descriptions after link extraction unless a specific feature requires it.
- Do not log meeting titles, descriptions, attendees, links, raw API bodies, or tokens by default.

Default eligibility:

- Include timed Google Calendar `default` events.
- Include accepted, tentative, and not-yet-answered events.
- Include meetings with and without links.
- Exclude cancelled, declined, all-day, free/available, focus time, out of office, working location, birthday, and from-Gmail events.

## Browser And Profile Launch

Resolution order:

1. Rule override.
2. Calendar default browser/profile.
3. Global default browser/profile.
4. System Default without profile selection.

Support Safari as browser-only. Support Chrome, Arc, and Chromium-based profile launching only where local testing proves the mechanism reliable.

If a selected profile cannot be launched:

- Non-urgent: ask the user to choose a profile or use the default profile.
- Urgent: open the browser default profile and show a visible warning in the fallback alert.

Never silently fail or silently open the wrong profile without telling the user.

## Full-Screen Alert

The alert is a reliability mechanism, not decoration:

- Show on every connected display.
- Stay visible until Join/Open, Snooze, or confirmed Dismiss.
- Do not switch Spaces in MVP.
- Do not block macOS security or permission prompts.
- `Join` or `Open Event` is primary.
- `Snooze` is large and safe.
- `Dismiss this event` is small and requires slide/hold confirmation.
- `Enter` activates Join/Open.
- `S` snoozes.
- `Esc` never dismisses.

After a clean Join/Open, show nothing: the reminder is done and the meeting window confirms it. A failed launch keeps the reminder and asks what to do. Only a launch that succeeded with a warning shows the slim fallback alert for about 10 seconds with `Open again` and `Dismiss this event`; Rune production never switches browser or profile by itself, so it does not normally occur there.

## Presentation And Wake Behavior

During Presentation mode, use macOS notifications instead of full-screen alerts.

Reliable triggers:

- Explicit menu toggle.
- Settings default.
- Current meeting/session override.
- Display mirroring only if locally verified as reliable.

Do not rely on Google Meet, Zoom, or Teams screen-share detection for MVP.

On wake/unlock:

- Refresh calendar immediately.
- Use macOS notifications only for 60 seconds.
- Resume normal full-screen alerts after the grace period.

## Test Strategy

On the audited macOS 27 environment, `CFFIXED_USER_HOME` isolates app data paths but does not isolate the normal macOS preference domain. Unit tests use unique UserDefaults suites. Interactive P04 fixtures use temporary bundle identifiers and preference domains, with synthetic configuration and cleanup read-back; they do not establish installed-app signing or permission acceptance. Evidence: `_planning/2026-08-31-p04-evidence.md`.

Use unit tests for deterministic services:

- Link extraction.
- Event normalization.
- Eligibility.
- Rule evaluation.
- Scheduler timing and snooze clamp.
- Reminder state and material-change fingerprints.
- Browser/profile resolution.
- Cache retention.

Use manual/macOS verification for system surfaces:

- Full-screen windows across available displays.
- Menu bar behavior.
- Notification permission behavior.
- Browser/profile launch.
- Wake/unlock behavior.

The capsule owns validation frequency and required commands; the change-specific checks above supplement that gate.
