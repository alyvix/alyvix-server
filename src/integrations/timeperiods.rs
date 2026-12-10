// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Evaluation of a timeperiod (Icinga Director format) with the `timeperiod` library.

use std::collections::HashMap;

use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta};
use serde::Deserialize;
use serde_json::Value;
use sha1::{Digest, Sha1};
use timeperiod::{TimePeriod, TimePeriodError, TimeRange, parse_time_period};

use crate::pyjson::{DumpStyle, dumps};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeperiodVerdict {
    Inside,
    Outside,
}

#[derive(Debug, thiserror::Error)]
pub enum TimeperiodError {
    #[error("invalid timeperiod ranges, expected an object of strings: {0}")]
    InvalidRanges(#[from] serde_json::Error),
    #[error("invalid timeperiod: {0}")]
    Evaluation(#[from] TimePeriodError),
    #[error("the date {0} is out of the supported range")]
    DateOutOfRange(NaiveDate),
}

/// SHA-1 of the compact, key-sorted, ASCII-only JSON of a timeperiod, as stored in `timeperiods.hash`.
pub fn timeperiod_hash(timeperiod: &Value) -> String {
    let text = dumps(timeperiod, DumpStyle::COMPACT);
    let digest = Sha1::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Whether the current local time is inside the timeperiod.
///
/// Only today's ranges are computed: this is a few microseconds of CPU work, so it is safe to call
/// from async code without `spawn_blocking`.
pub fn evaluate_now(
    display_name: &str,
    object_name: &str,
    ranges: &Value,
) -> Result<TimeperiodVerdict, TimeperiodError> {
    evaluate_at(display_name, object_name, ranges, Local::now().naive_local())
}

/// Whether the local wall-clock time `now` is inside the timeperiod.
///
/// The ranges are wall-clock times (`08:00-18:00` means 8 to 18 on the local clock, DST included).
/// The local day and `now` are therefore mapped to the same instants in UTC and the library is
/// asked to evaluate them in UTC, where no time shift can happen.
fn evaluate_at(
    display_name: &str,
    object_name: &str,
    ranges: &Value,
    now: NaiveDateTime,
) -> Result<TimeperiodVerdict, TimeperiodError> {
    let period = TimePeriod {
        display_name: display_name.to_owned(),
        object_name: object_name.to_owned(),
        ranges: HashMap::<String, String>::deserialize(ranges)?,
    };
    let today = now.date();
    let day_start = today.and_time(NaiveTime::MIN).and_utc();
    let day_end = day_start
        .checked_add_signed(TimeDelta::days(1))
        .ok_or(TimeperiodError::DateOutOfRange(today))?;
    let day = TimeRange {
        from: day_start.timestamp_millis(),
        to: day_end.timestamp_millis(),
    };
    let now_ms = now.and_utc().timestamp_millis();
    let inside = parse_time_period(&period, &day, chrono_tz::UTC)?
        .ranges
        .iter()
        .any(|range| range.from <= now_ms && now_ms < range.to);
    Ok(if inside {
        TimeperiodVerdict::Inside
    } else {
        TimeperiodVerdict::Outside
    })
}

#[cfg(test)]
mod tests {
    use chrono::Datelike;
    use serde_json::json;

    use super::*;

    /// 2026-11-03 is a Tuesday.
    fn tuesday_at(hour: u32, minute: u32, second: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 3)
            .and_then(|date| date.and_hms_opt(hour, minute, second))
            .expect("valid test date")
    }

    fn evaluate(ranges: &Value, now: NaiveDateTime) -> Result<TimeperiodVerdict, TimeperiodError> {
        evaluate_at("Work hours", "workhours", ranges, now)
    }

    #[test]
    fn hash_matches_python() {
        // hashlib.sha1(json.dumps(body, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
        let body = json!({
            "object_name": "workhours",
            "display_name": "Work hours",
            "ranges": {"monday": "08:00-18:00", "tuesday": "08:00-18:00"}
        });
        let text = dumps(&body, DumpStyle::COMPACT);
        assert_eq!(
            text,
            r#"{"display_name":"Work hours","object_name":"workhours","ranges":{"monday":"08:00-18:00","tuesday":"08:00-18:00"}}"#
        );
        assert_eq!(
            timeperiod_hash(&body),
            "c502de5658bddaa617c6ae8a3772020fc9a657c9"
        );
    }

    #[test]
    fn weekday_ranges() {
        let ranges = json!({"tuesday": "08:00 - 12:00, 13:00 - 18:00", "wednesday": "00:00 - 24:00"});
        let cases = [
            (tuesday_at(7, 59, 59), TimeperiodVerdict::Outside),
            (tuesday_at(8, 0, 0), TimeperiodVerdict::Inside),
            (tuesday_at(11, 59, 59), TimeperiodVerdict::Inside),
            (tuesday_at(12, 30, 0), TimeperiodVerdict::Outside),
            (tuesday_at(17, 59, 59), TimeperiodVerdict::Inside),
            (tuesday_at(18, 0, 0), TimeperiodVerdict::Outside),
        ];
        for (now, expected) in cases {
            assert_eq!(evaluate(&ranges, now).unwrap(), expected, "at {now}");
        }
    }

    #[test]
    fn day_without_ranges_is_outside() {
        let ranges = json!({"monday": "00:00 - 24:00"});
        assert_eq!(evaluate(&ranges, tuesday_at(10, 0, 0)).unwrap(), TimeperiodVerdict::Outside);
        assert_eq!(evaluate(&json!({}), tuesday_at(10, 0, 0)).unwrap(), TimeperiodVerdict::Outside);
    }

    #[test]
    fn whole_day_includes_the_last_second() {
        let ranges = json!({"tuesday": "00:00 - 24:00"});
        assert_eq!(evaluate(&ranges, tuesday_at(0, 0, 0)).unwrap(), TimeperiodVerdict::Inside);
        assert_eq!(evaluate(&ranges, tuesday_at(23, 59, 59)).unwrap(), TimeperiodVerdict::Inside);
    }

    #[test]
    fn end_of_day_ranges_up_to_the_last_millisecond() {
        let last_millisecond = |date: NaiveDate| date.and_hms_milli_opt(23, 59, 59, 999).expect("valid time");
        let whole_week = json!({
            "monday": "00:00 - 24:00", "tuesday": "00:00 - 24:00", "wednesday": "00:00 - 24:00",
            "thursday": "00:00 - 24:00", "friday": "00:00 - 24:00", "saturday": "00:00 - 24:00",
            "sunday": "00:00 - 24:00"
        });
        // Every day of a year, DST change days included (2026-03-29 and 2026-10-25 in Europe).
        let mut date = NaiveDate::from_ymd_opt(2026, 1, 1).expect("valid date");
        while date.year() == 2026 {
            for now in [date.and_time(NaiveTime::MIN), last_millisecond(date)] {
                assert_eq!(evaluate(&whole_week, now).unwrap(), TimeperiodVerdict::Inside, "at {now}");
            }
            date = date.succ_opt().expect("valid date");
        }

        let evening = json!({"tuesday": "22:00 - 24:00"});
        let tuesday = tuesday_at(0, 0, 0).date();
        assert_eq!(evaluate(&evening, tuesday_at(21, 59, 59)).unwrap(), TimeperiodVerdict::Outside);
        assert_eq!(evaluate(&evening, tuesday_at(22, 0, 0)).unwrap(), TimeperiodVerdict::Inside);
        assert_eq!(evaluate(&evening, last_millisecond(tuesday)).unwrap(), TimeperiodVerdict::Inside);
        let wednesday_midnight = tuesday.succ_opt().expect("valid date").and_time(NaiveTime::MIN);
        assert_eq!(evaluate(&evening, wednesday_midnight).unwrap(), TimeperiodVerdict::Outside);
    }

    #[test]
    fn ranges_follow_the_clock_of_the_machine() {
        use chrono::{FixedOffset, TimeZone, Utc};

        let ranges = json!({"tuesday": "08:00 - 18:00"});
        // 06:30 UTC is 08:30 on a machine at +02:00 and 05:30 on a machine at -01:00.
        let instant = Utc
            .with_ymd_and_hms(2026, 11, 3, 6, 30, 0)
            .single()
            .expect("valid instant");
        let clock_at = |offset_hours: i32| {
            let offset = FixedOffset::east_opt(offset_hours * 3600).expect("valid offset");
            instant.with_timezone(&offset).naive_local()
        };
        assert_eq!(evaluate(&ranges, clock_at(2)).unwrap(), TimeperiodVerdict::Inside);
        assert_eq!(evaluate(&ranges, clock_at(0)).unwrap(), TimeperiodVerdict::Outside);
        assert_eq!(evaluate(&ranges, clock_at(-1)).unwrap(), TimeperiodVerdict::Outside);
    }

    #[test]
    fn calendar_date_wins_over_weekday() {
        let ranges = json!({"tuesday": "08:00 - 18:00", "2026-11-03": "14:00 - 15:00"});
        assert_eq!(evaluate(&ranges, tuesday_at(10, 0, 0)).unwrap(), TimeperiodVerdict::Outside);
        assert_eq!(evaluate(&ranges, tuesday_at(14, 30, 0)).unwrap(), TimeperiodVerdict::Inside);
    }

    #[test]
    fn invalid_ranges_are_errors() {
        let now = tuesday_at(10, 0, 0);
        assert!(matches!(
            evaluate(&json!({"tuesday": 8}), now),
            Err(TimeperiodError::InvalidRanges(_))
        ));
        assert!(matches!(
            evaluate(&json!(["tuesday"]), now),
            Err(TimeperiodError::InvalidRanges(_))
        ));
        assert!(matches!(
            evaluate(&json!({"martedi": "08:00 - 18:00"}), now),
            Err(TimeperiodError::Evaluation(_))
        ));
        assert!(matches!(
            evaluate(&json!({"tuesday": "18:00 - 08:00"}), now),
            Err(TimeperiodError::Evaluation(_))
        ));
    }
}
