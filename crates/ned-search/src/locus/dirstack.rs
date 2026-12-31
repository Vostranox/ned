// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Parallel make jobs can leave directories out of order. Resolve relative paths against
//! the last directory still active at the start of each message.

use std::ops::Range;
use std::sync::{Arc, LazyLock};

use regex::Regex;

#[expect(clippy::expect_used, reason = "a constant pattern; the unit tests compile it")]
static DIRECTORY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:Entering|Leavin(?P<leave>g)) directory [`'](?P<dir>.+)'$").expect("directory regex")
});

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DirChange {
    pub span: Range<usize>,
    pub dir: Arc<str>,
    pub leave: bool,
}

#[derive(Debug, Default)]
pub struct DirStack {
    active: Vec<Arc<str>>,
    /// `(position, top)`: from `position` on, `top` is in effect. Sorted by position.
    changes: Vec<(usize, Option<Arc<str>>)>,
}

impl DirStack {
    /// Feed complete lines in output order so `at` can binary-search the changes.
    pub fn scan(&mut self, line: &str, at: usize) -> Option<DirChange> {
        let caps = DIRECTORY.captures(line)?;
        let dir_group = caps.name("dir")?;
        let leave = caps.name("leave").is_some();
        let dir: Arc<str> = dir_group.as_str().into();
        if leave {
            if let Some(index) = self.active.iter().rposition(|open| open == &dir) {
                self.active.remove(index);
            }
        } else {
            self.active.push(Arc::clone(&dir));
        }
        let span = at + dir_group.start()..at + dir_group.end();
        self.changes.push((span.start, self.active.last().cloned()));
        Some(DirChange { span, dir, leave })
    }

    pub fn at(&self, pos: usize) -> Option<Arc<str>> {
        let index = self.changes.partition_point(|(p, _)| *p <= pos);
        let (_, top) = self.changes.get(index.checked_sub(1)?)?;
        top.clone()
    }

    /// The last change at or before `pos` still applies until the next one.
    pub fn prune(&mut self, pos: usize) {
        let index = self.changes.partition_point(|(p, _)| *p <= pos);
        if index > 1 {
            self.changes.drain(..index - 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parallel_make_leaves_only_the_last_matching_directory() {
        let mut stack = DirStack::default();
        let lines = [
            "make: Entering directory '/a'",
            "make: Entering directory '/b'",
            "make: Entering directory '/a'",
            "make: Leaving directory '/a'",
            "make: Leaving directory '/a'",
            "make: Leaving directory '/missing'",
            "make: Leaving directory '/b'",
        ];
        for (i, line) in lines.into_iter().enumerate() {
            assert!(stack.scan(line, i * 100).is_some());
        }
        assert_eq!(stack.at(250).as_deref(), Some("/a"));
        assert_eq!(stack.at(350).as_deref(), Some("/b"));
        assert_eq!(stack.at(450).as_deref(), Some("/b"));
        assert_eq!(stack.at(550).as_deref(), Some("/b"));
        assert_eq!(stack.at(650), None);
    }
}
