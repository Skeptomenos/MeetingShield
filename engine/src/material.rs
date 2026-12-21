//! Interoperability with the Swift material fingerprint.
//!
//! The shipped app decides whether a dismissal or an acknowledgement still holds
//! by comparing `CalendarEventOccurrence.materialFingerprint(detectedLinks:)`
//! (`Sources/Models/CalendarModels.swift`) with the value it stored. A migration
//! must produce the *same* digest, or the app either re-alerts on meetings the
//! owner already dismissed or keeps a changed meeting silent.
//!
//! This module reproduces that digest exactly. It is an interoperability tool, not
//! the engine's own change detection: [`crate::Scheduler`] uses its own
//! fingerprint, and the two values never have to agree.
//!
//! # What the Swift function hashes
//!
//! `materialFingerprint` joins eight pieces with `U+001F` and hashes the UTF-8
//! bytes with SHA-256, rendering lowercase hex:
//!
//! 1. `ISO8601DateFormatter.stableString(from: startDate)`
//! 2. the same for `endDate`
//! 3. the sorted `normalizedURLString` values of the detected meeting links,
//!    joined with `|`
//! 4. `calendarID`
//! 5. `title`
//! 6. `meetingRoom ?? ""`
//! 7. `eventType.rawValue`
//! 8. `rsvpStatus.rawValue`
//!
//! `stableString` is an `ISO8601DateFormatter` with `.withInternetDateTime` and
//! `.withFractionalSeconds` in GMT, which renders `yyyy-MM-ddTHH:mm:ss.SSSZ` and
//! rounds to the nearest millisecond, carrying into the next second at 1000. The
//! rounding happens on the millisecond-resolution double Foundation passes to the
//! formatter, which is not the same as rounding the stored sub-second fraction:
//! `….0005` renders as `.001` and `….0004999` as `.000`. The fixtures in
//! `engine/tests/fixtures/material/` pin that behaviour on both sides of the
//! reference date.
//!
//! # Public API
//!
//! | Item | Purpose |
//! | --- | --- |
//! | [`swift_fingerprint`] | The Swift material fingerprint for one event. |
//! | [`swift_reference_string`] | The Swift `stableString` rendering of an instant. |
//! | [`SWIFT_REFERENCE_UNIX_SECONDS`] | Unix seconds at 2001-01-01T00:00:00Z, Swift's `Date` epoch. |
//!
//! # Input contract
//!
//! The two instants are Swift *reference* seconds (the value of
//! `Date.timeIntervalSinceReferenceDate`), not Unix seconds and not the whole
//! seconds in [`crate::Meeting`]. They are taken as `f64` precisely because Swift's
//! digest sees fractional seconds: two occurrences one millisecond apart hash
//! differently even though the engine stores both as the same second.
//!
//! [`swift_fingerprint`] returns `None` only when an instant has no representable
//! calendar time — a non-finite value or one far outside any date. It never falls
//! back to the epoch: a digest for the wrong instant would silently break a
//! migration comparison.
//!
//! # Limits
//!
//! * Values before the Common Era and beyond chrono's range return `None`.
//! * The link list is [`crate::calendar::NormalizedEvent::links`], which was shown
//!   to match the Swift extractor on every fixture case.
//! * A stored Swift value is only comparable while both sides hash the same
//!   event material. Fields this module cannot see (a provider's display name, a
//!   calendar colour) are not part of the Swift digest either.

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::calendar::NormalizedEvent;

/// Unix seconds at 2001-01-01T00:00:00Z, the reference date of Swift's `Date`.
///
/// [`crate::import::REFERENCE_DATE_UNIX_SECONDS`] carries the same instant for the
/// settings importer; a unit test keeps the two from drifting apart.
pub const SWIFT_REFERENCE_UNIX_SECONDS: i64 = crate::import::REFERENCE_DATE_UNIX_SECONDS;

/// The instant layout `ISO8601DateFormatter` writes with `.withFractionalSeconds`.
const SWIFT_TIMESTAMP_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.3fZ";

/// The separator Swift joins the fingerprint pieces with.
const PIECE_SEPARATOR: &str = "\u{1f}";

/// Render one instant the way the Swift app renders fingerprint input.
///
/// `reference_seconds` is a Swift `Date` value: seconds since 2001-01-01T00:00:00Z.
/// The result is `yyyy-MM-ddTHH:mm:ss.SSSZ` in UTC, rounded to the nearest
/// millisecond with a carry into the next second. Returns `None` when the instant
/// cannot be rendered; it never substitutes the epoch.
pub fn swift_reference_string(reference_seconds: f64) -> Option<String> {
    let millis = reference_millis(reference_seconds)?;
    let instant = DateTime::<Utc>::from_timestamp_millis(millis)?;
    Some(instant.format(SWIFT_TIMESTAMP_FORMAT).to_string())
}

/// The Swift material fingerprint of one event.
///
/// `start_reference` and `end_reference` are Swift reference seconds for the
/// event's start and end. The event supplies the remaining material: calendar,
/// title, room, event type, RSVP status, and the meeting links.
///
/// Returns `None` when either instant cannot be rendered.
pub fn swift_fingerprint(
    event: &NormalizedEvent,
    start_reference: f64,
    end_reference: f64,
) -> Option<String> {
    // Swift: `detectedLinks.map(\.normalizedURLString).sorted().joined(separator: "|")`.
    // `links()` already de-duplicates the way the extractor does.
    let mut urls: Vec<String> = event
        .links()
        .iter()
        .map(|link| link.normalized_url())
        .collect();
    urls.sort();
    let link_part = urls.join("|");

    let pieces = [
        swift_reference_string(start_reference)?,
        swift_reference_string(end_reference)?,
        link_part,
        event.calendar.clone(),
        event.title.clone(),
        event.meeting_room.clone().unwrap_or_default(),
        event.event_type.as_str().to_string(),
        event.rsvp.as_str().to_string(),
    ];
    let joined = pieces.join(PIECE_SEPARATOR);

    let digest = Sha256::digest(joined.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        hex.push(char::from(b"0123456789abcdef"[usize::from(byte & 0x0f)]));
    }
    Some(hex)
}

/// Milliseconds from the Unix epoch for one Swift reference instant.
///
/// The rendering follows what Foundation actually does: it hands the formatter a
/// `UDate`, milliseconds since the Unix epoch as a double, and the formatter rounds
/// that value to a whole millisecond, carrying into the next second. The
/// multiplication therefore happens *before* rounding, at a coarser magnitude,
/// and that is observable: the stored double for `….0005` renders as `.001`
/// because the product lands exactly on half a millisecond, while `….0004999`
/// renders as `.000`. Rounding the sub-second fraction directly would print
/// `.000` for both. The fixtures in `engine/tests/fixtures/material/` pin this.
///
/// The fraction is taken after flooring the instant, so a negative fraction such
/// as -1.0005 s renders as `…23:59:59.000Z` rather than `…58.999Z`.
fn reference_millis(reference_seconds: f64) -> Option<i64> {
    if !reference_seconds.is_finite() {
        return None;
    }
    let udate = (reference_seconds + SWIFT_REFERENCE_UNIX_SECONDS as f64) * 1000.0;
    if !udate.is_finite() {
        return None;
    }
    let seconds = (udate / 1000.0).floor();
    // Far outside any calendar date. The bound keeps the float-to-integer casts
    // meaningful; chrono rejects what remains out of range.
    if !seconds.is_finite() || seconds.abs() >= 9.0e15 {
        return None;
    }
    let seconds = seconds as i64;
    let fraction_millis = ((udate - seconds as f64 * 1000.0) + 0.5).floor() as i64;
    let (seconds, millis) = if fraction_millis >= 1000 {
        (seconds.checked_add(1)?, 0)
    } else {
        (seconds, fraction_millis.max(0))
    };
    seconds.checked_mul(1000)?.checked_add(millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{Busy, EventStatus, EventType, Rsvp};
    use crate::links;
    use serde::Deserialize;

    /// Produced by `engine/tests/fixtures/material/generate.sh`, which compiles the
    /// shipped Swift `materialFingerprint` and `MeetingLinkExtractor`.
    const FIXTURES: &str = include_str!("../tests/fixtures/material/swift-fingerprints.json");

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FixtureFile {
        reference_epoch_unix_seconds: f64,
        cases: Vec<FixtureCase>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FixtureCase {
        name: String,
        start_reference: f64,
        end_reference: f64,
        start_string: String,
        end_string: String,
        event: FixtureEvent,
        links: Vec<String>,
        fingerprint: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FixtureEvent {
        calendar: String,
        title: String,
        meeting_room: Option<String>,
        event_type: String,
        rsvp: String,
        #[serde(default)]
        conference: Vec<String>,
        location: Option<String>,
        description: Option<String>,
    }

    fn fixtures() -> FixtureFile {
        serde_json::from_str(FIXTURES).expect("material fixtures decode")
    }

    fn normalized(event: &FixtureEvent) -> NormalizedEvent {
        NormalizedEvent {
            id: "synthetic-event".to_string(),
            account: "synthetic-account".to_string(),
            calendar: event.calendar.clone(),
            title: event.title.clone(),
            // Deliberately unrelated to the reference instants: the fingerprint
            // must take its times from `start_reference` and `end_reference`.
            start: 0,
            end: 0,
            time_zone: Some("UTC".to_string()),
            is_all_day: false,
            event_type: EventType::from_google(Some(&event.event_type)),
            status: EventStatus::Confirmed,
            rsvp: Rsvp::from_google(Some(&event.rsvp)),
            busy: Busy::Busy,
            recurring_event_id: None,
            ical_uid: None,
            original_start: None,
            meeting_room: event.meeting_room.clone(),
            location: event.location.clone(),
            description: event.description.clone(),
            conference_links: event
                .conference
                .iter()
                .filter_map(|uri| links::conference_link(uri))
                .collect(),
            html_link: None,
            updated_at: None,
            organizer_domain: None,
            attendee_domains: Vec::new(),
        }
    }

    fn case<'a>(fixtures: &'a FixtureFile, name: &str) -> &'a FixtureCase {
        fixtures
            .cases
            .iter()
            .find(|case| case.name == name)
            .unwrap_or_else(|| panic!("missing fixture case {name}"))
    }

    #[test]
    fn the_reference_epoch_is_the_swift_reference_date() {
        let fixtures = fixtures();

        assert_eq!(
            fixtures.reference_epoch_unix_seconds as i64,
            SWIFT_REFERENCE_UNIX_SECONDS
        );
        assert_eq!(
            SWIFT_REFERENCE_UNIX_SECONDS,
            crate::import::REFERENCE_DATE_UNIX_SECONDS
        );
    }

    #[test]
    fn stable_strings_match_the_swift_formatter() {
        let fixtures = fixtures();
        assert!(!fixtures.cases.is_empty());

        for case in fixtures.cases {
            assert_eq!(
                swift_reference_string(case.start_reference).as_deref(),
                Some(case.start_string.as_str()),
                "{} start",
                case.name
            );
            assert_eq!(
                swift_reference_string(case.end_reference).as_deref(),
                Some(case.end_string.as_str()),
                "{} end",
                case.name
            );
        }
    }

    #[test]
    fn the_link_set_matches_the_swift_extractor() {
        for case in fixtures().cases {
            let event = normalized(&case.event);
            let mut ours: Vec<String> = event
                .links()
                .iter()
                .map(|link| link.normalized_url())
                .collect();
            ours.sort();
            let mut theirs = case.links;
            theirs.sort();

            assert_eq!(ours, theirs, "{}", case.name);
        }
    }

    #[test]
    fn every_fixture_fingerprint_is_reproduced() {
        for case in fixtures().cases {
            let event = normalized(&case.event);

            assert_eq!(
                swift_fingerprint(&event, case.start_reference, case.end_reference).as_deref(),
                Some(case.fingerprint.as_str()),
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn material_changes_change_the_fingerprint() {
        let fixtures = fixtures();
        let pairs = [
            ("plain timed meeting", "retitled"),
            ("plain timed meeting", "different room, same times"),
            ("plain timed meeting", "room and conference metadata"),
            ("plain timed meeting", "focus time"),
            ("plain timed meeting", "declined"),
            ("plain timed meeting", "one second later"),
            ("plain timed meeting", "same title on another calendar"),
            ("plain timed meeting", "link from location"),
            (
                "link from location",
                "conference metadata sorts ahead of the description",
            ),
            ("two links from one description", "links from description"),
            ("plain timed meeting", "untitled fallback title"),
        ];

        for (left, right) in pairs {
            let left = case(&fixtures, left);
            let right = case(&fixtures, right);
            assert_ne!(
                left.fingerprint, right.fingerprint,
                "the oracle should separate {:?} and {:?}",
                left.name, right.name
            );

            let left_value = swift_fingerprint(
                &normalized(&left.event),
                left.start_reference,
                left.end_reference,
            );
            let right_value = swift_fingerprint(
                &normalized(&right.event),
                right.start_reference,
                right.end_reference,
            );

            assert_ne!(left_value, right_value, "{} vs {}", left.name, right.name);
        }
    }

    #[test]
    fn immaterial_differences_keep_the_fingerprint() {
        let fixtures = fixtures();
        let plain = case(&fixtures, "plain timed meeting");
        let empty_room = case(&fixtures, "empty room and absent room hash alike");
        let located = case(&fixtures, "link from location");
        let duplicate = case(&fixtures, "same link in location and description");

        assert_eq!(plain.fingerprint, empty_room.fingerprint);
        assert_eq!(located.fingerprint, duplicate.fingerprint);

        for (left, right) in [(plain, empty_room), (located, duplicate)] {
            let left_value = swift_fingerprint(
                &normalized(&left.event),
                left.start_reference,
                left.end_reference,
            );
            let right_value = swift_fingerprint(
                &normalized(&right.event),
                right.start_reference,
                right.end_reference,
            );

            assert_eq!(left_value, right_value, "{} vs {}", left.name, right.name);
        }
    }

    #[test]
    fn millisecond_rounding_carries_and_ignores_sub_millisecond_noise() {
        let base = 790_160_400.0;

        // A fraction that rounds up carries into the next second, including one
        // that sits exactly on the half millisecond.
        assert_eq!(
            swift_reference_string(base + 0.9999).as_deref(),
            Some("2026-01-15T09:00:01.000Z")
        );
        assert_eq!(
            swift_reference_string(base + 0.9995).as_deref(),
            Some("2026-01-15T09:00:01.000Z")
        );
        // Half a millisecond rounds away from zero.
        assert_eq!(
            swift_reference_string(base + 0.0005).as_deref(),
            Some("2026-01-15T09:00:00.001Z")
        );
        // The stored double matters: half a millisecond rounds up, a hair below
        // does not, and a tenth of a millisecond above a half also rounds up.
        assert_eq!(
            swift_reference_string(base + 0.0004999).as_deref(),
            Some("2026-01-15T09:00:00.000Z")
        );
        assert_eq!(
            swift_reference_string(base + 0.1005).as_deref(),
            Some("2026-01-15T09:00:00.101Z")
        );
        // Two instants inside one millisecond render the same.
        assert_eq!(
            swift_reference_string(base + 0.100001).as_deref(),
            Some("2026-01-15T09:00:00.100Z")
        );
        assert_eq!(
            swift_reference_string(base + 0.100002).as_deref(),
            Some("2026-01-15T09:00:00.100Z")
        );
        // Before the reference date the fraction still rounds up with a carry.
        assert_eq!(
            swift_reference_string(-0.0005).as_deref(),
            Some("2001-01-01T00:00:00.000Z")
        );
        assert_eq!(
            swift_reference_string(-1.0005).as_deref(),
            Some("2000-12-31T23:59:59.000Z")
        );
    }

    #[test]
    fn an_unrepresentable_reference_has_no_fingerprint() {
        let fixtures = fixtures();
        let plain = case(&fixtures, "plain timed meeting");
        let event = normalized(&plain.event);

        for reference in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::MAX] {
            assert_eq!(swift_reference_string(reference), None, "{reference}");
            assert_eq!(
                swift_fingerprint(&event, reference, plain.end_reference),
                None,
                "{reference}"
            );
            assert_eq!(
                swift_fingerprint(&event, plain.start_reference, reference),
                None,
                "{reference}"
            );
        }
    }
}
