// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! An unset `TZ` selects the system zone. An empty or unusable `TZ` selects UTC.
//! Try a nonempty `TZ` as a zone file before parsing it as a POSIX rule.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

static LOCAL: OnceLock<Zone> = OnceLock::new();

pub fn local() -> Option<&'static Zone> {
    LOCAL.get()
}

/// The first call may read a zone file. Keep it off the core and UI threads.
pub fn load_local() -> &'static Zone {
    LOCAL.get_or_init(|| {
        let tz = std::env::var("TZ").ok();
        #[cfg(windows)]
        if tz.is_none() {
            return windows_zone::system().unwrap_or_default();
        }
        let source = source(tz.as_deref());
        let data = source.file().and_then(|path| std::fs::read(path).ok());
        source.zone(data.as_deref())
    })
}

/// Windows biases are minutes west of UTC. Changes use POSIX `Mm.w.d/time` in local time,
/// with week 5 meaning last and weekday 0 meaning Sunday.
#[cfg(any(windows, test))]
fn windows_rule(
    bias: i32,
    std_bias: i32,
    dst_bias: i32,
    to_std: Option<(i64, i64, i64, i64)>,
    to_dst: Option<(i64, i64, i64, i64)>,
) -> Zone {
    let std = -(bias + std_bias) * 60;
    let change = |(m, w, d, time): (i64, i64, i64, i64)| Change {
        date: Date::Month(m, w, d),
        time,
    };
    let dst = match (to_std, to_dst) {
        (Some(end), Some(start)) => Some((-(bias + dst_bias) * 60, change(start), change(end))),
        _ => None,
    };
    Zone {
        rule: Some(Rule { std, dst }),
        ..Zone::default()
    }
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "the system's time zone has no safe wrapper; the call is confined here"
)]
mod windows_zone {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

    use super::{Zone, windows_rule};

    pub(super) fn system() -> Option<Zone> {
        // SAFETY: all-zero is a valid TIME_ZONE_INFORMATION to fill.
        let mut info: TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid output.
        if unsafe { GetTimeZoneInformation(&raw mut info) } == u32::MAX {
            return None;
        }
        // A zero month: no daylight saving time. A year: a change on that date only, which no rule by
        // weekday gives; the zone then keeps its standard time.
        let change = |d: &SYSTEMTIME| {
            (d.wMonth != 0 && d.wYear == 0).then(|| {
                (
                    i64::from(d.wMonth),
                    i64::from(d.wDay),
                    i64::from(d.wDayOfWeek),
                    i64::from(d.wHour) * 3600 + i64::from(d.wMinute) * 60 + i64::from(d.wSecond),
                )
            })
        };
        Some(windows_rule(
            info.Bias,
            info.StandardBias,
            info.DaylightBias,
            change(&info.StandardDate),
            change(&info.DaylightDate),
        ))
    }
}

/// Use UTC for dates written before the local zone loads.
pub static UTC: Zone = Zone {
    transitions: Vec::new(),
    types: Vec::new(),
    rule: None,
};

/// Returns `None` before the epoch or on overflow.
/// The first call may read the zone ([`load_local`]), so it belongs off the core and UI threads.
pub fn local_time_of_day(at: SystemTime) -> Option<(u8, u8, u8)> {
    let secs = i64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
    let local = secs
        .checked_add(i64::from(load_local().offset_at(secs)))?
        .rem_euclid(DAY);
    Some((
        u8::try_from(local / 3600).ok()?,
        u8::try_from(local / 60 % 60).ok()?,
        u8::try_from(local % 60).ok()?,
    ))
}

/// The Windows time zone for a listing, including historical daylight-saving rules.
pub struct WindowsTimeZone {
    #[cfg(windows)]
    zone: windows_sys::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION,
    /// Files in a listing often share a modification minute. The offset is constant within it.
    #[cfg(windows)]
    offsets: std::sync::Mutex<std::collections::HashMap<i64, i64>>,
}

impl std::fmt::Debug for WindowsTimeZone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsTimeZone").finish_non_exhaustive()
    }
}

impl WindowsTimeZone {
    pub fn local() -> Option<Self> {
        #[cfg(windows)]
        return windows_time::zone();
        #[cfg(not(windows))]
        None
    }

    pub fn local_seconds(&self, secs: i64) -> Option<i64> {
        #[cfg(windows)]
        {
            let minute = secs.div_euclid(60);
            let mut offsets = self
                .offsets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(&offset) = offsets.get(&minute) {
                return secs.checked_add(offset);
            }
            let local = windows_time::local_seconds(self, secs)?;
            offsets.insert(minute, local - secs);
            Some(local)
        }
        #[cfg(not(windows))]
        {
            let _ = secs;
            None
        }
    }
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "Windows historical time-zone conversion has no standard library wrapper"
)]
mod windows_time {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        DYNAMIC_TIME_ZONE_INFORMATION, FileTimeToSystemTime, GetDynamicTimeZoneInformation,
        SystemTimeToTzSpecificLocalTimeEx,
    };

    use super::{DAY, WindowsTimeZone, days_from_civil};

    pub(super) fn zone() -> Option<WindowsTimeZone> {
        // SAFETY: all-zero is a valid DYNAMIC_TIME_ZONE_INFORMATION to fill.
        let mut zone: DYNAMIC_TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `zone` is a valid output.
        if unsafe { GetDynamicTimeZoneInformation(&raw mut zone) } == u32::MAX {
            return None;
        }
        Some(WindowsTimeZone {
            zone,
            offsets: Default::default(),
        })
    }

    pub(super) fn local_seconds(zone: &WindowsTimeZone, secs: i64) -> Option<i64> {
        // A FILETIME starts in 1601 and counts intervals of 100 nanoseconds.
        let ticks = u64::try_from(secs.checked_add(11_644_473_600)?.checked_mul(10_000_000)?).ok()?;
        let file = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        // SAFETY: all-zero is a valid SYSTEMTIME to fill.
        let (mut utc, mut local): (SYSTEMTIME, SYSTEMTIME) = unsafe { std::mem::zeroed() };
        // SAFETY: `file` is a valid FILETIME and `utc` a valid output.
        if unsafe { FileTimeToSystemTime(&raw const file, &raw mut utc) } == 0 {
            return None;
        }
        // SAFETY: the zone and UTC time were initialized by Windows and `local` is a valid output.
        if unsafe { SystemTimeToTzSpecificLocalTimeEx(&raw const zone.zone, &raw const utc, &raw mut local) }
            == 0
        {
            return None;
        }
        let days = days_from_civil(local.wYear.into(), local.wMonth.into(), local.wDay.into());
        Some(
            days * DAY
                + i64::from(local.wHour) * 3600
                + i64::from(local.wMinute) * 60
                + i64::from(local.wSecond),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZoneSource {
    file: Option<PathBuf>,
    /// The value of `TZ` without a leading `:`, tried as a POSIX rule if the file cannot be read or parsed.
    rule: Option<String>,
}

impl ZoneSource {
    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    pub fn zone(&self, data: Option<&[u8]>) -> Zone {
        data.and_then(Zone::tzif)
            .or_else(|| self.rule.as_deref().and_then(Zone::posix))
            .unwrap_or_default()
    }
}

pub fn source(tz: Option<&str>) -> ZoneSource {
    match tz {
        None => ZoneSource {
            file: Some(PathBuf::from("/etc/localtime")),
            rule: None,
        },
        Some("") => ZoneSource {
            file: None,
            rule: None,
        },
        Some(tz) => {
            let name = tz.strip_prefix(':').unwrap_or(tz);
            let file = if name.starts_with('/') {
                PathBuf::from(name)
            } else {
                Path::new("/usr/share/zoneinfo").join(name)
            };
            ZoneSource {
                file: Some(file),
                rule: Some(name.to_owned()),
            }
        }
    }
}

/// Whole seconds since the Unix epoch, rounded down even before the epoch.
pub fn unix_seconds(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(before) => {
            let d = before.duration();
            -i64::try_from(d.as_secs()).unwrap_or(i64::MAX) - i64::from(d.subsec_nanos() != 0)
        }
    }
}

/// `t` in `zone` as a 19-character timestamp with a space-padded day, for example `Wed Oct 14 09:46:16`.
pub fn current_time_string(zone: &Zone, t: SystemTime) -> String {
    let secs = unix_seconds(t);
    let local = secs.saturating_add(i64::from(zone.offset_at(secs)));
    let (days, time) = (local.div_euclid(DAY), local.rem_euclid(DAY));
    let (_, month, day) = civil_from_days(days);
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let weekday = WEEKDAYS[usize::try_from(weekday(days)).unwrap_or(0)];
    let month = MONTHS[usize::try_from(month - 1).unwrap_or(0)];
    format!(
        "{weekday} {month} {day:>2} {:02}:{:02}:{:02}",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

/// `t` in `zone` as a date and 12-hour time (`%F %r` in the C locale).
pub fn date_time_string(zone: &Zone, t: SystemTime) -> String {
    let secs = unix_seconds(t);
    let local = secs.saturating_add(i64::from(zone.offset_at(secs)));
    let (days, time) = (local.div_euclid(DAY), local.rem_euclid(DAY));
    let (year, month, day) = civil_from_days(days);
    let hour = time / 3600;
    let half = if hour < 12 { "AM" } else { "PM" };
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} {half}",
        (hour + 11) % 12 + 1,
        time / 60 % 60,
        time % 60
    )
}

const DAY: i64 = 86_400;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Zone {
    /// `(UTC time, type)`, sorted.
    transitions: Vec<(i64, usize)>,
    /// The UTC offsets of the local time types, in seconds east.
    types: Vec<i32>,
    /// The rule after the last transition.
    rule: Option<Rule>,
}

impl Zone {
    pub fn posix(tz: &str) -> Option<Zone> {
        Some(Zone {
            rule: Some(Rule::parse(tz)?),
            ..Zone::default()
        })
    }

    pub fn tzif(data: &[u8]) -> Option<Zone> {
        tzif::parse(data)
    }

    /// The UTC offset, in seconds east, at UTC time `t` (seconds since the epoch).
    pub fn offset_at(&self, t: i64) -> i32 {
        let after = self.transitions.partition_point(|(at, _)| *at <= t);
        match (after, &self.rule) {
            (n, Some(rule)) if n == self.transitions.len() => rule.offset_at(t),
            (0, _) => self.types.first().copied().unwrap_or(0),
            (n, _) => self.types.get(self.transitions[n - 1].1).copied().unwrap_or(0),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    /// Seconds east of UTC. POSIX writes the offset with the opposite sign.
    std: i32,
    dst: Option<(i32, Change, Change)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Change {
    date: Date,
    /// Seconds after local midnight (may be negative or past a day, RFC 8536 §3.3.1).
    time: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Date {
    /// `Jn`: day 1–365, February 29 never counted.
    Julian(i64),
    /// `n`: day 0–365, February 29 counted.
    Zero(i64),
    /// `Mm.w.d`: weekday `d` (0 Sunday) of week `w` (5: the last) of month `m`.
    Month(i64, i64, i64),
}

impl Rule {
    fn parse(tz: &str) -> Option<Rule> {
        let mut s = Scanner(tz);
        s.name()?;
        let std = s.offset()?.checked_neg()?;
        if s.done() {
            return Some(Rule { std, dst: None });
        }
        s.name()?;
        let dst_offset = if s.peek_is(|c| c == ',' || c == ';') || s.done() {
            std.checked_add(3600)?
        } else {
            s.offset()?.checked_neg()?
        };
        let (start, end) = if s.eat(',') {
            let start = s.change()?;
            s.eat(',').then_some(())?;
            (start, s.change()?)
        } else {
            // POSIX leaves the dates to the implementation: glibc's are the US rule.
            (
                Change {
                    date: Date::Month(3, 2, 0),
                    time: 7200,
                },
                Change {
                    date: Date::Month(11, 1, 0),
                    time: 7200,
                },
            )
        };
        if !s.done() {
            return None;
        }
        Some(Rule {
            std,
            dst: Some((dst_offset, start, end)),
        })
    }

    fn offset_at(&self, t: i64) -> i32 {
        let Some((dst, start, end)) = self.dst else {
            return self.std;
        };
        let (year, _, _) = civil_from_days(t.saturating_add(i64::from(self.std)).div_euclid(DAY));
        let begins = start.utc(year, self.std);
        let ends = end.utc(year, dst);
        let in_dst = if begins < ends {
            begins <= t && t < ends
        } else {
            t < ends || begins <= t
        };
        if in_dst { dst } else { self.std }
    }
}

impl Change {
    /// Interpret the local transition time using the offset in effect just before the change.
    fn utc(self, year: i64, offset: i32) -> i64 {
        self.date
            .day(year)
            .saturating_mul(DAY)
            .saturating_add(self.time)
            .saturating_sub(i64::from(offset))
    }
}

impl Date {
    fn day(self, year: i64) -> i64 {
        let jan1 = days_from_civil(year, 1, 1);
        match self {
            Date::Julian(n) => {
                let leap_shift = i64::from(is_leap(year) && n >= 60);
                jan1 + n - 1 + leap_shift
            }
            Date::Zero(n) => jan1 + n,
            Date::Month(m, w, d) => {
                let first = days_from_civil(year, m, 1);
                let mut day = first + (d - weekday(first)).rem_euclid(7) + 7 * (w - 1);
                let next_month = if m == 12 {
                    days_from_civil(year + 1, 1, 1)
                } else {
                    days_from_civil(year, m + 1, 1)
                };
                while day >= next_month {
                    day -= 7;
                }
                day
            }
        }
    }
}

struct Scanner<'a>(&'a str);

impl Scanner<'_> {
    fn done(&self) -> bool {
        self.0.is_empty()
    }

    fn peek_is(&self, f: impl Fn(char) -> bool) -> bool {
        self.0.chars().next().is_some_and(f)
    }

    fn eat(&mut self, c: char) -> bool {
        match self.0.strip_prefix(c) {
            Some(rest) => {
                self.0 = rest;
                true
            }
            None => false,
        }
    }

    fn name(&mut self) -> Option<()> {
        if self.eat('<') {
            let end = self.0.find('>')?;
            self.0 = &self.0[end + 1..];
            return Some(());
        }
        let len = self
            .0
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(self.0.len());
        (len >= 3).then(|| self.0 = &self.0[len..])
    }

    fn number(&mut self) -> Option<i64> {
        let len = self.0.find(|c: char| !c.is_ascii_digit()).unwrap_or(self.0.len());
        let n = self.0[..len].parse().ok()?;
        self.0 = &self.0[len..];
        Some(n)
    }

    /// `[+-]hh[:mm[:ss]]` in seconds, as written (west positive for offsets).
    fn offset(&mut self) -> Option<i32> {
        let sign = if self.eat('-') {
            -1
        } else {
            self.eat('+');
            1
        };
        let mut secs = self.number()?.checked_mul(3600)?;
        if self.eat(':') {
            secs = secs.checked_add(self.number()?.checked_mul(60)?)?;
            if self.eat(':') {
                secs = secs.checked_add(self.number()?)?;
            }
        }
        i32::try_from(sign * secs).ok()
    }

    fn change(&mut self) -> Option<Change> {
        let date = if self.eat('J') {
            Date::Julian(self.number().filter(|n| (1..=365).contains(n))?)
        } else if self.eat('M') {
            let m = self.number().filter(|m| (1..=12).contains(m))?;
            self.eat('.').then_some(())?;
            let w = self.number().filter(|w| (1..=5).contains(w))?;
            self.eat('.').then_some(())?;
            Date::Month(m, w, self.number().filter(|d| (0..=6).contains(d))?)
        } else {
            Date::Zero(self.number().filter(|n| (0..=365).contains(n))?)
        };
        let time = if self.eat('/') {
            i64::from(self.offset()?)
        } else {
            7200
        };
        Some(Change { date, time })
    }
}

mod tzif {
    use super::{Rule, Zone};

    const HEADER_LEN: usize = 44;

    fn u32_at(data: &[u8], at: usize) -> Option<usize> {
        let bytes: [u8; 4] = data.get(at..at + 4)?.try_into().ok()?;
        usize::try_from(u32::from_be_bytes(bytes)).ok()
    }

    fn int_at(data: &[u8], at: usize, size: usize) -> Option<i64> {
        let bytes = data.get(at..at + size)?;
        Some(if size == 8 {
            i64::from_be_bytes(bytes.try_into().ok()?)
        } else {
            i64::from(i32::from_be_bytes(bytes.try_into().ok()?))
        })
    }

    /// The counts of a header at `at`: (isut, isstd, leap, time, type, char).
    fn counts(data: &[u8], at: usize) -> Option<[usize; 6]> {
        if data.get(at..at + 4)? != b"TZif" {
            return None;
        }
        let mut counts = [0; 6];
        for (i, count) in counts.iter_mut().enumerate() {
            *count = u32_at(data, at + 20 + 4 * i)?;
        }
        Some(counts)
    }

    /// TZif (RFC 8536) uses `size` bytes per timestamp and 6 bytes per local time type.
    fn block_len(counts: [usize; 6], size: usize) -> usize {
        let [isut, isstd, leap, time, types, chars] = counts;
        time * size + time + types * 6 + chars + leap * (size + 4) + isstd + isut
    }

    /// Parses TZif data: version 2+ files are read from their 64-bit block and footer.
    pub(super) fn parse(data: &[u8]) -> Option<Zone> {
        let first = counts(data, 0)?;
        let version = *data.get(4)?;
        let (at, counts, size) = if version >= b'2' {
            let second = HEADER_LEN + block_len(first, 4);
            (second + HEADER_LEN, counts(data, second)?, 8)
        } else {
            (HEADER_LEN, first, 4)
        };
        let [_, _, _, time, types, _] = counts;
        let mut transitions = Vec::with_capacity(time);
        for i in 0..time {
            let t = int_at(data, at + i * size, size)?;
            let ty = usize::from(*data.get(at + time * size + i)?);
            transitions.push((t, ty));
        }
        let types_at = at + time * size + time;
        let offsets = (0..types)
            .map(|i| int_at(data, types_at + i * 6, 4).and_then(|o| i32::try_from(o).ok()))
            .collect::<Option<Vec<i32>>>()?;
        let footer_at = at + block_len(counts, size);
        let rule = data
            .get(footer_at..)
            .and_then(|rest| std::str::from_utf8(rest).ok())
            .and_then(|rest| rest.strip_prefix('\n'))
            .and_then(|rest| rest.split('\n').next())
            .filter(|tz| !tz.is_empty())
            .and_then(Rule::parse);
        Some(Zone {
            transitions,
            types: offsets,
            rule,
        })
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of day `z` since 1970-01-01: (year, month 1–12, day 1–31).
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// The weekday of day `z` since 1970-01-01 (a Thursday): 0 Sunday.
fn weekday(z: i64) -> i64 {
    (z + 4).rem_euclid(7)
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_rules_read_as_posix_rules() {
        let tokyo = windows_rule(-540, 0, 0, None, None);
        assert_eq!(
            tokyo,
            Zone::posix("JST-9").unwrap_or_default(),
            "no daylight saving time"
        );
        let paris = windows_rule(-60, 0, -60, Some((10, 5, 0, 3 * 3600)), Some((3, 5, 0, 2 * 3600)));
        assert_eq!(
            paris,
            Zone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap_or_default()
        );
        let summer = days_from_civil(2026, 7, 1) * DAY;
        assert_eq!((paris.offset_at(summer), paris.offset_at(0)), (7200, 3600));
    }

    #[test]
    fn rules_out_of_range_are_refused_and_huge_times_do_not_overflow() {
        assert_eq!(Zone::posix("CET-1CEST,M13.5.0,M10.5.0/3"), None);
        assert_eq!(Zone::posix("CET-1CEST,M3.9.0,M10.5.0/3"), None);
        assert_eq!(Zone::posix("CET-1CEST,J400,J10"), None);
        assert_eq!(Zone::posix("X-99999999999999999999"), None);
        let cet = Zone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap_or_default();
        for t in [i64::MAX, i64::MIN, i64::MAX - 3600, i64::MIN + 3600] {
            assert!(
                [3600, 7200].contains(&cet.offset_at(t)),
                "an offset of the zone at {t}, no overflow"
            );
        }
    }

    #[test]
    fn tzif_data_gives_transitions_then_its_rule() {
        // A version 2 file with one transition (to +2 h at t = 1000) and the footer `JST-9`.
        fn header(version: u8, time: u32, types: u32, chars: u32) -> Vec<u8> {
            let mut h = b"TZif".to_vec();
            h.push(version);
            h.extend([0; 15]);
            for count in [0, 0, 0, time, types, chars] {
                h.extend(u32::to_be_bytes(count));
            }
            h
        }
        let mut data = header(b'2', 0, 1, 4);
        data.extend(i32::to_be_bytes(0));
        data.extend([0, 0]);
        data.extend(b"UTC\0");
        data.extend(header(b'2', 1, 2, 4));
        data.extend(i64::to_be_bytes(1000));
        data.push(1);
        data.extend(i32::to_be_bytes(0));
        data.extend([0, 0]);
        data.extend(i32::to_be_bytes(7200));
        data.extend([0, 0]);
        data.extend(b"UTC\0");
        data.extend(b"\nJST-9\n");
        let zone = Zone::tzif(&data).unwrap_or_default();
        assert_eq!(zone.offset_at(999), 0, "before the transition: the first type");
        assert_eq!(
            zone.offset_at(1000),
            9 * 3600,
            "after the last transition: the footer's rule"
        );
        assert_eq!(Zone::tzif(b"nope"), None);
    }
}
