// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Group motion uses the nearest boundary from the syntax table or parse tree.
//! Python also uses indentation to find block boundaries. Each step over an expression uses
//! the syntax table even when the surrounding group uses the language's tree.

use ned_base::Pos;

use super::{ListMotion, MoveError, Nav, SexpMotion, Thing};
use crate::syntax::node::last_child;
use crate::syntax::python::Python;
use crate::syntax::{Class, Ppss};

/// How many bytes `move.group_in` searches for a string when list motion doesn't advance.
const STRING_SEARCH: usize = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stuck {
    pub error: MoveError,
    /// Callers that ignore the error stay here.
    pub point: Pos,
}

impl Stuck {
    fn at(point: Pos, error: MoveError) -> Self {
        Self { error, point }
    }
}

impl<'t, 'a> Nav<'t, 'a> {
    pub fn backward_up_list(&self, pos: Pos) -> Result<Pos, MoveError> {
        if self.structure().lists == ListMotion::PythonBlocks && self.tree().is_some() {
            return Python::new(self.syntax(), self.widths()).backward_up_list(pos, |p| {
                self.up_list(p, -1, false, false).map_err(|stuck| stuck.error)
            });
        }
        self.up_list(pos, -1, true, true).map_err(|stuck| stuck.error)
    }

    pub fn up_list(
        &self,
        pos: Pos,
        count: i64,
        escape_strings: bool,
        no_crossing: bool,
    ) -> Result<Pos, Stuck> {
        match self.structure().lists {
            ListMotion::Things if self.has(Thing::List) => {
                self.up_list_things(pos, count, Thing::List, true, escape_strings, no_crossing)
            }
            ListMotion::PythonBlocks if self.has(Thing::Sexp) => {
                self.up_list_things(pos, count, Thing::Sexp, false, escape_strings, no_crossing)
            }
            _ => {
                let by_sexps = match self.structure().sexp {
                    SexpMotion::Syntax => false,
                    SexpMotion::Json => true,
                    SexpMotion::Things | SexpMotion::Lists => self.tree().is_some(),
                };
                self.up_list_default(pos, count, escape_strings, no_crossing, by_sexps)
            }
        }
    }

    fn up_list_things(
        &self,
        mut pos: Pos,
        count: i64,
        thing: Thing,
        with_default: bool,
        escape_strings: bool,
        no_crossing: bool,
    ) -> Result<Pos, Stuck> {
        let step = count.signum();
        for _ in 0..count.unsigned_abs() {
            let default = with_default
                .then(|| self.default_pos(pos, step, escape_strings, no_crossing))
                .flatten();
            let edge = |node: tree_sitter::Node<'_>| {
                if step > 0 {
                    self.end_of(node)
                } else {
                    self.start_of(node)
                }
            };
            let mut parent = self.thing_at(pos, thing, false);
            while let Some(node) = parent {
                if pos != edge(node) {
                    break;
                }
                parent = self.parent_until(node, thing);
            }
            let default = default.filter(|&to| {
                parent.is_none_or(|p| {
                    if step > 0 {
                        to <= self.end_of(p)
                    } else {
                        to >= self.start_of(p)
                    }
                })
            });
            pos = match (default, parent) {
                (Some(to), _) => to,
                (None, Some(parent)) => edge(parent),
                (None, None) if no_crossing => return Err(Stuck::at(pos, MoveError::User("At top level"))),
                (None, None) => {
                    let error = MoveError::Scan {
                        message: "No more list to move across",
                        start: pos,
                        end: pos,
                    };
                    return Err(Stuck::at(pos, error));
                }
            };
        }
        Ok(pos)
    }

    /// Scan inside strings and comments as code to find braces in format strings.
    /// Keep the scan inside the construct so an apostrophe in `can't` cannot pair
    /// with a quote in earlier code and send the search to the start of the text.
    fn default_pos(&self, pos: Pos, step: i64, escape_strings: bool, no_crossing: bool) -> Option<Pos> {
        let syntax = self.syntax();
        let ppss = (!no_crossing).then(|| syntax.ppss(pos));
        let Some((start, string)) = ppss.and_then(|p| Some((p.comment_or_string_start?, p.string))) else {
            return self
                .up_list_default(pos, step, escape_strings, no_crossing, false)
                .ok();
        };
        let (inner, end) = match string {
            Some(_) => {
                let end = self.string_end(start);
                (syntax.next(start)..syntax.prev(end).max(syntax.next(start)), end)
            }
            None => {
                let end = syntax.forward_comment(start, 1).0;
                (start..end, end)
            }
        };
        if let Ok(Some(to)) = syntax.narrowed(inner).scan_lists(pos, step, 1, false) {
            return Some(to);
        }
        let from = if step < 0 { start } else { end };
        self.up_list_default(from, step, escape_strings, no_crossing, false)
            .ok()
    }

    /// `no_crossing` confines scans to the current string or comment.
    /// `escape_strings` permits leaving a string at its boundary.
    pub fn up_list_default(
        &self,
        mut pos: Pos,
        count: i64,
        escape_strings: bool,
        no_crossing: bool,
        by_sexps: bool,
    ) -> Result<Pos, Stuck> {
        let step = count.signum();
        let mut remaining = count;
        while remaining != 0 {
            match self.up_one(pos, step, no_crossing, by_sexps) {
                Ok(to) => pos = to,
                Err(stuck) => {
                    pos = stuck.point;
                    let ppss = self.syntax().ppss(pos);
                    let start = ppss.comment_or_string_start;
                    match (ppss.string, ppss.comment, start) {
                        (Some(_), _, Some(start)) if escape_strings => {
                            pos = if step > 0 {
                                self.syntax()
                                    .forward_sexp(start, 1)
                                    .map_err(|e| Stuck::at(start, e.into()))?
                            } else {
                                start
                            };
                        }
                        (None, Some(_), Some(start)) if no_crossing => {
                            pos = start;
                            if step > 0 {
                                let (after, found) = self.syntax().forward_comment(start, 1);
                                pos = after;
                                if !found {
                                    return Err(Stuck::at(pos, MoveError::User("At top level")));
                                }
                            }
                            // Leaving a comment does not count as climbing a level.
                            remaining += step;
                        }
                        _ if no_crossing => return Err(Stuck::at(pos, MoveError::User("At top level"))),
                        _ => return Err(stuck),
                    }
                }
            }
            remaining -= step;
        }
        Ok(pos)
    }

    fn up_one(&self, pos: Pos, step: i64, no_crossing: bool, by_sexps: bool) -> Result<Pos, Stuck> {
        let syntax = self.syntax();
        // At top level, using parse state avoids scanning back through the whole text.
        let by_state = step < 0 && !by_sexps && syntax.def().ignore_comments;
        let ppss = (no_crossing || by_state).then(|| syntax.ppss(pos));
        let narrow = ppss
            .as_ref()
            .filter(|_| no_crossing)
            .and_then(|p| Some((p.comment_or_string_start?, p.string)));
        if let Some((start, string)) = narrow {
            let end = match string {
                Some(_) => self.string_end(start),
                None => syntax.forward_comment(start, 1).0,
            };
            let inside = syntax.narrowed(start..end);
            return match inside.scan_lists(pos, step, 1, false) {
                Ok(to) => Ok(to.unwrap_or(if step > 0 { inside.end() } else { inside.begin() })),
                Err(error) => Err(Stuck::at(pos, error.into())),
            };
        }
        if !by_sexps {
            if let Some(found) = ppss.as_ref().filter(|_| by_state).and_then(backward_by_state) {
                return found.ok_or_else(|| {
                    let error = MoveError::Scan {
                        message: "Unbalanced parentheses",
                        start: syntax.begin(),
                        end: syntax.begin(),
                    };
                    Stuck::at(pos, error)
                });
            }
            return match syntax.scan_lists(pos, step, 1, false) {
                Ok(to) => Ok(to.unwrap_or(if step > 0 { syntax.end() } else { syntax.begin() })),
                Err(error) => Err(Stuck::at(pos, error.into())),
            };
        }
        let mut point = pos;
        let last_start = loop {
            let before = point;
            match syntax.forward_sexp(point, step) {
                Ok(to) if to != before => point = to,
                Ok(_) => break before,
                Err(error) => {
                    // Reaching the obstacle still counts as a step if point moved.
                    point = if step > 0 { error.at } else { error.last_good };
                    break before;
                }
            }
        };
        if point == last_start {
            let error = MoveError::Scan {
                message: "Unbalanced parentheses",
                start: point,
                end: point,
            };
            return Err(Stuck::at(point, error));
        }
        Ok(point)
    }

    fn string_end(&self, start: Pos) -> Pos {
        self.syntax()
            .forward_sexp(start, 1)
            .unwrap_or(self.syntax().len())
    }

    pub fn down_list(&self, mut pos: Pos, count: i64) -> Result<Pos, MoveError> {
        let thing = match self.structure().lists {
            ListMotion::Things | ListMotion::PythonBlocks if self.has(Thing::List) => Thing::List,
            _ => {
                if self.syntax().ppss(pos).comment_or_string_start.is_some() {
                    return Err(MoveError::User(
                        "This command doesn't work in strings or comments",
                    ));
                }
                return Ok(self.syntax().down_list(pos, count)?);
            }
        };
        let with_default = self.structure().lists == ListMotion::Things;
        let step = count.signum();
        for _ in 0..count.unsigned_abs() {
            let default = with_default
                .then(|| self.syntax().down_list(pos, step).ok())
                .flatten();
            let sibling = if step > 0 {
                self.thing_next(pos, thing)
            } else {
                self.thing_prev(pos, thing)
            };
            let child = sibling.and_then(|s| {
                if step > 0 {
                    s.child(0)
                } else {
                    last_child(s, false)
                }
            });
            let default = default.filter(|&to| {
                child.is_none_or(|c| {
                    if step > 0 {
                        to <= self.start_of(c)
                    } else {
                        to >= self.end_of(c)
                    }
                })
            });
            pos = match (default, child) {
                (Some(to), _) => to,
                (None, Some(child)) => {
                    if step > 0 {
                        self.end_of(child)
                    } else {
                        self.start_of(child)
                    }
                }
                (None, None) => {
                    self.scan_error(pos, thing, step)?;
                    pos
                }
            };
        }
        Ok(pos)
    }

    pub fn down_list_or_out(&self, mut pos: Pos) -> Pos {
        loop {
            if let Ok(to) = self.down_list(pos, 1) {
                return to;
            }
            let before = pos;
            pos = self.out_and_over(pos);
            if pos == before {
                return pos;
            }
        }
    }

    /// Enter a string if it opens before the next list. Ignore apostrophes in comments.
    pub fn down_list_or_string(&self, pos: Pos) -> Pos {
        let list = self.down_list_or_out(pos);
        let before = if list > pos {
            list
        } else {
            pos.saturating_add(STRING_SEARCH)
        };
        match self.string_opener(pos, before) {
            Some(quote) => self.syntax().next(quote),
            None => list,
        }
    }

    fn string_opener(&self, from: Pos, before: Pos) -> Option<Pos> {
        let syntax = self.syntax();
        let mut at = from;
        while at < before.min(syntax.end()) {
            if matches!(syntax.class(at), Class::String | Class::StringFence) && {
                let state = syntax.ppss(at);
                !state.quoted && !state.in_string_or_comment()
            } {
                return Some(at);
            }
            at = syntax.next(at);
        }
        None
    }

    fn out_and_over(&self, pos: Pos) -> Pos {
        let up = match self.up_list(pos, -1, false, false) {
            Ok(to) => to,
            Err(stuck) => return stuck.point,
        };
        let syntax = self.syntax();
        let Ok(mut over) = syntax.forward_sexp(up, 1) else {
            return up;
        };
        while over < syntax.end() && matches!(syntax.class(over), Class::Whitespace | Class::CommentEnd) {
            over = syntax.next(over);
        }
        over
    }
}

/// `Some(None)` means top level. `None` requires a scan. After an unmatched closer,
/// the scan may stop at an opener the parse saw closed. Both directions must skip comments.
fn backward_by_state(ppss: &Ppss) -> Option<Option<Pos>> {
    if ppss.in_string_or_comment() || ppss.unmatched_close {
        return None;
    }
    Some(ppss.innermost_start)
}

#[cfg(test)]
mod tests {
    use ned_text::Text;

    use super::*;
    use crate::syntax::{IndentWidths, Overrides, PpssCache, Syntax};
    use crate::thing::Structure;

    #[test]
    fn the_parse_state_answers_as_the_backward_scan() {
        let source = "int f(int a, char *s) /* ( */ {\n    g(a, \"x)(\", 'c', s[a]);\n    // ) [\n    }\n}\n\
                      ) stray {\n  h((1), [2]);\n}\n";
        let text = Text::from(source);
        let lang = crate::syntax::lang::builtin("c").expect("C's syntax");
        let overrides = Overrides::new();
        let cache = PpssCache::new();
        let syntax = Syntax::new(&text, &lang.syntax, &overrides, &cache);
        let structure = Structure::syntax_only();
        let widths = IndentWidths {
            offset: 4,
            tab_width: 4,
        };
        let nav = Nav::new(&syntax, &structure, widths, None);
        for (pos, _) in source.char_indices() {
            let by_scan = syntax.scan_lists(pos, -1, 1, false).ok().flatten();
            let ours = nav.up_list_default(pos, -1, false, false, false).ok();
            assert_eq!(ours, by_scan, "at {pos}");
        }
    }

    #[test]
    fn json_motion_stays_inside_a_narrowing() {
        let mut structure = Structure::syntax_only();
        let def = crate::syntax::SyntaxDef::plain();
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let widths = IndentWidths {
            offset: 4,
            tab_width: 8,
        };
        let json = Text::from("\"abcd\"");
        let s = Syntax::new(&json, &def, &overrides, &cache).narrowed(0..3);
        structure.sexp = crate::thing::SexpMotion::Json;
        let nav = Nav::new(&s, &structure, widths, None);
        assert_eq!(nav.forward_sexp(1, 1).unwrap(), 3);
        assert_eq!(nav.forward_sexp(3, -1).unwrap(), 1);
    }
}
