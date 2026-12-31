// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Listing columns use display widths, but editable ranges use byte offsets.
//! The file system layer does not read extended attributes, so the listing omits `@`.

use std::fmt::Write as _;

use ned_core::registry::{RegisterError, Registrar};

use ned_platform::fs::{FileType, WinAttributes, mode_string};
use ned_platform::path::{Style, native_in};
use ned_platform::time::{WindowsTimeZone, Zone, civil_from_days};

const DAY: i64 = 86_400;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Stamp {
    /// Seconds since 1970-01-01 UTC.
    pub secs: i64,
    pub nanos: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct LsEntry {
    /// Its name as listed (a path relative to the listing for file lists).
    pub name: String,
    /// For symlinks, the link's own type.
    pub kind: FileType,
    /// Its permission bits, set-id and sticky bits included (`0o4755`).
    pub mode: u32,
    pub owner: Option<String>,
    pub uid: Option<u32>,
    pub group: Option<String>,
    pub gid: Option<u32>,
    pub size: u64,
    /// A device's major and minor numbers.
    pub rdev: Option<(u64, u64)>,
    pub mtime: Option<Stamp>,
    pub link: Option<String>,
    pub windows: Option<WinAttributes>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Layout {
    #[default]
    Unix,
    Windows,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Widths {
    pub layout: Layout,
    size: usize,
    owner: usize,
    group: usize,
    date: usize,
}

impl Widths {
    pub fn of<'a>(entries: impl IntoIterator<Item = &'a LsEntry> + Clone, now: Now<'_>) -> Widths {
        let mut all = entries.clone().into_iter().peekable();
        // Mixed listings need the Unix columns to show owners and groups.
        let windows = all.peek().is_some() && all.all(|e| e.windows.is_some());
        let mut w = Widths {
            layout: if windows { Layout::Windows } else { Layout::Unix },
            ..Widths::default()
        };
        let current = now.current_year();
        for e in entries {
            w.size = w.size.max(size_cell(e, w.layout).len());
            w.date = w.date.max(format_date(e.mtime, now, current).len());
            if w.layout == Layout::Unix {
                w.owner = w.owner.max(display_width(&id_cell(e.owner.as_deref(), e.uid)));
                w.group = w.group.max(display_width(&id_cell(e.group.as_deref(), e.gid)));
            }
        }
        w
    }
}

/// Byte ranges within the formatted line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    /// The line, without the listing's indentation and the newline.
    pub text: String,
    /// Includes the file type and Unix permissions or Windows attributes.
    pub mode: std::ops::Range<usize>,
    pub perms: Option<std::ops::Range<usize>>,
    /// Excludes padding.
    pub size: std::ops::Range<usize>,
    pub date: std::ops::Range<usize>,
    pub name: std::ops::Range<usize>,
    pub link: Option<std::ops::Range<usize>>,
}

pub const PERMISSIONS: std::ops::Range<usize> = 1..10;

#[derive(Clone, Copy, Debug)]
pub struct Now<'a> {
    pub now: Stamp,
    pub zone: &'a Zone,
    /// Windows' own time zone, which replaces `zone` on Windows (it has no zone files).
    pub windows_zone: Option<&'a WindowsTimeZone>,
}

impl Now<'_> {
    /// The UTC offset at the file's timestamp can differ from today's.
    fn local(&self, secs: i64) -> Option<i64> {
        self.windows_zone
            .and_then(|zone| zone.local_seconds(secs))
            .or_else(|| secs.checked_add(i64::from(self.zone.offset_at(secs))))
    }

    fn current_year(&self) -> Option<i64> {
        self.local(self.now.secs)
            .map(|local| civil_from_days(local.div_euclid(DAY)).0)
    }
}

pub fn format_line(e: &LsEntry, widths: &Widths, now: Now<'_>) -> Line {
    let mut text = String::with_capacity(64 + e.name.len());
    let perms = match widths.layout {
        Layout::Unix => {
            text.push(type_letter(e.kind));
            text.push_str(&mode_string(e.kind, e.mode)[1..]);
            Some(PERMISSIONS)
        }
        Layout::Windows => {
            text.push_str(&e.windows.unwrap_or_default().mode_string(e.kind));
            None
        }
    };
    let mode = 0..text.len();
    let cell = size_cell(e, widths.layout);
    text.extend(std::iter::repeat_n(
        ' ',
        1 + widths.size.saturating_sub(cell.len()),
    ));
    let start = text.len();
    text.push_str(&cell);
    let size = start..text.len();
    text.push(' ');
    if widths.layout == Layout::Unix {
        push_padded(&mut text, &id_cell(e.owner.as_deref(), e.uid), widths.owner);
        push_padded(&mut text, &id_cell(e.group.as_deref(), e.gid), widths.group);
    }
    let start = text.len();
    push_padded(
        &mut text,
        &format_date(e.mtime, now, now.current_year()),
        widths.date,
    );
    let date = start..start + text[start..].trim_end().len();
    let start = text.len();
    push_name(&mut text, &e.name);
    let name = start..text.len();
    let link = e.link.as_deref().map(|target| {
        text.push_str(" -> ");
        let from = text.len();
        match widths.layout {
            Layout::Unix => push_name(&mut text, target),
            Layout::Windows => push_name(&mut text, &native_in(target, Style::Windows)),
        }
        from..text.len()
    });
    Line {
        text,
        mode,
        perms,
        size,
        date,
        name,
        link,
    }
}

fn type_letter(kind: FileType) -> char {
    match kind {
        FileType::Regular => '.',
        FileType::Fifo => '|',
        other => char::from(other.letter()),
    }
}

fn size_cell(e: &LsEntry, layout: Layout) -> String {
    match (layout, e.kind, e.rdev) {
        (_, FileType::Dir, _) => "-".to_owned(),
        (Layout::Unix, FileType::Char | FileType::Block, Some((major, minor))) => format!("{major},{minor}"),
        (Layout::Unix, FileType::Regular | FileType::Char | FileType::Block, _) | (Layout::Windows, ..) => {
            decimal_size(e.size)
        }
        (Layout::Unix, ..) => "-".to_owned(),
    }
}

/// Rounding 999 999 bytes gives `1,000k` without promoting the unit.
fn decimal_size(bytes: u64) -> String {
    const UNITS: [char; 6] = ['k', 'M', 'G', 'T', 'P', 'E'];
    if bytes < 1000 {
        return bytes.to_string();
    }
    let mut scaled = bytes as f64 / 1000.0;
    let mut power = 0;
    while scaled >= 1000.0 && power + 1 < UNITS.len() {
        scaled /= 1000.0;
        power += 1;
    }
    let unit = UNITS[power];
    let whole = scaled.round();
    if scaled < 10.0 {
        format!("{scaled:.1}{unit}")
    } else if whole >= 1000.0 {
        format!("1,000{unit}")
    } else {
        format!("{whole:.0}{unit}")
    }
}

fn format_date(t: Option<Stamp>, now: Now<'_>, current: Option<i64>) -> String {
    let Some(t) = t else {
        return "-".to_owned();
    };
    let Some(local) = now.local(t.secs) else {
        return raw_date(t);
    };
    let (days, time) = (local.div_euclid(DAY), local.rem_euclid(DAY));
    let (year, month, day) = civil_from_days(days);
    let month = usize::try_from(month - 1).map_or("???", |m| MONTHS[m % 12]);
    let mut date = String::with_capacity(12);
    let _ = write!(date, "{day:>2} {month}");
    if current == Some(year) {
        let _ = write!(date, " {:02}:{:02}", time / 3600, time / 60 % 60);
    } else {
        let _ = write!(date, "  {year}");
    }
    date
}

fn raw_date(t: Stamp) -> String {
    t.secs.to_string()
}

fn id_cell(name: Option<&str>, id: Option<u32>) -> String {
    match (name, id) {
        (Some(name), _) => name.to_owned(),
        (None, Some(id)) => id.to_string(),
        (None, None) => "-".to_owned(),
    }
}

fn push_padded(text: &mut String, cell: &str, width: usize) {
    text.push_str(cell);
    let pad = width.saturating_sub(display_width(cell));
    text.extend(std::iter::repeat_n(' ', pad + 1));
}

pub(crate) fn push_name(text: &mut String, name: &str) {
    text.extend(name.chars().map(ned_platform::path::listing_char));
}

fn display_width(s: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(s)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
