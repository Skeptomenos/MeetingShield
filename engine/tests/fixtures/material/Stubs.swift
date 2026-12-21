// Stands in for the one type `CalendarModels.swift` uses outside its own file.
//
// `CalendarFetchWindow.protective` mentions `MenuVisibilityWindow`, which lives in
// the app's settings layer. That method and this stub have nothing to do with
// `materialFingerprint`, which is compiled verbatim from the shipped source.

import Foundation

struct MenuVisibilityWindow {
    func endDate(from start: Date, calendar: Calendar = .current) -> Date {
        start
    }
}
