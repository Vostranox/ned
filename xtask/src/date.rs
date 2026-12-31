// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::time::{SystemTime, UNIX_EPOCH};

/// Today's date as `YYYY-MM-DD` (UTC).
pub fn today() -> String {
    let (year, month, day, ..) = now();
    format!("{year:04}-{month:02}-{day:02}")
}

/// The current time as `YYYYMMDD-HHMMSS` (UTC), sortable and safe in file names.
pub fn timestamp() -> String {
    let (year, month, day, hour, minute, second) = now();
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

fn now() -> (i64, u32, u32, u64, u64, u64) {
    civil(unix_now())
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The UTC date and time of `secs` seconds since 1970: year, month, day, hour, minute, second.
pub fn civil(secs: u64) -> (i64, u32, u32, u64, u64, u64) {
    let (year, month, day) = civil_from_days(i64::try_from(secs / 86_400).unwrap_or(i64::MAX));
    let of_day = secs % 86_400;
    (year, month, day, of_day / 3_600, of_day % 3_600 / 60, of_day % 60)
}

/// The proleptic Gregorian date of a day count since 1970-01-01 (H. Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    // Both values are in range by construction: day in 1..=31, month in 1..=12.
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}
