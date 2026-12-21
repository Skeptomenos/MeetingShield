//! Refresh timing: the poll interval, refresh health and the protective fetch window.
//!
//! Swift reference: `MeetingShieldController.start` (the sixty-second refresh timer),
//! `RefreshCoordinator.isStale` with `refreshHealthMessage`, and
//! `CalendarFetchWindow.protective(now:visibilityWindow:)`. Times are Unix seconds.
//!
//! A refresh reason is a host concern. Swift uses it for logging and for coalescing one
//! trailing refresh, which [`super::Coordinator`] owns, so this module holds no reason
//! logic. A wake from sleep is a tick gap, which [`crate::scheduler::WAKE_GAP_SECONDS`]
//! already defines; the host maps a wake to a refresh.
//!
//! The thresholds mirror the Swift oracle:
//!
//! - A fetch counts as [`Health::Stale`] from [`REFRESH_STALE_SECONDS`] of age or
//!   [`FAILURE_STALE_THRESHOLD`] consecutive failures, whichever comes first
//!   (`RefreshCoordinator.isStale`).
//! - Data older than [`EXPIRED_AFTER_SECONDS`] counts as [`Health::Expired`], the
//!   "Calendar data is older than 24 hours." message. The boundary is strict, as in Swift.
//! - The fetch window always keeps [`crate::storage::MINIMUM_PROTECTION_HORIZON`] ahead and
//!   [`crate::storage::LOOKBACK_SECONDS`] behind, so a short visibility kind can never
//!   shrink offline protection.

use chrono::{DateTime, Days, Duration, Local, LocalResult, NaiveDateTime, TimeZone};

use super::Window;
use crate::preferences::{
    VisibilityWindow, MAX_VISIBILITY_DAYS, MIN_VISIBILITY_DAYS, MIN_VISIBILITY_HOURS,
    VISIBILITY_NEXT_DAYS, VISIBILITY_NEXT_HOURS, VISIBILITY_NEXT_MEETING_ONLY, VISIBILITY_TODAY,
};

/// The refresh timer repeats at this interval. Swift `refreshTimer` in `start()`.
pub const REFRESH_INTERVAL_SECONDS: i64 = 60;

/// A fetch this old may be stale. Swift `isStale` and "Calendar data may be stale.".
///
/// Not to be confused with [`crate::storage::STALE_AFTER_SECONDS`], which is the age at
/// which the cache itself must not be presented as current.
pub const REFRESH_STALE_SECONDS: i64 = 5 * 60;

/// Consecutive failed refreshes that make an account stale whatever its age.
pub const FAILURE_STALE_THRESHOLD: u32 = 2;

/// Data older than this is [`Health::Expired`].
///
/// The same instant as the cache boundary, so health and cache agree on when a fetch stops
/// being evidence.
pub const EXPIRED_AFTER_SECONDS: i64 = crate::storage::STALE_AFTER_SECONDS;

/// How far [`VISIBILITY_NEXT_MEETING_ONLY`] reaches, in days.
pub const NEXT_MEETING_ONLY_DAYS: i64 = 7;

/// How much a fetch can be trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// Fetched within both thresholds.
    Fresh,
    /// Old enough or failing enough to warn, still usable.
    Stale,
    /// Older than a day. A refetch must replace it before anyone trusts it.
    Expired,
    /// No fetch is recorded for this account.
    Missing,
}

/// How much a fetch for one account can be trusted at `now`.
///
/// `failures` counts consecutive failed refreshes for that account. A missing fetch is
/// [`Health::Missing`] whatever the failure count: there is no age to judge.
pub fn health(now: i64, fetched_at: Option<i64>, failures: u32) -> Health {
    let Some(fetched_at) = fetched_at else {
        return Health::Missing;
    };
    let age = now.saturating_sub(fetched_at);
    if age > EXPIRED_AFTER_SECONDS {
        Health::Expired
    } else if failures >= FAILURE_STALE_THRESHOLD || age >= REFRESH_STALE_SECONDS {
        Health::Stale
    } else {
        Health::Fresh
    }
}

/// When the refresh timer fires next: one interval after `now`.
pub fn next_refresh_at(now: i64) -> i64 {
    now.saturating_add(REFRESH_INTERVAL_SECONDS)
}

/// The window a refresh must fetch, resolved in the host timezone.
pub fn protective_window(now: i64, visibility: &VisibilityWindow) -> Option<Window> {
    protective_window_in_timezone(now, visibility, &Local)
}

/// [`protective_window`] with an explicit timezone for calendar days.
///
/// The end is the later of the visibility end and
/// [`crate::storage::MINIMUM_PROTECTION_HORIZON`], so a short visibility kind never shrinks
/// offline protection. `None` means an instant cannot be represented; the caller then has
/// no safe window.
pub fn protective_window_in_timezone<Tz: TimeZone>(
    now: i64,
    visibility: &VisibilityWindow,
    timezone: &Tz,
) -> Option<Window> {
    let day = local_day(
        DateTime::from_timestamp(now, 0)?
            .with_timezone(timezone)
            .date_naive(),
        timezone,
    )?;
    let end = visibility_end(now, visibility, timezone)?
        .max(day.end)
        .max(now.checked_add(crate::storage::MINIMUM_PROTECTION_HORIZON)?);
    Some(Window {
        start: now
            .checked_sub(crate::storage::LOOKBACK_SECONDS)?
            .min(day.start),
        end,
    })
}

/// Half-open local calendar day, including short and long clock-change days.
pub fn local_day<Tz: TimeZone>(date: chrono::NaiveDate, timezone: &Tz) -> Option<Window> {
    Some(Window {
        start: resolve_local(timezone, date.and_hms_opt(0, 0, 0)?)?,
        end: resolve_local(timezone, date.succ_opt()?.and_hms_opt(0, 0, 0)?)?,
    })
}

/// The end of what the person asked to see. Swift `MenuVisibilityWindow.endDate(from:)`.
///
/// An unknown kind keeps only the protection floor: a value this module cannot interpret
/// must not reduce coverage.
pub fn visibility_end<Tz: TimeZone>(
    now: i64,
    visibility: &VisibilityWindow,
    timezone: &Tz,
) -> Option<i64> {
    match visibility.kind.as_str() {
        VISIBILITY_NEXT_MEETING_ONLY => now.checked_add(NEXT_MEETING_ONLY_DAYS * 24 * 60 * 60),
        VISIBILITY_NEXT_HOURS => {
            let hours = i64::from(visibility.hours.max(MIN_VISIBILITY_HOURS));
            now.checked_add(hours.checked_mul(60 * 60)?)
        }
        VISIBILITY_TODAY => next_local_day_start(now, timezone),
        VISIBILITY_NEXT_DAYS => {
            let days = i64::from(
                visibility
                    .days
                    .clamp(MIN_VISIBILITY_DAYS, MAX_VISIBILITY_DAYS),
            );
            local_day_shift(now, days, timezone)
        }
        _ => now.checked_add(crate::storage::MINIMUM_PROTECTION_HORIZON),
    }
}

/// The first instant of the next local calendar day, resolved in `timezone`.
///
/// Swift `calendar.startOfDay(for: calendar.date(byAdding: .day, value: 1, to: now))`.
fn next_local_day_start<Tz: TimeZone>(now: i64, timezone: &Tz) -> Option<i64> {
    let local = DateTime::from_timestamp(now, 0)?.with_timezone(timezone);
    let tomorrow = local.date_naive().checked_add_days(Days::new(1))?;
    resolve_local(timezone, tomorrow.and_hms_opt(0, 0, 0)?)
}

/// The instant `days` calendar days after `now`, keeping the local wall-clock time.
///
/// Swift `calendar.date(byAdding: .day, value: days, to: now)`.
fn local_day_shift<Tz: TimeZone>(now: i64, days: i64, timezone: &Tz) -> Option<i64> {
    let local = DateTime::from_timestamp(now, 0)?.with_timezone(timezone);
    let shifted = local
        .naive_local()
        .checked_add_days(Days::new(u64::try_from(days).ok()?))?;
    resolve_local(timezone, shifted)
}

/// Search back to the offset in use immediately before a spring-forward gap.
const MAX_GAP_SEARCH_MINUTES: i64 = 240;

/// Turn an intended local wall-clock time into an instant.
///
/// Foundation uses the first occurrence of an ambiguous time and shifts nonexistent times
/// forward by the gap duration (02:30 becomes 03:30 in Berlin). [`crate::storage`] resolves
/// its retention window the same way. Both copies must stay in step: hoist this helper into
/// one shared module when the crate gains a clock module.
fn resolve_local<Tz: TimeZone>(timezone: &Tz, naive: NaiveDateTime) -> Option<i64> {
    if let LocalResult::Single(local) | LocalResult::Ambiguous(local, _) =
        timezone.from_local_datetime(&naive)
    {
        return Some(local.timestamp());
    }
    for minutes in 1..=MAX_GAP_SEARCH_MINUTES {
        let candidate = naive.checked_sub_signed(Duration::minutes(minutes))?;
        if let Some(local) = timezone.from_local_datetime(&candidate).earliest() {
            return local.timestamp().checked_add(minutes * 60);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use chrono_tz::{Europe::Berlin, UTC};

    const NOW: i64 = 1_800_000_000;
    const HOUR: i64 = 3_600;
    const DAY: i64 = 24 * HOUR;

    fn window(kind: &str, hours: i32, days: i32) -> VisibilityWindow {
        VisibilityWindow {
            kind: kind.to_string(),
            hours,
            days,
        }
    }

    fn local<Tz: TimeZone>(
        timezone: &Tz,
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
    ) -> i64 {
        timezone
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .earliest()
            .expect("synthetic local time exists")
            .timestamp()
    }

    fn assert_health_traits<T: Copy + Clone + std::fmt::Debug + PartialEq + Eq>() {}

    #[test]
    fn health_is_a_copyable_value_with_the_requested_traits() {
        assert_health_traits::<Health>();
        assert_ne!(Health::Fresh, Health::Stale);
        assert_ne!(Health::Stale, Health::Expired);
        assert_ne!(Health::Expired, Health::Missing);
    }

    #[test]
    fn the_thresholds_match_the_swift_oracle() {
        assert_eq!(REFRESH_INTERVAL_SECONDS, 60);
        assert_eq!(REFRESH_STALE_SECONDS, 300);
        assert_eq!(FAILURE_STALE_THRESHOLD, 2);
        assert_eq!(EXPIRED_AFTER_SECONDS, 86_400);
        assert_eq!(EXPIRED_AFTER_SECONDS, crate::storage::STALE_AFTER_SECONDS);
        assert_eq!(NEXT_MEETING_ONLY_DAYS, 7);
    }

    #[test]
    fn an_account_without_a_fetch_is_missing_whatever_the_failures() {
        for failures in [0, 1, 2, 50] {
            assert_eq!(health(NOW, None, failures), Health::Missing);
        }
    }

    #[test]
    fn a_fresh_fetch_under_both_thresholds_is_fresh() {
        for age in [0, 1, 60, 299] {
            for failures in [0, 1] {
                assert_eq!(
                    health(NOW, Some(NOW - age), failures),
                    Health::Fresh,
                    "age {age} failures {failures}"
                );
            }
        }
    }

    #[test]
    fn five_minutes_of_age_is_the_stale_boundary() {
        assert_eq!(health(NOW, Some(NOW - 299), 0), Health::Fresh);
        assert_eq!(health(NOW, Some(NOW - 300), 0), Health::Stale);
        assert_eq!(health(NOW, Some(NOW - 301), 0), Health::Stale);
    }

    #[test]
    fn two_failures_are_stale_even_when_the_fetch_is_seconds_old() {
        assert_eq!(health(NOW, Some(NOW), 1), Health::Fresh);
        assert_eq!(health(NOW, Some(NOW), 2), Health::Stale);
        assert_eq!(health(NOW, Some(NOW - 120), 2), Health::Stale);
        assert_eq!(health(NOW, Some(NOW), u32::MAX), Health::Stale);
    }

    #[test]
    fn data_older_than_a_day_is_expired_and_a_day_is_only_stale() {
        assert_eq!(health(NOW, Some(NOW - 86_400), 0), Health::Stale);
        assert_eq!(health(NOW, Some(NOW - 86_401), 0), Health::Expired);
        assert_eq!(health(NOW, Some(NOW - 7 * DAY), 0), Health::Expired);
        // Expiry outranks a failure count: old data needs a fetch, not a retry message.
        assert_eq!(health(NOW, Some(NOW - 86_401), 9), Health::Expired);
    }

    #[test]
    fn a_future_fetch_time_is_fresh_rather_than_negative_age() {
        assert_eq!(health(NOW, Some(NOW + 1), 0), Health::Fresh);
        assert_eq!(health(NOW, Some(NOW + 10 * DAY), 0), Health::Fresh);
        assert_eq!(health(NOW, Some(i64::MIN), 0), Health::Expired);
        assert_eq!(health(i64::MAX, Some(0), 0), Health::Expired);
    }

    #[test]
    fn the_classification_covers_every_age_and_failure_count_monotonically() {
        let ages = [
            0,
            1,
            299,
            300,
            301,
            86_399,
            86_400,
            86_401,
            2 * DAY,
            i64::MAX,
        ];
        let failures = [0, 1, 2, 3, u32::MAX];
        for age in ages {
            for count in failures {
                let state = health(NOW, Some(NOW - age), count);
                let expected = if age > EXPIRED_AFTER_SECONDS {
                    Health::Expired
                } else if count >= FAILURE_STALE_THRESHOLD || age >= REFRESH_STALE_SECONDS {
                    Health::Stale
                } else {
                    Health::Fresh
                };
                assert_eq!(state, expected, "age {age} failures {count}");
            }
            // Age never improves the verdict.
            if age >= REFRESH_STALE_SECONDS {
                for count in failures {
                    assert_ne!(
                        health(NOW, Some(NOW - age), count),
                        Health::Fresh,
                        "age {age} failures {count} came back fresh"
                    );
                }
            }
            if age > EXPIRED_AFTER_SECONDS {
                for count in failures {
                    assert_eq!(health(NOW, Some(NOW - age), count), Health::Expired);
                }
            }
        }
        // Failures never improve the verdict.
        for count in [2, 3, u32::MAX] {
            for age in [0, 1, 299] {
                assert_eq!(health(NOW, Some(NOW - age), count), Health::Stale);
            }
        }
    }

    #[test]
    fn the_refresh_timer_fires_one_interval_after_now() {
        assert_eq!(next_refresh_at(NOW), NOW + 60);
        assert_eq!(next_refresh_at(0), 60);
        assert_eq!(next_refresh_at(-60), 0);
        assert_eq!(next_refresh_at(i64::MAX), i64::MAX);
    }

    #[test]
    fn sidebar_fetch_spans_elapsed_and_remaining_hours_on_dst_days() {
        for (month, day, hours) in [(3, 29, 23), (10, 25, 25)] {
            let midnight = local(&Berlin, 2026, month, day, 0, 0);
            for hour in [0, 16, 23] {
                let now = local(&Berlin, 2026, month, day, hour, 15);
                let w = protective_window_in_timezone(
                    now,
                    &window(VISIBILITY_NEXT_HOURS, 1, 1),
                    &Berlin,
                )
                .unwrap();
                assert!(w.start <= midnight);
                assert!(w.end >= midnight + hours * HOUR);
            }
        }
    }

    #[test]
    fn every_kind_keeps_the_lookback_and_the_protection_floor() {
        let now = NOW + 12 * HOUR;
        for kind in [
            VISIBILITY_NEXT_MEETING_ONLY,
            VISIBILITY_NEXT_HOURS,
            VISIBILITY_TODAY,
            VISIBILITY_NEXT_DAYS,
            "synthetic-unknown-kind",
        ] {
            for hours in [0, 1, 4, 12, 99] {
                for days in [0, 1, 3, 7, 9] {
                    let resolved =
                        protective_window_in_timezone(now, &window(kind, hours, days), &UTC)
                            .expect("a representable window");
                    assert_eq!(
                        resolved.start,
                        now.div_euclid(DAY) * DAY,
                        "{kind} {hours}h {days}d start"
                    );
                    assert!(
                        resolved.end >= now + crate::storage::MINIMUM_PROTECTION_HORIZON,
                        "{kind} {hours}h {days}d shrunk the protection floor"
                    );
                    assert!(resolved.end > resolved.start);
                }
            }
        }
    }

    #[test]
    fn today_at_eleven_pm_still_fetches_a_day_ahead() {
        // 2026-06-11 23:00:00 UTC, the Swift fixture.
        let late_evening = 1_781_218_800;
        let resolved =
            protective_window_in_timezone(late_evening, &window(VISIBILITY_TODAY, 4, 1), &UTC)
                .expect("window");
        assert_eq!(resolved.start, late_evening - 23 * HOUR);
        assert_eq!(
            resolved.end,
            late_evening + crate::storage::MINIMUM_PROTECTION_HORIZON
        );
    }

    #[test]
    fn next_hours_never_shrinks_the_window() {
        for hours in [0, 1, 23] {
            let now = 1_781_218_800;
            let resolved =
                protective_window_in_timezone(now, &window(VISIBILITY_NEXT_HOURS, hours, 1), &UTC)
                    .expect("window");
            assert_eq!(
                resolved.end,
                now + crate::storage::MINIMUM_PROTECTION_HORIZON
            );
        }
        let now = 1_781_218_800;
        let long = protective_window_in_timezone(now, &window(VISIBILITY_NEXT_HOURS, 30, 1), &UTC)
            .expect("window");
        assert_eq!(long.end, now + 30 * HOUR);
    }

    #[test]
    fn next_meeting_only_reaches_one_week() {
        let resolved =
            protective_window_in_timezone(NOW, &window(VISIBILITY_NEXT_MEETING_ONLY, 4, 1), &UTC)
                .expect("window");
        assert!(resolved.start <= NOW - crate::storage::LOOKBACK_SECONDS);
        assert_eq!(resolved.end, NOW + NEXT_MEETING_ONLY_DAYS * DAY);
    }

    #[test]
    fn next_days_clamps_to_the_supported_range() {
        let one = protective_window_in_timezone(NOW, &window(VISIBILITY_NEXT_DAYS, 4, 0), &UTC)
            .expect("window");
        assert_eq!(one.end, NOW + DAY, "a zero day count stays one day");
        let seven = protective_window_in_timezone(NOW, &window(VISIBILITY_NEXT_DAYS, 4, 99), &UTC)
            .expect("window");
        assert_eq!(seven.end, NOW + 7 * DAY, "a large day count stops at seven");
        let three = protective_window_in_timezone(NOW, &window(VISIBILITY_NEXT_DAYS, 4, 3), &UTC)
            .expect("window");
        assert_eq!(three.end, NOW + 3 * DAY);
    }

    #[test]
    fn an_unknown_kind_keeps_only_the_protection_floor() {
        let resolved =
            protective_window_in_timezone(NOW, &window("synthetic-unknown-kind", 12, 7), &UTC)
                .expect("window");
        assert_eq!(
            resolved.end,
            NOW + crate::storage::MINIMUM_PROTECTION_HORIZON
        );
    }

    #[test]
    fn today_ends_at_local_midnight_across_the_autumn_fall_back() {
        // Berlin 2026-10-25, a twenty-five hour day. At 00:30 CEST the next midnight is
        // 24.5 hours away, so the floor does not mask the calendar arithmetic.
        let now = local(&Berlin, 2026, 10, 25, 0, 30);
        let resolved = protective_window_in_timezone(now, &window(VISIBILITY_TODAY, 4, 1), &Berlin)
            .expect("window");
        assert_eq!(resolved.end, local(&Berlin, 2026, 10, 26, 0, 0));
        assert_eq!(resolved.end - now, 24 * HOUR + 30 * 60);
    }

    #[test]
    fn today_on_a_twenty_three_hour_day_keeps_the_floor() {
        // Berlin 2026-03-29 is a twenty-three hour day; its midnight is under a day away.
        let now = local(&Berlin, 2026, 3, 29, 0, 30);
        let resolved = protective_window_in_timezone(now, &window(VISIBILITY_TODAY, 4, 1), &Berlin)
            .expect("window");
        assert_eq!(
            resolved.end,
            now + crate::storage::MINIMUM_PROTECTION_HORIZON
        );
    }

    #[test]
    fn next_days_keeps_the_local_wall_clock_across_dst() {
        let normal = local(&Berlin, 2026, 6, 11, 12, 0);
        let spring = local(&Berlin, 2026, 3, 28, 12, 0);
        let autumn = local(&Berlin, 2026, 10, 24, 12, 0);
        // A one-day spring span is only twenty-three hours, so the protection floor hides
        // it. Two days cross the gap above the floor.
        for (now, days, expected_end, expected_span, label) in [
            (
                normal,
                1,
                local(&Berlin, 2026, 6, 12, 12, 0),
                DAY,
                "summer day",
            ),
            (
                spring,
                2,
                local(&Berlin, 2026, 3, 30, 12, 0),
                47 * HOUR,
                "spring forward",
            ),
            (
                autumn,
                1,
                local(&Berlin, 2026, 10, 25, 12, 0),
                25 * HOUR,
                "autumn fall back",
            ),
        ] {
            let resolved =
                protective_window_in_timezone(now, &window(VISIBILITY_NEXT_DAYS, 4, days), &Berlin)
                    .expect("window");
            assert_eq!(resolved.end, expected_end, "{label}: wall clock kept");
            assert_eq!(resolved.end - now, expected_span, "{label}: span");
        }
    }

    #[test]
    fn next_days_stays_on_the_first_of_an_ambiguous_local_time() {
        // Berlin 2026-10-25 02:30 occurs twice. Foundation and the cache take the first.
        let now = local(&Berlin, 2026, 10, 24, 2, 30);
        let resolved =
            protective_window_in_timezone(now, &window(VISIBILITY_NEXT_DAYS, 4, 1), &Berlin)
                .expect("window");
        assert_eq!(resolved.end, now + DAY);
        assert_eq!(resolved.end, local(&Berlin, 2026, 10, 25, 2, 30));
    }

    #[test]
    fn a_missing_local_time_shifts_forward_by_the_gap() {
        // Berlin 2026-03-29 02:30 does not exist. Two days from 2026-03-27 02:30 it lands in
        // the gap and moves to 03:30 CEST, which keeps the intended instant.
        let now = local(&Berlin, 2026, 3, 27, 2, 30);
        let gap = NaiveDate::from_ymd_opt(2026, 3, 29)
            .expect("date")
            .and_hms_opt(2, 30, 0)
            .expect("time");
        assert!(
            matches!(Berlin.from_local_datetime(&gap), LocalResult::None),
            "the fixture must be a real gap"
        );

        let resolved =
            protective_window_in_timezone(now, &window(VISIBILITY_NEXT_DAYS, 4, 2), &Berlin)
                .expect("window");

        assert_eq!(resolved.end, local(&Berlin, 2026, 3, 29, 3, 30));
        assert_eq!(resolved.end - now, 2 * DAY);
    }

    #[test]
    fn an_unrepresentable_instant_reports_no_window() {
        let today = window(VISIBILITY_TODAY, 4, 1);
        assert!(protective_window_in_timezone(i64::MAX, &today, &UTC).is_none());
        assert!(protective_window_in_timezone(i64::MIN, &today, &UTC).is_none());
        assert!(protective_window_in_timezone(0, &window("", 4, 1), &Berlin).is_some());
    }

    #[test]
    fn the_default_preferences_window_is_a_day_of_protection() {
        let preferences = crate::Preferences::default();
        let resolved = protective_window(NOW, &preferences.visibility_window).expect("window");
        assert!(resolved.start <= NOW - crate::storage::LOOKBACK_SECONDS);
        assert_eq!(
            resolved.end,
            NOW + crate::storage::MINIMUM_PROTECTION_HORIZON
        );
    }

    #[test]
    fn the_host_timezone_window_covers_the_same_floor_everywhere() {
        for now in [NOW, 1_781_218_800, 1_767_225_600, 1_735_689_600] {
            for kind in [
                VISIBILITY_TODAY,
                VISIBILITY_NEXT_DAYS,
                VISIBILITY_NEXT_HOURS,
            ] {
                let resolved = protective_window(now, &window(kind, 4, 1)).expect("window");
                assert!(resolved.start <= now - crate::storage::LOOKBACK_SECONDS);
                assert!(resolved.end >= now + crate::storage::MINIMUM_PROTECTION_HORIZON);
            }
        }
    }
}
