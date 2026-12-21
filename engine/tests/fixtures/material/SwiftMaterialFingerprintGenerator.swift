// Generates `swift-fingerprints.json` from the real app sources.
//
// This file is not part of the engine. `generate.sh` compiles it together with
// `Sources/Models/CalendarModels.swift` and `Sources/Services/MeetingLinkExtractor.swift`,
// so the fingerprints and the link sets come from the shipped Swift implementation,
// not from a re-implementation.
//
// Each case records what the engine needs to rebuild the same fingerprint:
// `calendar`, `title`, `meetingRoom`, `eventType`, `rsvpStatus`, the inputs the
// extractor reads (conference URIs, location, description), the links the real
// extractor found, the two instants as Swift reference seconds, and the two
// `stableString` renderings.

import Foundation

struct EventFixture: Codable {
    let calendar: String
    let title: String
    let meetingRoom: String?
    let eventType: String
    let rsvp: String
    let conference: [String]
    let location: String?
    let description: String?
}

struct FixtureCase: Codable {
    let name: String
    let startReference: Double
    let endReference: Double
    let startString: String
    let endString: String
    let event: EventFixture
    /// `MeetingLink.normalizedURLString` for every link the extractor found, in
    /// extractor order.
    let links: [String]
    let fingerprint: String
}

struct FixtureFile: Codable {
    let generator: String
    let swiftVersion: String
    let referenceEpochUnixSeconds: Double
    let cases: [FixtureCase]
}

/// One synthetic occurrence, with conference links built the way the Google
/// mapper builds them: the kind comes from the real extractor, the URL is the
/// entry point itself.
func occurrence(
    title: String,
    start: Date,
    end: Date,
    calendar: String,
    room: String?,
    type: EventType,
    rsvp: RSVPStatus,
    location: String?,
    description: String?,
    conference: [String]
) -> CalendarEventOccurrence {
    let links: [MeetingLink] = conference.compactMap { uri in
        guard
            let kind = MeetingLinkExtractor.extractURLs(from: uri, source: .conferenceMetadata).first?.kind,
            let url = URL(string: uri)
        else { return nil }
        return MeetingLink(url: url, kind: kind, source: .conferenceMetadata)
    }
    return CalendarEventOccurrence(
        providerID: "google",
        eventID: "synthetic-event",
        calendarID: calendar,
        calendarDisplayName: "Synthetic primary",
        accountID: "synthetic-account",
        accountDisplayName: "Synthetic account",
        iCalUID: "synthetic@example.invalid",
        recurringEventID: nil,
        originalStartDate: nil,
        title: title,
        startDate: start,
        endDate: end,
        timeZoneIdentifier: "UTC",
        eventType: type,
        status: .confirmed,
        rsvpStatus: rsvp,
        busyState: .busy,
        isAllDay: false,
        organizerDomain: "example.invalid",
        attendeeDomains: ["example.invalid"],
        location: location,
        meetingRoom: room,
        eventDescription: description,
        conferenceLinks: links,
        htmlLink: nil,
        updatedAt: nil,
        isFromCache: false
    )
}

func makeCase(
    _ name: String,
    start: Double,
    end: Double,
    title: String = "Synthetic design review",
    calendar: String = "synthetic-account::primary",
    room: String? = nil,
    type: EventType = .defaultEvent,
    rsvp: RSVPStatus = .accepted,
    location: String? = nil,
    description: String? = nil,
    conference: [String] = []
) -> FixtureCase {
    let startDate = Date(timeIntervalSinceReferenceDate: start)
    let endDate = Date(timeIntervalSinceReferenceDate: end)
    let event = occurrence(
        title: title,
        start: startDate,
        end: endDate,
        calendar: calendar,
        room: room,
        type: type,
        rsvp: rsvp,
        location: location,
        description: description,
        conference: conference
    )
    // Exactly what the app hashes: the extractor's own output for this event.
    let detected = MeetingLinkExtractor().extractLinks(from: event)
    return FixtureCase(
        name: name,
        startReference: startDate.timeIntervalSinceReferenceDate,
        endReference: endDate.timeIntervalSinceReferenceDate,
        startString: ISO8601DateFormatter.stableString(from: startDate),
        endString: ISO8601DateFormatter.stableString(from: endDate),
        event: EventFixture(
            calendar: event.calendarID,
            title: event.title,
            meetingRoom: event.meetingRoom,
            eventType: event.eventType.rawValue,
            rsvp: event.rsvpStatus.rawValue,
            conference: conference,
            location: event.location,
            description: event.eventDescription
        ),
        links: detected.map(\.normalizedURLString),
        fingerprint: event.materialFingerprint(detectedLinks: detected).value
    )
}

@main
struct SwiftMaterialFingerprintGenerator {
    static func main() throws {
        // 2026-01-15T09:00:00Z as Swift reference seconds.
        let base: Double = 790_160_400.0

        let cases: [FixtureCase] = [
            makeCase("plain timed meeting", start: base, end: base + 1_800),
            makeCase(
                "room and conference metadata",
                start: base,
                end: base + 1_800,
                room: "BER - R99 - Boardroom",
                conference: ["https://meet.google.com/abc-defg-hij"]
            ),
            makeCase(
                "different room, same times",
                start: base,
                end: base + 1_800,
                room: "Synthetic room B"
            ),
            makeCase(
                "quarter-second references",
                start: base + 0.25,
                end: base + 1_800.75
            ),
            makeCase(
                "sub-second references at the millisecond boundary",
                start: base + 0.9999,
                end: base + 1_800.0005
            ),
            makeCase(
                "fraction just below half a millisecond",
                start: base + 0.0004999,
                end: base + 1_800.0004999
            ),
            makeCase(
                "fraction at half a millisecond",
                start: base + 0.0005,
                end: base + 1_800.0005
            ),
            makeCase(
                "fraction at a carried half millisecond",
                start: base + 0.9995,
                end: base + 1_800.9995
            ),
            makeCase(
                "references below one millisecond",
                start: base + 0.100001,
                end: base + 1_800.100002
            ),
            makeCase(
                "link from location",
                start: base,
                end: base + 1_800,
                location: "Join at meet.google.com/abc-defg-hij"
            ),
            makeCase(
                "links from description",
                start: base,
                end: base + 1_800,
                description: """
                Join: https://company.zoom.us/j/123
                Backup: https://teams.microsoft.com/l/meetup-join/abc
                Notes: https://example.com/docs
                """
            ),
            makeCase(
                "same link in location and description",
                start: base,
                end: base + 1_800,
                location: "meet.google.com/abc-defg-hij",
                description: "Join https://meet.google.com/abc-defg-hij"
            ),
            makeCase(
                "conference metadata sorts ahead of the description",
                start: base,
                end: base + 1_800,
                description: "Backup: https://zoom.us/j/999",
                conference: ["https://meet.google.com/abc-defg-hij"]
            ),
            makeCase(
                "two links from one description",
                start: base,
                end: base + 1_800,
                description: "https://zoom.us/j/1 and https://meet.google.com/abc-defg-hij"
            ),
            makeCase(
                "unicode title",
                start: base,
                end: base + 1_800,
                title: "Café planning — 日本語 🎉"
            ),
            makeCase(
                "empty room and absent room hash alike",
                start: base,
                end: base + 1_800,
                room: ""
            ),
            makeCase(
                "focus time",
                start: base,
                end: base + 1_800,
                type: .focusTime
            ),
            makeCase(
                "declined",
                start: base,
                end: base + 1_800,
                rsvp: .declined
            ),
            makeCase(
                "one second later",
                start: base + 1,
                end: base + 1_801
            ),
            makeCase(
                "same title on another calendar",
                start: base,
                end: base + 1_800,
                calendar: "synthetic-account::secondary"
            ),
            makeCase(
                "retitled",
                start: base,
                end: base + 1_800,
                title: "Synthetic design review, revised"
            ),
            makeCase(
                "before the reference date",
                start: -1.5,
                end: -0.25
            ),
            makeCase(
                "negative sub-millisecond references",
                start: -1.0005,
                end: -0.0005
            ),
            makeCase(
                "untitled fallback title",
                start: base,
                end: base + 1_800,
                title: "Untitled event"
            ),
        ]

        let file = FixtureFile(
            generator: "engine/tests/fixtures/material/SwiftMaterialFingerprintGenerator.swift",
            swiftVersion: ProcessInfo.processInfo.environment["SWIFT_VERSION"] ?? "unknown",
            referenceEpochUnixSeconds: 978_307_200,
            cases: cases
        )

        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        let data = try encoder.encode(file)
        FileHandle.standardOutput.write(data)
        FileHandle.standardOutput.write(Data("\n".utf8))
    }
}
