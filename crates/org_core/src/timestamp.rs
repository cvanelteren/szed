use std::ops::Range;
use std::sync::OnceLock;

use chrono::{Datelike, Days, Duration, Months, NaiveDate, Weekday};
use regex::Regex;

use crate::model::{OrgTimestamp, Repeater, RepeaterKind, TimeUnit, WarningDelay};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampShiftUnit {
    Day,
    Week,
    Month,
    Year,
    Hour,
}

fn timestamp_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"(?P<open>[<\[])(?P<year>[0-9]{4})-(?P<month>[0-9]{2})-(?P<day>[0-9]{2})(?:[ \t]+[A-Za-z]{2,9})?(?:[ \t]+(?P<hour>[0-9]{1,2}):(?P<minute>[0-9]{2})(?:-(?P<end_hour>[0-9]{1,2}):(?P<end_minute>[0-9]{2}))?)?(?:[ \t]+(?P<rep_kind>\+\+|\.\+|\+)(?P<rep_count>[0-9]+)(?P<rep_unit>[hdwmy]))?(?:[ \t]+-(?P<warn_count>[0-9]+)(?P<warn_unit>[hdwmy]))?(?P<close>[>\]])",
        )
        .expect("timestamp regex must compile")
    })
}

fn parse_unit(value: &str) -> Option<TimeUnit> {
    match value {
        "h" => Some(TimeUnit::Hour),
        "d" => Some(TimeUnit::Day),
        "w" => Some(TimeUnit::Week),
        "m" => Some(TimeUnit::Month),
        "y" => Some(TimeUnit::Year),
        _ => None,
    }
}

fn unit_char(unit: TimeUnit) -> char {
    match unit {
        TimeUnit::Hour => 'h',
        TimeUnit::Day => 'd',
        TimeUnit::Week => 'w',
        TimeUnit::Month => 'm',
        TimeUnit::Year => 'y',
    }
}

pub fn weekday_short(date: NaiveDate) -> &'static str {
    match date.weekday() {
        Weekday::Mon => "Mon",
        Weekday::Tue => "Tue",
        Weekday::Wed => "Wed",
        Weekday::Thu => "Thu",
        Weekday::Fri => "Fri",
        Weekday::Sat => "Sat",
        Weekday::Sun => "Sun",
    }
}

pub fn extract_timestamps_in_line(
    line_text: &str,
    line_index: usize,
    line_byte_start: usize,
) -> Vec<OrgTimestamp> {
    let mut results = Vec::new();
    for captures in timestamp_regex().captures_iter(line_text) {
        let Some(full_match) = captures.get(0) else {
            continue;
        };
        let open = captures.name("open").map(|m| m.as_str()).unwrap_or("");
        let close = captures.name("close").map(|m| m.as_str()).unwrap_or("");
        let active = match (open, close) {
            ("<", ">") => true,
            ("[", "]") => false,
            _ => continue,
        };
        let Some(timestamp) = parse_captures(
            &captures,
            active,
            full_match.as_str(),
            (line_byte_start + full_match.start())..(line_byte_start + full_match.end()),
            line_index,
        ) else {
            continue;
        };
        results.push(timestamp);
    }
    results
}

pub fn parse_org_timestamp(input: &str) -> Option<OrgTimestamp> {
    let trimmed = input.trim();
    let captures = timestamp_regex().captures(trimmed)?;
    let full_match = captures.get(0)?;
    if full_match.start() != 0 || full_match.end() != trimmed.len() {
        return None;
    }
    let open = captures.name("open")?.as_str();
    let close = captures.name("close")?.as_str();
    let active = match (open, close) {
        ("<", ">") => true,
        ("[", "]") => false,
        _ => return None,
    };
    parse_captures(&captures, active, trimmed, 0..trimmed.len(), 0)
}

fn parse_captures(
    captures: &regex::Captures<'_>,
    active: bool,
    raw: &str,
    byte_range: Range<usize>,
    line: usize,
) -> Option<OrgTimestamp> {
    let year: i32 = captures.name("year")?.as_str().parse().ok()?;
    let month: u32 = captures.name("month")?.as_str().parse().ok()?;
    let day: u32 = captures.name("day")?.as_str().parse().ok()?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;

    let time = match (captures.name("hour"), captures.name("minute")) {
        (Some(hour_match), Some(minute_match)) => {
            let hour: u8 = hour_match.as_str().parse().ok()?;
            let minute: u8 = minute_match.as_str().parse().ok()?;
            if hour <= 23 && minute <= 59 {
                Some((hour, minute))
            } else {
                None
            }
        }
        _ => None,
    };

    let end_time = match (captures.name("end_hour"), captures.name("end_minute")) {
        (Some(hour_match), Some(minute_match)) => {
            let hour: u8 = hour_match.as_str().parse().ok()?;
            let minute: u8 = minute_match.as_str().parse().ok()?;
            if hour <= 23 && minute <= 59 {
                Some((hour, minute))
            } else {
                None
            }
        }
        _ => None,
    };

    let repeater = match (
        captures.name("rep_kind"),
        captures.name("rep_count"),
        captures.name("rep_unit"),
    ) {
        (Some(kind_match), Some(count_match), Some(unit_match)) => {
            let kind = match kind_match.as_str() {
                "+" => RepeaterKind::Cumulative,
                "++" => RepeaterKind::CatchUp,
                ".+" => RepeaterKind::Restart,
                _ => return None,
            };
            let count: u32 = count_match.as_str().parse().ok()?;
            let unit = parse_unit(unit_match.as_str())?;
            Some(Repeater { kind, count, unit })
        }
        _ => None,
    };

    let warning = match (captures.name("warn_count"), captures.name("warn_unit")) {
        (Some(count_match), Some(unit_match)) => {
            let count: u32 = count_match.as_str().parse().ok()?;
            let unit = parse_unit(unit_match.as_str())?;
            Some(WarningDelay { count, unit })
        }
        _ => None,
    };

    Some(OrgTimestamp {
        active,
        date,
        time,
        end_time,
        repeater,
        warning,
        raw: raw.to_string(),
        byte_range,
        line,
    })
}

pub fn format_org_timestamp(
    date: NaiveDate,
    time: Option<(u8, u8)>,
    end_time: Option<(u8, u8)>,
    repeater: Option<Repeater>,
    warning: Option<WarningDelay>,
    active: bool,
) -> String {
    let (open, close) = if active { ('<', '>') } else { ('[', ']') };
    let mut output = format!(
        "{}{:04}-{:02}-{:02} {}",
        open,
        date.year(),
        date.month(),
        date.day(),
        weekday_short(date)
    );
    if let Some((hour, minute)) = time {
        output.push_str(&format!(" {:02}:{:02}", hour, minute));
        if let Some((end_hour, end_minute)) = end_time {
            output.push_str(&format!("-{:02}:{:02}", end_hour, end_minute));
        }
    }
    if let Some(repeater) = repeater {
        let prefix = match repeater.kind {
            RepeaterKind::Cumulative => "+",
            RepeaterKind::CatchUp => "++",
            RepeaterKind::Restart => ".+",
        };
        output.push_str(&format!(
            " {}{}{}",
            prefix,
            repeater.count,
            unit_char(repeater.unit)
        ));
    }
    if let Some(warning) = warning {
        output.push_str(&format!(" -{}{}", warning.count, unit_char(warning.unit)));
    }
    output.push(close);
    output
}

pub fn shift_timestamp(
    timestamp: &OrgTimestamp,
    delta: i32,
    unit: TimestampShiftUnit,
) -> OrgTimestamp {
    let mut new_date = timestamp.date;
    let mut new_time = timestamp.time;
    let mut new_end_time = timestamp.end_time;

    match unit {
        TimestampShiftUnit::Day => {
            new_date += Duration::days(i64::from(delta));
        }
        TimestampShiftUnit::Week => {
            new_date += Duration::weeks(i64::from(delta));
        }
        TimestampShiftUnit::Month => {
            if delta >= 0 {
                if let Some(shifted) = new_date.checked_add_months(Months::new(delta as u32)) {
                    new_date = shifted;
                }
            } else if let Some(shifted) =
                new_date.checked_sub_months(Months::new(delta.unsigned_abs()))
            {
                new_date = shifted;
            }
        }
        TimestampShiftUnit::Year => {
            let months = delta.unsigned_abs().saturating_mul(12);
            if delta >= 0 {
                if let Some(shifted) = new_date.checked_add_months(Months::new(months)) {
                    new_date = shifted;
                }
            } else if let Some(shifted) = new_date.checked_sub_months(Months::new(months)) {
                new_date = shifted;
            }
        }
        TimestampShiftUnit::Hour => {
            if let Some((hour, minute)) = new_time {
                let total_hours = i32::from(hour) + delta;
                let day_delta = total_hours.div_euclid(24);
                let wrapped_hour = total_hours.rem_euclid(24) as u8;
                new_date += Duration::days(i64::from(day_delta));
                new_time = Some((wrapped_hour, minute));
                if let Some((end_hour, end_minute)) = new_end_time {
                    let wrapped_end = (i32::from(end_hour) + delta).rem_euclid(24) as u8;
                    new_end_time = Some((wrapped_end, end_minute));
                }
            } else {
                new_date += Duration::days(i64::from(delta));
            }
        }
    }

    let raw = format_org_timestamp(
        new_date,
        new_time,
        new_end_time,
        timestamp.repeater,
        timestamp.warning,
        timestamp.active,
    );

    OrgTimestamp {
        active: timestamp.active,
        date: new_date,
        time: new_time,
        end_time: new_end_time,
        repeater: timestamp.repeater,
        warning: timestamp.warning,
        raw,
        byte_range: timestamp.byte_range.clone(),
        line: timestamp.line,
    }
}

pub fn next_repeater_occurrence(
    timestamp: &OrgTimestamp,
    reference_date: NaiveDate,
) -> Option<NaiveDate> {
    let repeater = timestamp.repeater?;
    if repeater.count == 0 {
        return None;
    }

    let step = |date: NaiveDate| -> Option<NaiveDate> {
        match repeater.unit {
            TimeUnit::Hour => date.checked_add_days(Days::new(1)),
            TimeUnit::Day => date.checked_add_days(Days::new(u64::from(repeater.count))),
            TimeUnit::Week => date.checked_add_days(Days::new(u64::from(repeater.count) * 7)),
            TimeUnit::Month => date.checked_add_months(Months::new(repeater.count)),
            TimeUnit::Year => date.checked_add_months(Months::new(repeater.count * 12)),
        }
    };

    match repeater.kind {
        RepeaterKind::Cumulative => step(timestamp.date),
        RepeaterKind::Restart => step(reference_date),
        RepeaterKind::CatchUp => {
            let mut candidate = step(timestamp.date)?;
            while candidate <= reference_date {
                candidate = step(candidate)?;
            }
            Some(candidate)
        }
    }
}

/// Parses natural date shorthand relative to `today`, such as:
/// `today`, `tomorrow`, `yesterday`, `+2d`, `+1w`, `+1m`, `mon`..`sun`, or `YYYY-MM-DD`.
/// Also accepts trailing repeater/warning tokens like `2026-12-31 +1w -2d`.
pub fn parse_natural_date(input: &str, today: NaiveDate, active: bool) -> Option<OrgTimestamp> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(parsed) = parse_org_timestamp(trimmed) {
        return Some(parsed);
    }

    let mut tokens = trimmed.split_whitespace();
    let date_token = tokens.next()?.to_ascii_lowercase();
    let date = match date_token.as_str() {
        "today" | "now" => today,
        "tomorrow" | "tmrw" => today + Duration::days(1),
        "yesterday" => today - Duration::days(1),
        "mon" | "monday" => next_weekday(today, Weekday::Mon),
        "tue" | "tuesday" => next_weekday(today, Weekday::Tue),
        "wed" | "wednesday" => next_weekday(today, Weekday::Wed),
        "thu" | "thursday" => next_weekday(today, Weekday::Thu),
        "fri" | "friday" => next_weekday(today, Weekday::Fri),
        "sat" | "saturday" => next_weekday(today, Weekday::Sat),
        "sun" | "sunday" => next_weekday(today, Weekday::Sun),
        token if token.starts_with('+') || token.starts_with('-') => {
            parse_relative_offset(today, token)?
        }
        token => NaiveDate::parse_from_str(token, "%Y-%m-%d").ok()?,
    };

    let mut time = None;
    let mut repeater = None;
    let mut warning = None;

    for token in tokens {
        if let Some((hour_str, min_str)) = token.split_once(':')
            && let (Ok(hour), Ok(minute)) = (hour_str.parse::<u8>(), min_str.parse::<u8>())
            && hour <= 23
            && minute <= 59
        {
            time = Some((hour, minute));
            continue;
        }
        if let Some(rest) = token.strip_prefix("++") {
            if let Some((count, unit)) = parse_count_unit(rest) {
                repeater = Some(Repeater {
                    kind: RepeaterKind::CatchUp,
                    count,
                    unit,
                });
            }
            continue;
        }
        if let Some(rest) = token.strip_prefix(".+") {
            if let Some((count, unit)) = parse_count_unit(rest) {
                repeater = Some(Repeater {
                    kind: RepeaterKind::Restart,
                    count,
                    unit,
                });
            }
            continue;
        }
        if let Some(rest) = token.strip_prefix('+') {
            if let Some((count, unit)) = parse_count_unit(rest) {
                repeater = Some(Repeater {
                    kind: RepeaterKind::Cumulative,
                    count,
                    unit,
                });
            }
            continue;
        }
        if let Some(rest) = token.strip_prefix('-') {
            if let Some((count, unit)) = parse_count_unit(rest) {
                warning = Some(WarningDelay { count, unit });
            }
        }
    }

    let raw = format_org_timestamp(date, time, None, repeater, warning, active);
    Some(OrgTimestamp {
        active,
        date,
        time,
        end_time: None,
        repeater,
        warning,
        raw,
        byte_range: 0..0,
        line: 0,
    })
}

fn next_weekday(today: NaiveDate, target: Weekday) -> NaiveDate {
    let current_num = today.weekday().num_days_from_monday() as i64;
    let target_num = target.num_days_from_monday() as i64;
    let mut delta = (target_num - current_num).rem_euclid(7);
    if delta == 0 {
        delta = 7;
    }
    today + Duration::days(delta)
}

fn parse_relative_offset(today: NaiveDate, token: &str) -> Option<NaiveDate> {
    let sign = if token.starts_with('-') { -1i64 } else { 1i64 };
    let rest = &token[1..];
    let (count, unit) = parse_count_unit(rest)?;
    let count_i64 = i64::from(count) * sign;
    match unit {
        TimeUnit::Hour | TimeUnit::Day => Some(today + Duration::days(count_i64)),
        TimeUnit::Week => Some(today + Duration::weeks(count_i64)),
        TimeUnit::Month => {
            if sign >= 0 {
                today.checked_add_months(Months::new(count))
            } else {
                today.checked_sub_months(Months::new(count))
            }
        }
        TimeUnit::Year => {
            if sign >= 0 {
                today.checked_add_months(Months::new(count * 12))
            } else {
                today.checked_sub_months(Months::new(count * 12))
            }
        }
    }
}

fn parse_count_unit(input: &str) -> Option<(u32, TimeUnit)> {
    if input.len() < 2 {
        return None;
    }
    let (digits, unit_str) = input.split_at(input.len() - 1);
    let count: u32 = digits.parse().ok()?;
    let unit = parse_unit(unit_str)?;
    Some((count, unit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_shifts_org_timestamps() {
        let parsed = parse_org_timestamp("<2026-12-24 Thu 14:30 +1w -2d>").expect("valid ts");
        assert!(parsed.active);
        assert_eq!(parsed.date, NaiveDate::from_ymd_opt(2026, 12, 24).unwrap());
        assert_eq!(parsed.time, Some((14, 30)));
        assert_eq!(
            parsed.repeater,
            Some(Repeater {
                kind: RepeaterKind::Cumulative,
                count: 1,
                unit: TimeUnit::Week,
            })
        );
        assert_eq!(
            parsed.warning,
            Some(WarningDelay {
                count: 2,
                unit: TimeUnit::Day,
            })
        );

        let shifted = shift_timestamp(&parsed, 1, TimestampShiftUnit::Day);
        assert_eq!(shifted.raw, "<2026-12-25 Fri 14:30 +1w -2d>");
    }

    #[test]
    fn parses_natural_dates() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        let plus_two = parse_natural_date("+2d 09:00 +1w", today, true).expect("natural date");
        assert_eq!(plus_two.raw, "<2026-12-26 Sat 09:00 +1w>");

        let monday = parse_natural_date("mon", today, true).expect("monday");
        assert_eq!(monday.date, NaiveDate::from_ymd_opt(2026, 12, 28).unwrap());
    }
}
