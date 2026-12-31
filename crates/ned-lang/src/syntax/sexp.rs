// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Syntax-table scans for expression motion and fallback positions in tree-based list motion.

use ned_base::{ErrorKind, Kinded, Pos};
use thiserror::Error;

use super::Syntax;
use super::table::{Class, CommentStyle, Flags};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct ScanError {
    pub message: &'static str,
    /// The last position recorded at `min(0, starting depth)`, or the starting position if none
    /// was recorded.
    pub last_good: Pos,
    pub at: Pos,
}

impl Kinded for ScanError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

impl ScanError {
    const UNBALANCED: &'static str = "Unbalanced parentheses";
    const PREMATURE: &'static str = "Containing expression ends prematurely";

    fn unbalanced(last_good: Pos, at: Pos) -> Self {
        Self {
            message: Self::UNBALANCED,
            last_good,
            at,
        }
    }

    fn premature(last_good: Pos, at: Pos) -> Self {
        Self {
            message: Self::PREMATURE,
            last_good,
            at,
        }
    }
}

struct ListScan {
    from: Pos,
    depth: i64,
    min_depth: i64,
    last_good: Pos,
    /// Inside a paired-delimiter (math) group.
    math: bool,
    sexps: bool,
}

impl ListScan {
    fn toggle_math(&mut self) -> bool {
        self.math = !self.math;
        !self.math
    }
}

enum Step {
    Done,
    Edge,
}

impl Syntax<'_> {
    /// Negative counts scan backwards. Start at depth 1 to leave a list or -1 to enter one.
    /// `Ok(None)` means the text ended between objects. Unbalanced parentheses or
    /// premature list endings give a [`ScanError`].
    pub fn scan_lists(
        &self,
        from: Pos,
        count: i64,
        depth: i64,
        sexps: bool,
    ) -> Result<Option<Pos>, ScanError> {
        let from = from.clamp(self.begin(), self.end());
        let mut scan = ListScan {
            from,
            depth,
            min_depth: depth.min(0),
            last_good: from,
            math: false,
            sexps,
        };
        for _ in 0..count.max(0) {
            if let Step::Edge = self.scan_forward(&mut scan)? {
                return Ok(None);
            }
        }
        for _ in 0..count.min(0).unsigned_abs() {
            if let Step::Edge = self.scan_backward(&mut scan)? {
                return Ok(None);
            }
        }
        Ok(Some(scan.from))
    }

    fn scan_forward(&self, scan: &mut ListScan) -> Result<Step, ScanError> {
        let stop = self.end();
        while scan.from < stop {
            let start = scan.from;
            let c = self.char_at(start);
            let e = self.entry(start);
            let mut class = e.class();
            let mut nested = e.has(Flags::NESTED);
            let mut style = CommentStyle::of(e.flags(), Flags::NONE);
            if scan.depth == scan.min_depth {
                scan.last_good = start;
            }
            scan.from = self.next(start);
            if scan.from < stop && e.has(Flags::COMMENT_START_FIRST) && self.ignore_comments() {
                let other = self.entry(scan.from);
                if other.has(Flags::COMMENT_START_SECOND) {
                    class = Class::CommentStart;
                    style = CommentStyle::of(other.flags(), e.flags());
                    nested |= other.has(Flags::NESTED);
                    scan.from = self.next(scan.from);
                }
            }
            if e.has(Flags::PREFIX) {
                continue;
            }
            match class {
                Class::Escape | Class::CharQuote | Class::Word | Class::Symbol => {
                    if matches!(class, Class::Escape | Class::CharQuote) {
                        if scan.from == stop {
                            return Err(ScanError::unbalanced(scan.last_good, scan.from));
                        }
                        scan.from = self.next(scan.from);
                    }
                    if scan.depth != 0 || !scan.sexps {
                        continue;
                    }
                    self.forward_atom(scan)?;
                    return Ok(Step::Done);
                }
                Class::CommentFence | Class::CommentStart => {
                    if !self.ignore_comments() {
                        continue;
                    }
                    let style = if class == Class::CommentFence {
                        CommentStyle::FENCE
                    } else {
                        style
                    };
                    match self.forw_comment(scan.from, stop, i64::from(nested), style, None) {
                        Ok(after) => scan.from = after,
                        Err(unclosed) => {
                            scan.from = unclosed.stop;
                            if scan.depth == 0 {
                                return Ok(Step::Done);
                            }
                            return Err(ScanError::unbalanced(scan.last_good, scan.from));
                        }
                    }
                }
                Class::PairedDelimiter => {
                    if !scan.sexps {
                        continue;
                    }
                    if scan.from != stop && self.char_at(scan.from) == c {
                        scan.from = self.next(scan.from);
                    }
                    if scan.toggle_math() {
                        if self.close_level(scan)? {
                            return Ok(Step::Done);
                        }
                    } else if self.open_level(scan) {
                        return Ok(Step::Done);
                    }
                }
                Class::Open => {
                    if self.open_level(scan) {
                        return Ok(Step::Done);
                    }
                }
                Class::Close => {
                    if self.close_level(scan)? {
                        return Ok(Step::Done);
                    }
                }
                Class::String | Class::StringFence => {
                    let term = c;
                    loop {
                        if scan.from >= stop {
                            return Err(ScanError::unbalanced(scan.last_good, scan.from));
                        }
                        let here = self.class(scan.from);
                        let closes = if class == Class::String {
                            self.char_at(scan.from) == term && here == Class::String
                        } else {
                            here == Class::StringFence
                        };
                        if closes {
                            break;
                        }
                        if matches!(here, Class::CharQuote | Class::Escape) {
                            scan.from = self.next(scan.from);
                            if scan.from >= stop {
                                return Err(ScanError::unbalanced(scan.last_good, scan.from));
                            }
                        }
                        scan.from = self.next(scan.from);
                    }
                    scan.from = self.next(scan.from);
                    if scan.depth == 0 && scan.sexps {
                        return Ok(Step::Done);
                    }
                }
                _ => {}
            }
        }
        if scan.depth != 0 {
            return Err(ScanError::unbalanced(scan.last_good, scan.from));
        }
        Ok(Step::Edge)
    }

    fn forward_atom(&self, scan: &mut ListScan) -> Result<(), ScanError> {
        let stop = self.end();
        while scan.from < stop {
            match self.class(scan.from) {
                Class::CharQuote | Class::Escape => {
                    scan.from = self.next(scan.from);
                    if scan.from == stop {
                        return Err(ScanError::unbalanced(scan.last_good, scan.from));
                    }
                }
                Class::Word | Class::Symbol | Class::Prefix => {}
                _ => return Ok(()),
            }
            scan.from = self.next(scan.from);
        }
        Ok(())
    }

    fn open_level(&self, scan: &mut ListScan) -> bool {
        scan.depth += 1;
        scan.depth == 0
    }

    fn close_level(&self, scan: &mut ListScan) -> Result<bool, ScanError> {
        scan.depth -= 1;
        if scan.depth == 0 {
            return Ok(true);
        }
        if scan.depth < scan.min_depth {
            return Err(ScanError::premature(scan.last_good, scan.from));
        }
        Ok(false)
    }

    fn scan_backward(&self, scan: &mut ListScan) -> Result<Step, ScanError> {
        let stop = self.begin();
        while scan.from > stop {
            scan.from = self.prev(scan.from);
            let c = self.char_at(scan.from);
            let e = self.entry(scan.from);
            let mut class = e.class();
            if scan.depth == scan.min_depth {
                scan.last_good = scan.from;
            }
            let mut style = if class == Class::CommentEnd {
                CommentStyle::of(e.flags(), Flags::NONE)
            } else {
                CommentStyle::A
            };
            let mut nested = e.has(Flags::NESTED);
            if scan.from > stop && e.has(Flags::COMMENT_END_SECOND) && self.ignore_comments() {
                let first_at = self.prev(scan.from);
                let first = self.entry(first_at);
                if first.has(Flags::COMMENT_END_FIRST) {
                    scan.from = first_at;
                    class = Class::CommentEnd;
                    style = CommentStyle::of(first.flags(), e.flags());
                    nested |= first.has(Flags::NESTED);
                }
            }
            if class != Class::CommentEnd && self.char_quoted(scan.from) {
                // A quoted character is a word character, together with its quote.
                scan.from = self.prev(scan.from);
                class = Class::Word;
            } else if e.has(Flags::PREFIX) {
                continue;
            }
            match class {
                Class::Word | Class::Symbol | Class::Escape | Class::CharQuote => {
                    if scan.depth != 0 || !scan.sexps {
                        continue;
                    }
                    self.backward_atom(scan);
                    return Ok(Step::Done);
                }
                Class::PairedDelimiter | Class::Close | Class::Open => {
                    let mut opens = class == Class::Open;
                    if class == Class::PairedDelimiter {
                        if !scan.sexps {
                            continue;
                        }
                        if scan.from > stop && self.chars().before(scan.from) == c {
                            scan.from = self.prev(scan.from);
                        }
                        opens = scan.toggle_math();
                    }
                    if opens {
                        if self.close_level(scan)? {
                            return Ok(Step::Done);
                        }
                    } else if self.open_level(scan) {
                        return Ok(Step::Done);
                    }
                }
                Class::CommentEnd => {
                    if self.ignore_comments()
                        && let Some(start) = self.back_comment(scan.from, stop, nested, style)
                    {
                        scan.from = start;
                    }
                }
                Class::CommentFence | Class::StringFence => {
                    loop {
                        if scan.from == stop {
                            return Err(ScanError::unbalanced(scan.last_good, scan.from));
                        }
                        scan.from = self.prev(scan.from);
                        if !self.char_quoted(scan.from) && self.class(scan.from) == class {
                            break;
                        }
                    }
                    if class == Class::StringFence && scan.depth == 0 && scan.sexps {
                        return Ok(Step::Done);
                    }
                }
                Class::String => {
                    let term = c;
                    loop {
                        if scan.from == stop {
                            return Err(ScanError::unbalanced(scan.last_good, scan.from));
                        }
                        scan.from = self.prev(scan.from);
                        if !self.char_quoted(scan.from)
                            && self.char_at(scan.from) == term
                            && self.class(scan.from) == Class::String
                        {
                            break;
                        }
                    }
                    if scan.depth == 0 && scan.sexps {
                        return Ok(Step::Done);
                    }
                }
                _ => {}
            }
        }
        if scan.depth != 0 {
            return Err(ScanError::unbalanced(scan.last_good, scan.from));
        }
        Ok(Step::Edge)
    }

    /// A comment ender stops the atom even if quoted.
    fn backward_atom(&self, scan: &mut ListScan) {
        while scan.from > self.begin() {
            let before = self.prev(scan.from);
            if self.class(before) == Class::CommentEnd {
                return;
            }
            let quoted = self.char_quoted(before);
            if quoted {
                scan.from = before;
            }
            let before = self.prev(scan.from);
            if !quoted && !matches!(self.class(before), Class::Word | Class::Symbol | Class::Prefix) {
                return;
            }
            scan.from = before;
        }
    }

    pub fn backward_prefix_chars(&self, pos: Pos) -> Pos {
        let mut result = pos;
        let mut at = pos;
        while at > self.begin() {
            at = self.prev(at);
            let e = self.entry(at);
            if self.char_quoted(at) || !(e.class() == Class::Prefix || e.has(Flags::PREFIX)) {
                break;
            }
            result = at;
        }
        result
    }

    /// Stop at the text edge if objects run out. Backward motion includes prefixes.
    pub fn forward_sexp(&self, pos: Pos, count: i64) -> Result<Pos, ScanError> {
        let to = self.scan_lists(pos, count, 0, true)?.unwrap_or(self.edge(count));
        Ok(if count < 0 {
            self.backward_prefix_chars(to)
        } else {
            to
        })
    }

    pub fn forward_list(&self, pos: Pos, count: i64) -> Result<Pos, ScanError> {
        Ok(self.scan_lists(pos, count, 0, false)?.unwrap_or(self.edge(count)))
    }

    pub fn down_list(&self, pos: Pos, count: i64) -> Result<Pos, ScanError> {
        let step = count.signum();
        let mut pos = pos;
        for _ in 0..count.unsigned_abs() {
            pos = self.scan_lists(pos, step, -1, false)?.unwrap_or(self.edge(step));
        }
        Ok(pos)
    }

    fn edge(&self, count: i64) -> Pos {
        if count > 0 { self.end() } else { self.begin() }
    }
}
