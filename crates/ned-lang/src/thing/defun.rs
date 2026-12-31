// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Without a defun predicate or when no tree will come, a column-zero opener starts
//! a defun and one sexp ends it. While a tree is pending, definition motion stays put.

use ned_base::Pos;

use super::{MoveError, Nav, Side, Thing};
use crate::syntax::Class;

impl<'t, 'a> Nav<'t, 'a> {
    /// Positive counts search backward. Unless remapped, a match lands at the line start.
    pub fn beginning_of_defun(&self, pos: Pos, count: i64) -> Pos {
        if self.tree_defuns() {
            self.ts_beginning_of_defun(pos, count).0
        } else {
            self.lisp_beginning_of_defun(pos, count).0
        }
    }

    /// The scan fails if the sexp ending a defun is unbalanced.
    pub fn end_of_defun(&self, pos: Pos, count: i64) -> Result<Pos, MoveError> {
        if self.tree_defuns() {
            Ok(self.ts_end_of_defun(pos, count))
        } else {
            self.lisp_end_of_defun(pos, count)
        }
    }

    pub fn ts_beginning_of_defun(&self, pos: Pos, count: i64) -> (Pos, bool) {
        let Some(defun) = self.structure().defun.as_ref().filter(|_| self.has(Thing::Defun)) else {
            return (pos, false);
        };
        let mut point = pos;
        let mut count = count;
        let mut found = false;
        for _ in 0..2 {
            if let Some(to) = self.navigate_thing(
                point,
                count.saturating_neg(),
                Side::Beg,
                Thing::Defun,
                defun.tactic,
            ) {
                point = self.skip_after_defun(to, defun.skip_semicolon);
                found = true;
            }
            if count == 0 || point != pos {
                return (point, found);
            }
            // The skipper can lead back to where we started, so try one more defun.
            count = count.saturating_add(count.signum());
        }
        (point, false)
    }

    pub fn ts_end_of_defun(&self, pos: Pos, count: i64) -> Pos {
        let Some(defun) = self.structure().defun.as_ref().filter(|_| self.has(Thing::Defun)) else {
            return pos;
        };
        let mut point = pos;
        let mut count = if count == 0 { 1 } else { count };
        for _ in 0..2 {
            if let Some(to) = self.navigate_thing(point, count, Side::End, Thing::Defun, defun.tactic) {
                point = self.skip_after_defun(to, defun.skip_semicolon);
            }
            if point != pos {
                return point;
            }
            count = count.saturating_add(count.signum());
        }
        point
    }

    fn skip_after_defun(&self, pos: Pos, semicolon: bool) -> Pos {
        let syntax = self.syntax();
        let chars = syntax.chars();
        let mut pos = pos;
        if semicolon {
            let after = chars.skip_blanks(pos);
            if syntax.char_at(after) == Some(';') {
                pos = syntax.next(after);
            }
        }
        let line_start = syntax.line_start(pos);
        if syntax.char_at(chars.skip_blanks(pos)) == Some('\n') && pos != line_start {
            return chars.next_line_start(pos);
        }
        let only_blanks_before = pos > line_start && chars.skip_blanks(line_start) >= pos;
        if only_blanks_before { line_start } else { pos }
    }

    pub fn lisp_beginning_of_defun(&self, pos: Pos, count: i64) -> (Pos, bool) {
        let (to, found) = self.beginning_of_defun_raw(pos, count);
        if found {
            (self.syntax().line_start(to), true)
        } else {
            (to, false)
        }
    }

    pub fn beginning_of_defun_raw(&self, pos: Pos, count: i64) -> (Pos, bool) {
        if self.structure().defun.is_some() && self.tree_to_come() {
            return self.ts_beginning_of_defun(pos, count);
        }
        self.open_paren_in_column_0(pos, count)
    }

    /// Repeat the counted search for an opener in column 0 while the match is in a string or comment.
    fn open_paren_in_column_0(&self, pos: Pos, count: i64) -> (Pos, bool) {
        let syntax = self.syntax();
        let forward = count < 0;
        let mut from = if forward && pos < syntax.end() {
            syntax.next(pos)
        } else {
            pos
        };
        loop {
            let mut found = None;
            for _ in 0..count.unsigned_abs() {
                found = if forward {
                    self.next_column_0_paren(from)
                } else {
                    self.prev_column_0_paren(from)
                };
                let Some(paren) = found else { break };
                // Only the forward search includes its starting position, so step past the match.
                from = if forward { syntax.next(paren) } else { paren };
            }
            let Some(paren) = found else {
                return (if forward { syntax.end() } else { syntax.begin() }, false);
            };
            if syntax.ppss(from).comment_or_string_start.is_none() {
                return (paren, true);
            }
        }
    }

    fn prev_column_0_paren(&self, pos: Pos) -> Option<Pos> {
        let syntax = self.syntax();
        syntax
            .chars()
            .rfind_line_start(syntax.begin(), pos, |start| syntax.class(start) == Class::Open)
    }

    fn next_column_0_paren(&self, pos: Pos) -> Option<Pos> {
        let syntax = self.syntax();
        syntax
            .chars()
            .find_line_start(pos, syntax.end(), |start| syntax.class(start) == Class::Open)
    }

    fn end_of_defun_function(&self, pos: Pos) -> Result<Pos, MoveError> {
        if self.structure().defun.is_some() && self.tree_to_come() {
            return Ok(self.ts_end_of_defun(pos, 1));
        }
        Ok(self.syntax().forward_sexp(pos, 1)?)
    }

    pub fn lisp_end_of_defun(&self, pos: Pos, count: i64) -> Result<Pos, MoveError> {
        let mut arg = if count == 0 { 1 } else { count };
        let (mut beg, _) = self.beginning_of_defun_raw(self.syntax().line_end(pos), 1);
        let mut point = self.end_of_defun_function(beg)?;
        if arg <= 1 {
            point = self.past_defun_end(point);
        }
        let mut success = false;
        if arg > 0 {
            if point > pos {
                // Started inside a defun: that one counts.
                arg -= 1;
            } else {
                point = pos;
            }
            if arg != 0 {
                (point, success) = self.beginning_of_defun_raw(point, arg.saturating_neg());
                if success {
                    point = self.end_of_defun_function(point)?;
                }
            }
        } else {
            if point < pos {
                arg += 1;
            }
            if arg != 0 {
                (point, success) = self.beginning_of_defun_raw(beg, arg.saturating_neg());
                if success {
                    beg = point;
                    point = self.end_of_defun_function(point)?;
                }
            }
        }
        point = self.past_defun_end(point);
        // Skipping trailing blanks or a comment can bring the previous end back to point.
        while arg < 0 && point >= pos && success {
            (point, success) = self.beginning_of_defun_raw(beg, arg.saturating_neg());
            if point >= beg || !success {
                arg = 0;
            } else {
                beg = point;
                point = self.past_defun_end(self.end_of_defun_function(point)?);
            }
        }
        Ok(point)
    }

    /// A position just after a defun still counts as inside it.
    fn past_defun_end(&self, pos: Pos) -> Pos {
        let syntax = self.syntax();
        if pos == syntax.line_start(pos) {
            return pos;
        }
        let after_blanks = syntax.chars().skip_blanks(pos);
        if syntax.char_at(after_blanks) == Some('\n') || syntax.class(after_blanks) == Class::CommentStart {
            syntax.chars().next_line_start(after_blanks)
        } else {
            after_blanks
        }
    }
}
