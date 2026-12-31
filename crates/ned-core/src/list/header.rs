// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::files::visit::abbreviate;

/// Three spaces distinguish fields in [`sticky_header`](super::look::sticky_header)
/// from spaces within a query or location.
pub const GAP: &str = "   ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place<'a> {
    Dir(&'a Path),
    Dirs(&'a [PathBuf]),
    Buffer(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Noun {
    pub one: &'static str,
    pub many: &'static str,
}

impl Noun {
    pub const MATCH: Noun = Noun::new("match", "matches");
    pub const LINE: Noun = Noun::new("line", "lines");
    pub const FILE: Noun = Noun::new("file", "files");
    pub const DIRECTORY: Noun = Noun::new("directory", "directories");
    pub const BUFFER: Noun = Noun::new("buffer", "buffers");
    pub const ITEM: Noun = Noun::new("item", "items");

    pub const fn new(one: &'static str, many: &'static str) -> Noun {
        Noun { one, many }
    }

    pub fn of(self, n: usize) -> &'static str {
        if n == 1 { self.one } else { self.many }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Count {
    pub n: usize,
    pub noun: Noun,
    pub within: Option<(usize, Noun)>,
}

impl Count {
    pub fn new(n: usize, noun: Noun) -> Count {
        Count {
            n,
            noun,
            within: None,
        }
    }

    #[must_use]
    pub fn within(self, n: usize, noun: Noun) -> Count {
        Count {
            within: Some((n, noun)),
            ..self
        }
    }
}

impl fmt::Display for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.n, self.noun.of(self.n))?;
        if let Some((m, noun)) = self.within {
            write!(f, " in {m} {}", noun.of(m))?;
        }
        Ok(())
    }
}

/// Keep the header on one line so grep can skip it. A prompt opened from Help may have no directory.
pub fn search_header(source: &str, input: &str, place: Place<'_>, count: Option<Count>) -> String {
    let place = match place {
        Place::Dir(dir) => abbreviate(dir),
        Place::Dirs(dirs) => dirs
            .iter()
            .map(|dir| abbreviate(dir))
            .collect::<Vec<_>>()
            .join(", "),
        Place::Buffer(name) => name.to_owned(),
    };
    let mut line = source.to_owned();
    if !input.is_empty() {
        let _ = write!(line, " \"{input}\"");
    }
    if !place.is_empty() {
        let _ = write!(line, " in {place}");
    }
    if let Some(count) = count {
        let _ = write!(line, "{GAP}{count}");
    }
    line.replace('\n', "\\n")
}
