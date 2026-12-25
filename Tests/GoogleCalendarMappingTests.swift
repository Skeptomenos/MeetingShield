import Foundation
import Testing
@testable import MeetingShield

@Suite("Google Calendar mapping")
struct GoogleCalendarMappingTests {
    @Test("Only absent, null and empty summaries use the fallback title")
    func mapsOptionalEventSummaries() throws {
        let calendar = UserCalendar(id: "primary", accountID: "acct", accountDisplayName: "Account",
                                    displayName: "Work", isPrimary: true, isSelected: true, colorHex: nil)
        let data = Data("""
        {"items":[
          {"id":"missing","start":{"date":"2026-06-01"},"end":{"date":"2026-06-02"}},
          {"id":"null","summary":null,"start":{"date":"2026-06-01"},"end":{"date":"2026-06-02"}},
          {"id":"empty","summary":"","start":{"date":"2026-06-01"},"end":{"date":"2026-06-02"}},
          {"id":"spaces","summary":"  ","start":{"date":"2026-06-01"},"end":{"date":"2026-06-02"}},
          {"id":"title","summary":"  Review  ","start":{"date":"2026-06-01"},"end":{"date":"2026-06-02"}}
        ]}
        """.utf8)
        let events = try GoogleCalendarMapper().mapEventList(data: data, calendar: calendar).events
        #expect(events.map(\.title) == ["Untitled event", "Untitled event", "Untitled event", "  ", "  Review  "])
    }

    @Test("Calendar access metadata survives mapping and storage without changing visibility", arguments: ["reader", "writerWithoutPrivateAccess", "freeBusyReader", "none", "futureRole"])
    func calendarAccessMetadataSurvivesMapping(role: String) throws {
        let data = Data("""
        {"items":[{"id":"synthetic-access-calendar","summary":"Synthetic access","selected":true,"accessRole":"\(role)"}]}
        """.utf8)
        let mapped = try GoogleCalendarMapper().mapCalendarList(data: data, accountID: "synthetic-account").calendars
        let calendars = try JSONDecoder().decode([UserCalendar].self, from: JSONEncoder().encode(mapped))
        let encoded = try #require(JSONSerialization.jsonObject(with: JSONEncoder().encode(calendars)) as? [[String: Any]])

        #expect(encoded.first?["accessRole"] as? String == role)
        #expect((calendars.first?.eventAccessWarning != nil) == ["freeBusyReader", "none", "futureRole"].contains(role))
        #expect(calendars.first?.isSelected == true)
        #expect(AppSettingsSnapshot.defaults.protectedCalendars(from: calendars).map(\.id) == mapped.map(\.id))
    }

    @Test("Maps event types RSVP all-day free conference metadata recurrence and cancelled events")
    func mapsGoogleEvents() throws {
        let calendar = UserCalendar(id: "primary", accountID: "acct", accountDisplayName: "Account", displayName: "Work", isPrimary: true, isSelected: true, colorHex: nil)
        let url = try #require(Bundle.module.url(forResource: "google-events", withExtension: "json", subdirectory: "Fixtures"))
        let data = try Data(contentsOf: url)

        let (events, eventsPageToken) = try GoogleCalendarMapper().mapEventList(data: data, calendar: calendar)

        #expect(eventsPageToken == nil)
        #expect(events.count == 3)
        #expect(events[0].eventType == .defaultEvent)
        #expect(events[0].rsvpStatus == .accepted)
        #expect(events[0].conferenceLinks.first?.kind == .googleMeet)
        #expect(events[0].recurringEventID == "series-1")
        #expect(events[0].meetingRoom == "BER - R99 - Boardroom")
        #expect(events[1].isAllDay)
        #expect(events[1].busyState == .free)
        #expect(events[1].eventType == .focusTime)
        #expect(events[2].status == .cancelled)
    }

    @Test("Calendar list mapping scopes IDs by Google account")
    func calendarListMappingScopesIDsByAccount() throws {
        let data = Data("""
        {
          "items": [
            {
              "id": "first@example.com",
              "summary": "First Account",
              "primary": true,
              "selected": true,
              "backgroundColor": "#0A84FF"
            },
            {
              "id": "team-calendar@example.com",
              "summary": "Team Calendar",
              "hidden": false
            }
          ]
        }
        """.utf8)

        let (calendars, listPageToken) = try GoogleCalendarMapper().mapCalendarList(data: data)

        #expect(listPageToken == nil)
        #expect(calendars.map(\.id) == [
            "first@example.com::first@example.com",
            "first@example.com::team-calendar@example.com"
        ])
        #expect(Set(calendars.map(\.accountID)) == ["first@example.com"])
        #expect(calendars[0].accountDisplayName == "First Account")
        #expect(calendars[1].sourceCalendarID == "team-calendar@example.com")
    }

    @Test("Calendar selection honors Google's selected flag, fails safe when absent")
    func calendarSelectionHonorsSelectedFlag() throws {
        let data = Data("""
        {
          "items": [
            {
              "id": "shown@example.com",
              "summary": "Shown",
              "primary": true,
              "selected": true
            },
            {
              "id": "unchecked@example.com",
              "summary": "Unchecked in Google UI",
              "selected": false
            },
            {
              "id": "unspecified@example.com",
              "summary": "No selected field"
            },
            {
              "id": "hidden@example.com",
              "summary": "Hidden",
              "selected": true,
              "hidden": true
            }
          ]
        }
        """.utf8)

        let (calendars, _) = try GoogleCalendarMapper().mapCalendarList(data: data)
        let selection = Dictionary(
            calendars.compactMap { calendar in calendar.sourceCalendarID.map { ($0, calendar.isSelected) } },
            uniquingKeysWith: { _, new in new }
        )

        #expect(selection["shown@example.com"] == true)
        #expect(selection["unchecked@example.com"] == false)
        // Absent flag fails safe toward protection (extra alerts beat missed meetings).
        #expect(selection["unspecified@example.com"] == true)
        #expect(selection["hidden@example.com"] == false)
    }
}
