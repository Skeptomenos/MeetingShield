// Append to CalendarModels (excluding CalendarFetchWindow), MeetingLinkExtractor,
// and the OccurrenceReminderState declaration. Run from the app directory.
struct SyntheticCache: Decodable { var events: [CalendarEventOccurrence] }
let input = try Data(contentsOf: URL(fileURLWithPath: "engine/tests/fixtures/import/swift-event-cache.json"))
let event = try JSONDecoder().decode(SyntheticCache.self, from: input).events[0]
let fp = event.materialFingerprint(detectedLinks: MeetingLinkExtractor().extractLinks(from: event))
let encoder = JSONEncoder()
encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
let records = [0.125, 0.25].map { delta in
    var copy = event
    copy.originalStartDate = event.startDate.addingTimeInterval(delta)
    var record = OccurrenceReminderState(occurrenceKey: copy.occurrenceKey, mutedUntilEventEnd: false, updatedAt: event.startDate)
    if delta == 0.125 {
        record.dismissedFingerprint = fp
    } else {
        record.acknowledgement = .init(fingerprint: fp, eventEnd: event.endDate)
    }
    return record
}
print(String(decoding: try encoder.encode(records), as: UTF8.self))
