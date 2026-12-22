//! The Get Date and Get Time steps: tool steps that read the computer's clock, in its local time.
//! Steps only: an agent is told the date and time with each message already.

use chrono::{DateTime, Datelike, Local, TimeZone, Timelike};
use serde_json::{Value, json};

use crate::completion::ToolSpec;

pub const DATE: &str = "get_date";
pub const TIME: &str = "get_time";

pub fn is(name: &str) -> bool {
    name == DATE || name == TIME
}

/// What the editor and scripts are told the two take: nothing.
pub fn specs() -> Vec<ToolSpec> {
    let none = json!({"type": "object", "properties": {}});
    vec![
        ToolSpec {
            name: DATE.into(),
            description: "Today's date: {date: \"2026-12-14\", weekday: \"Monday\", day, month, year}.".into(),
            schema: none.clone(),
        },
        ToolSpec {
            name: TIME.into(),
            description: "The time now: {time: \"08:45\", hour, minute, second, timezone: \"+02:00\", iso, timestamp}.".into(),
            schema: none,
        },
    ]
}

/// The fields each gives, for the script check: (name, is a number).
pub const DATE_FIELDS: [(&str, bool); 5] = [
    ("date", false),
    ("weekday", false),
    ("day", true),
    ("month", true),
    ("year", true),
];
pub const TIME_FIELDS: [(&str, bool); 7] = [
    ("time", false),
    ("hour", true),
    ("minute", true),
    ("second", true),
    ("timezone", false),
    ("iso", false),
    ("timestamp", true),
];

/// What step `name` gives now.
pub fn run(name: &str) -> Value {
    read(name, &Local::now())
}

fn read<Tz: TimeZone>(name: &str, at: &DateTime<Tz>) -> Value
where
    Tz::Offset: std::fmt::Display,
{
    if name == DATE {
        json!({
            "date": at.format("%Y-%m-%d").to_string(),
            "weekday": at.format("%A").to_string(),
            "day": at.day(),
            "month": at.month(),
            "year": at.year(),
        })
    } else {
        json!({
            "time": at.format("%H:%M").to_string(),
            "hour": at.hour(),
            "minute": at.minute(),
            "second": at.second(),
            "timezone": at.format("%:z").to_string(),
            "iso": at.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            "timestamp": at.timestamp(),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chrono::FixedOffset;

    use super::*;

    #[test]
    fn the_date_and_time_read_in_local_time_with_their_parts() {
        let tz = FixedOffset::east_opt(2 * 3600).unwrap();
        let at = tz.with_ymd_and_hms(2026, 12, 14, 8, 5, 9).unwrap();
        assert_eq!(
            read(DATE, &at),
            json!({"date": "2026-12-14", "weekday": "Monday", "day": 14, "month": 12, "year": 2026})
        );
        let t = read(TIME, &at);
        assert_eq!(t["time"], "08:05");
        assert_eq!(t["timezone"], "+02:00");
        assert_eq!(t["iso"], "2026-12-14T08:05:09+02:00");
        assert_eq!(t["hour"], 8);
        for (field, _) in DATE_FIELDS {
            assert!(read(DATE, &at).get(field).is_some(), "{field}");
        }
        for (field, _) in TIME_FIELDS {
            assert!(t.get(field).is_some(), "{field}");
        }
    }
}
