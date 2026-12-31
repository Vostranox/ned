// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use serde::{Deserialize, Serialize};

/// A position in a buffer: a 0-based UTF-8 byte offset.
pub type Pos = usize;

macro_rules! counters {
    ($($(#[$doc:meta])* $name:ident;)*) => {
        $(
            $(#[$doc])*
            #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
            #[serde(transparent)]
            pub struct $name(pub u64);

            impl $name {
                pub const ZERO: Self = Self(0);

                #[inline]
                #[must_use]
                pub const fn next(self) -> Self {
                    Self(self.0 + 1)
                }
            }
        )*
    };
}

counters! {
    /// The API revision of a buffer: +1 per committed transaction. Async results carry the version they
    /// were computed against.
    Version;
    /// The generation of a service's state (a repository snapshot, a listing, a diagnostics set).
    Generation;
    /// One invocation of a command. Nested invocations inherit the outer id.
    InvocationId;
    /// The sequence number of an input event from the UI; snapshots report the newest one they include.
    InputSeq;
}

/// The unit of a column. Lua uses bytes, ned-api UTF-16, the layout display cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnUnit {
    Byte,
    /// Unicode scalar values from the line start.
    Char,
    /// UTF-16 code units from the line start, as used by LSP and ned-api.
    Utf16,
    /// Display cells with TAB stops every `tab` cells; a column inside a TAB snaps past it.
    Display {
        tab: u32,
    },
}

/// A location as written, with lines and character columns counted from one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileLocation {
    Point {
        line: u32,
        column: u32,
    },
    /// Whole lines, both ends included. Point is at the start of the first.
    Lines {
        first: u32,
        last: u32,
    },
}

fn number(digits: &str) -> Option<u32> {
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n > 0)
}

impl FileLocation {
    /// Splits a complete location from the right, leaving drive letters and colons in the path alone.
    pub fn split(name: &str) -> Option<(&str, FileLocation)> {
        let (path, tail) = name.strip_suffix(':').unwrap_or(name).rsplit_once(':')?;
        if path.is_empty() || path.ends_with('/') {
            return None;
        }
        if let Some((first, last)) = tail.split_once('-') {
            let (first, last) = (number(first)?, number(last)?);
            return (first <= last).then_some((path, FileLocation::Lines { first, last }));
        }
        let n = number(tail)?;
        if let Some((base, line)) = path.rsplit_once(':')
            && !base.is_empty()
            && !base.ends_with('/')
            && let Some(line) = number(line)
        {
            return Some((base, FileLocation::Point { line, column: n }));
        }
        Some((path, FileLocation::Point { line: n, column: 1 }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_only_a_trailing_location() {
        for path in [
            "/src/a:b.cpp",
            "C:/src/main.cpp",
            r"C:\src\main.cpp",
            "/ssh:host:/src/main.cpp",
        ] {
            for (suffix, location) in [
                (":10", FileLocation::Point { line: 10, column: 1 }),
                (":10:4", FileLocation::Point { line: 10, column: 4 }),
                (":10:4:", FileLocation::Point { line: 10, column: 4 }),
                (":10-14", FileLocation::Lines { first: 10, last: 14 }),
            ] {
                assert_eq!(
                    FileLocation::split(&format!("{path}{suffix}")),
                    Some((path, location))
                );
            }
        }
        assert_eq!(
            FileLocation::split("dir/:10:4"),
            Some(("dir/:10", FileLocation::Point { line: 4, column: 1 }))
        );
        for name in [
            "C:/src",
            "dir:3/foo",
            ":10",
            "main:",
            "main:0",
            "main:4-",
            "main:4-2",
            "main:+3",
        ] {
            assert_eq!(FileLocation::split(name), None);
        }
    }
}
