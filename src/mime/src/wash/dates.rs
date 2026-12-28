// Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

// nnus is free software: you can redistribute it and/or modify it
// under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// nnus is distributed in the hope that it will be useful, but
// WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
// General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with nnus.  If not, see <https://www.gnu.org/licenses/>.

//! Date header formatting helpers for article washing.

use std::time::{SystemTime, UNIX_EPOCH};

use super::DateFormatMode;

const WEEKDAYS: [&str; 7] =
    ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep",
    "Oct", "Nov", "Dec",
];
const MONTHS_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

#[derive(Debug, Clone, Copy)]
struct CivilDateTime {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    weekday: usize,
}

fn epoch_to_civil(epoch: i64, offset_secs: i32) -> CivilDateTime {
    let shifted = epoch.saturating_add(i64::from(offset_secs));
    let days = shifted.div_euclid(86_400);
    let secs_of_day = shifted.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    // 1970-01-01 was Thursday (index 4).
    let weekday = (days + 4).rem_euclid(7) as usize;
    let (year, month, day) = civil_from_days(days);
    CivilDateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        weekday,
    }
}

/// Civil-from-days conversion (days since 1970-01-01).
pub(super) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe =
        (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

pub(super) fn format_tz_offset(offset_secs: i32) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = i64::from(offset_secs).abs();
    let hours = abs / 3_600;
    let mins = (abs % 3_600) / 60;
    format!("{sign}{hours:02}{mins:02}")
}

pub(super) fn ordinal_day(day: u32) -> String {
    let suffix = match day % 100 {
        11..=13 => "th",
        _ => match day % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    };
    format!("{day}{suffix}")
}

/// Format a Unix epoch timestamp according to Gnus `W T *` formats.
#[must_use]
pub fn format_date_epoch(
    epoch: i64,
    mode: DateFormatMode,
    tz_offset_secs: i32,
    now_epoch: Option<i64>,
) -> String {
    match mode {
        DateFormatMode::Default | DateFormatMode::Original => {
            let dt = epoch_to_civil(epoch, 0);
            format!(
                "{}, {:02} {} {:04} {:02}:{:02}:{:02} +0000",
                WEEKDAYS[dt.weekday],
                dt.day,
                MONTHS_SHORT[(dt.month as usize).saturating_sub(1)],
                dt.year,
                dt.hour,
                dt.minute,
                dt.second
            )
        }
        DateFormatMode::Ut => {
            let dt = epoch_to_civil(epoch, 0);
            format!(
                "{}, {:02} {} {:04} {:02}:{:02}:{:02} UT",
                WEEKDAYS[dt.weekday],
                dt.day,
                MONTHS_SHORT[(dt.month as usize).saturating_sub(1)],
                dt.year,
                dt.hour,
                dt.minute,
                dt.second
            )
        }
        DateFormatMode::Local => {
            let dt = epoch_to_civil(epoch, tz_offset_secs);
            let tz = format_tz_offset(tz_offset_secs);
            format!(
                "{}, {:02} {} {:04} {:02}:{:02}:{:02} {tz}",
                WEEKDAYS[dt.weekday],
                dt.day,
                MONTHS_SHORT[(dt.month as usize).saturating_sub(1)],
                dt.year,
                dt.hour,
                dt.minute,
                dt.second
            )
        }
        DateFormatMode::Iso8601 => {
            let dt = epoch_to_civil(epoch, tz_offset_secs);
            let tz = format_tz_offset(tz_offset_secs);
            format!(
                "{:04}{:02}{:02}T{:02}{:02}{:02}{tz}",
                dt.year,
                dt.month,
                dt.day,
                dt.hour,
                dt.minute,
                dt.second
            )
        }
        DateFormatMode::English => {
            let dt = epoch_to_civil(epoch, tz_offset_secs);
            format!(
                "the {} of {} {:04} at {:02}:{:02}",
                ordinal_day(dt.day),
                MONTHS_FULL[(dt.month as usize).saturating_sub(1)],
                dt.year,
                dt.hour,
                dt.minute
            )
        }
        DateFormatMode::Lapsed => {
            let now = now_epoch.unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64)
            });
            format_lapsed(now.saturating_sub(epoch))
        }
    }
}

pub(super) fn format_lapsed(delta_secs: i64) -> String {
    let future = delta_secs < 0;
    let mut rem = delta_secs.unsigned_abs();
    let units: [(&str, &str, u64); 6] = [
        ("year", "years", 31_557_600),
        ("week", "weeks", 604_800),
        ("day", "days", 86_400),
        ("hour", "hours", 3_600),
        ("minute", "minutes", 60),
        ("second", "seconds", 1),
    ];
    let mut parts = Vec::new();
    for (sg, pl, secs) in units {
        let n = rem / secs;
        if n > 0 {
            rem %= secs;
            parts.push(format!(
                "{n} {}",
                if n == 1 { sg } else { pl }
            ));
        }
    }
    if parts.is_empty() {
        parts.push("0 seconds".to_owned());
    }
    let joined = parts.join(", ");
    if future {
        format!("in {joined}")
    } else {
        format!("{joined} ago")
    }
}

// -------------------------------------------------------------------
// Header washing helpers
// -------------------------------------------------------------------
