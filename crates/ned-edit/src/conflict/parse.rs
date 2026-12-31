// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Parse git merge and diff3 conflicts. Stray markers keep a file from counting as resolved.

use std::ops::Range;

/// One conflict: line ranges (from 0, end exclusive) of its parts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Conflict {
    /// The whole block, its markers included.
    pub lines: Range<u32>,
    pub ours: Range<u32>,
    pub base: Option<Range<u32>>,
    pub theirs: Range<u32>,
}

impl Conflict {
    pub fn kept(&self, side: Keep) -> Option<Vec<Range<u32>>> {
        Some(match side {
            Keep::Ours => vec![self.ours.clone()],
            Keep::Theirs => vec![self.theirs.clone()],
            Keep::Both => vec![self.ours.clone(), self.theirs.clone()],
            Keep::Base => vec![self.base.clone()?],
        })
    }

    pub fn part_at(&self, line: u32) -> Option<Keep> {
        if self.ours.contains(&line) {
            Some(Keep::Ours)
        } else if self.theirs.contains(&line) {
            Some(Keep::Theirs)
        } else {
            self.base
                .as_ref()
                .filter(|b| b.contains(&line))
                .map(|_| Keep::Base)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Keep {
    Ours,
    Theirs,
    /// Ours, then theirs.
    Both,
    Base,
}

impl Keep {
    pub fn label(self) -> &'static str {
        match self {
            Keep::Ours => "Ours",
            Keep::Theirs => "Theirs",
            Keep::Both => "Both",
            Keep::Base => "Base",
        }
    }
}

/// A short opening run also needs a separator and an end before we ask Git for its size.
pub fn may_have_markers<'a>(chunks: impl Iterator<Item = &'a str>) -> bool {
    const START: &[u8] = b"<<<<<<<";
    let finder = memchr::memmem::Finder::new(START);
    let mut tail: Vec<u8> = Vec::with_capacity(2 * START.len());
    tail.push(b'\n');
    let mut left = false;
    let mut middle = false;
    for chunk in chunks {
        let bytes = chunk.as_bytes();
        // A split marker can have up to six bytes on either side of the chunk boundary.
        tail.extend_from_slice(&bytes[..bytes.len().min(START.len() - 1)]);
        for part in [tail.as_slice(), bytes] {
            left = left || memchr::memmem::find(part, b"\n<").is_some();
            middle = middle || left && memchr::memmem::find(part, b"\n=").is_some();
            if finder.find(part).is_some() || middle && memchr::memmem::find(part, b"\n>").is_some() {
                return true;
            }
        }
        let keep = START.len() - 1;
        if bytes.len() >= keep {
            tail.clear();
            tail.extend_from_slice(&bytes[bytes.len() - keep..]);
        } else {
            tail.drain(..tail.len().saturating_sub(keep));
        }
    }
    false
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub conflicts: Vec<Conflict>,
    /// A lone `=======` may underline a heading, so it doesn't count as a stray marker.
    pub stray: Vec<u32>,
}

impl Found {
    pub fn is_empty(&self) -> bool {
        self.conflicts.is_empty() && self.stray.is_empty()
    }
}

pub fn find(text: &str) -> Found {
    find_with_size(text, 7)
}

pub(super) fn find_with_size(text: &str, width: usize) -> Found {
    let found = ned_core::compare::markers::scan(text, width);
    let conflicts = found
        .blocks
        .into_iter()
        .map(|c| Conflict {
            lines: c.start..c.end + 1,
            ours: c.upper(),
            base: c.base_lines(),
            theirs: c.lower(),
        })
        .collect();
    Found {
        conflicts,
        stray: found.stray,
    }
}

/// Returns the kept line ranges in the result. `Keep::Base` falls back to ours if absent.
pub fn resolved(text: &str, conflicts: &[Conflict], side: Keep) -> (String, Vec<Range<u32>>) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len());
    let mut kept_lines = Vec::with_capacity(conflicts.len());
    let mut count = 0u32;
    let mut at = 0usize;
    let push = |out: &mut String, range: Range<usize>, count: &mut u32| {
        let part = lines.get(range).unwrap_or_default();
        out.extend(part.iter().copied());
        *count += u32::try_from(part.len()).unwrap_or(u32::MAX);
    };
    for c in conflicts {
        push(&mut out, at..c.lines.start as usize, &mut count);
        let start = count;
        for range in c.kept(side).unwrap_or_else(|| vec![c.ours.clone()]) {
            push(&mut out, range.start as usize..range.end as usize, &mut count);
        }
        kept_lines.push(start..count);
        at = c.lines.end as usize;
    }
    push(&mut out, at..lines.len(), &mut count);
    (out, kept_lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MERGE: &str = "a\n<<<<<<< HEAD\nours\n=======\ntheirs\ntheirs 2\n>>>>>>> topic\nb\n";
    const DIFF3: &str = "<<<<<<< HEAD\nours\n||||||| base\nold\n=======\ntheirs\n>>>>>>> topic\n";

    #[test]
    fn lookalikes_are_no_markers_and_open_blocks_leave_stray_ones() {
        assert_eq!(
            find("<<<<<<<< eight\n=======\n>>>>>>> x\n"),
            Found {
                conflicts: Vec::new(),
                stray: vec![2]
            },
            "eight is no marker; a `>>>>>>>` alone is stray"
        );
        assert!(
            find("<<<<<<< HEAD\nours\n======= no\n>>>>>>> x\n")
                .conflicts
                .is_empty()
        );
        assert_eq!(
            find("<<<<<<< HEAD\nours\n=======\ntheirs\n").stray,
            [0, 2],
            "never closed: its markers are stray"
        );
        assert!(find("plain text\n").is_empty());
        assert!(
            find("Title\n=======\n").is_empty(),
            "a heading's underline is text"
        );
        let crlf = "<<<<<<< HEAD\r\nx\r\n=======\r\ny\r\n>>>>>>> t\r\n";
        assert_eq!(find(crlf).conflicts.len(), 1, "CRLF lines");
    }

    #[test]
    fn all_markers_must_use_the_configured_width() {
        let small = "<<< HEAD\nours\n===\ntheirs\n>>> topic\n";
        assert!(may_have_markers(small.split_inclusive('\n')));
        assert_eq!(find_with_size(small, 3).conflicts.len(), 1);
        assert!(
            find_with_size(&small.replace("===", "======="), 3)
                .conflicts
                .is_empty()
        );
        assert!(find(small).conflicts.is_empty());
    }

    #[test]
    fn an_underline_in_ours_cannot_be_used_as_a_separator() {
        let text = "<<< HEAD\nTitle\n===\nmore\n===\ntheirs\n>>> topic\n";
        let found = find_with_size(text, 3);
        assert!(found.conflicts.is_empty());
        assert_eq!(found.stray, [0, 2, 4, 6]);
        assert_eq!(resolved(text, &found.conflicts, Keep::Ours).0, text);
    }

    #[test]
    fn markers_are_noticed_across_chunks() {
        assert!(may_have_markers(["a\n<<<", "<<<< HEAD\n"].into_iter()));
        assert!(may_have_markers(["<<<<<<< x"].into_iter()));
        assert!(may_have_markers(["<<<", "<", "", "<<<"].into_iter()));
        assert!(!may_have_markers(["a\n<<<", "< b\n"].into_iter()));
        assert!(!may_have_markers(std::iter::empty()));
    }

    #[test]
    fn a_whole_text_resolves_to_one_side_and_says_where_each_conflict_went() {
        let conflicts = find(MERGE).conflicts;
        let text = |keep| resolved(MERGE, &conflicts, keep).0;
        assert_eq!(text(Keep::Ours), "a\nours\nb\n");
        assert_eq!(text(Keep::Theirs), "a\ntheirs\ntheirs 2\nb\n");
        assert_eq!(text(Keep::Both), "a\nours\ntheirs\ntheirs 2\nb\n");
        assert_eq!(
            resolved(MERGE, &conflicts, Keep::Theirs).1,
            vec![1..3],
            "the conflict's lines there"
        );
        let conflicts = find(DIFF3).conflicts;
        assert_eq!(resolved(DIFF3, &conflicts, Keep::Base).0, "old\n");
        assert_eq!(
            find(MERGE).conflicts[0].kept(Keep::Base),
            None,
            "no base in the merge style"
        );
        let two = "<<<<<<< HEAD\n=======\nt\n>>>>>>> x\nmid\n<<<<<<< HEAD\no\no2\n=======\n>>>>>>> x\n";
        let conflicts = find(two).conflicts;
        assert_eq!(
            resolved(two, &conflicts, Keep::Ours),
            ("mid\no\no2\n".to_owned(), vec![0..0, 1..3]),
            "an empty version sits before the line after it"
        );
    }
}
