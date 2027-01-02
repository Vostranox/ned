// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Automatic delimiter pairing. Keep the surrounding lists balanced when inserting or skipping.

use std::sync::Arc;

use ned_base::{BufferId, ModeId, Pos};
use ned_core::Editor;
use ned_core::command::def::CommandKind;
use ned_core::command::{
    Args, CmdError, CmdFlags, CmdResult, CommandDef, DelSel, Handler, Invocation, StaticPlace,
};
use ned_core::cx::Cx;
use ned_core::event::hooks::HookErrors;
use ned_core::keymap::map::{Predicate, define_predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::mode::activate::{active_minors, set_global_minor};
use ned_core::mode::def::{Detect, ModeDef, ModeKind};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::{each::run_each_replacing, ops, run_each};
use ned_core::value::Value;
use ned_display::keys::KeyCode;
use ned_lang::syntax::SyntaxDef;
use ned_lang::syntax::ppss::InString;
use ned_lang::syntax::table::Class;
use ned_lang::syntax::{PpssCache, Syntax};
use ned_text::{RegionState, Text};
use smallvec::SmallVec;

use crate::delete::{delete_original_ranges, deletion_head};
use crate::insert::{InsertionPoints, edit_error};
use crate::motion::TextSyntax;

ned_core::declare_options! {
    /// Whether typed parentheses and string quotes come in pairs: an opener inserts its closer, a closer
    /// before the same one moves over it, `\[edit.electric_newline]` between an opener and its closer opens an indented line
    /// between them, `\<auto-pairs>\[pairs.delete_backward]` between a pair deletes both and an active region is wrapped.
    pub AUTO_PAIRS: bool = "editing.auto_pairs", default false, scopes GLOBAL, flags PERSIST,
        example true, apply apply_auto_pairs;
}

pub const MODE: &str = "auto-pairs";

pub const TYPED_PAIR: &str = "pairs.typed";

pub const BETWEEN: &str = "pairs.between";

/// Treat pairs beyond this many bytes on either side as balanced to bound work per keystroke.
const BALANCE_REACH: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// An opening parenthesis, with its closer.
    Open(char),
    /// A closing parenthesis, with its opener.
    Close(char),
    Quote,
}

fn kind_of(lang: &SyntaxDef, c: char) -> Option<Kind> {
    let entry = lang.table.get(c);
    match entry.class() {
        Class::Open => entry.matching().map(Kind::Open),
        Class::Close => entry.matching().map(Kind::Close),
        Class::String => Some(Kind::Quote),
        _ => None,
    }
}

fn typed_char(k: &KeyCtx<'_>) -> Option<char> {
    match k.keys().last()?.code() {
        KeyCode::Char(c) => Some(c),
        _ => None,
    }
}

fn typed_pair(k: &KeyCtx<'_>) -> bool {
    let Some(c) = typed_char(k) else {
        return false;
    };
    TextSyntax::of(k.editor(), k.buffer()).is_some_and(|s| kind_of(&s.lang().syntax, c).is_some())
}

/// Four bytes per side still cover each adjacent character after rounding to boundaries.
fn around(text: &Text, at: Pos) -> (Option<char>, Option<char>) {
    let end = text.floor_char_boundary(at.saturating_add(4));
    let after = text.slice(at..end.max(at)).to_cow().chars().next();
    let start = text.floor_char_boundary(at.saturating_sub(4));
    let before = text.slice(start..at).to_cow().chars().next_back();
    (before, after)
}

fn pair_at(syntax: &TextSyntax, at: Pos) -> Option<Kind> {
    let (before, after) = around(&syntax.text, at);
    let (before, after) = (before?, after?);
    let kind = kind_of(&syntax.lang().syntax, before)?;
    let closes = match kind {
        Kind::Open(closer) => closer == after,
        Kind::Quote => before == after,
        Kind::Close(_) => false,
    };
    closes.then_some(kind)
}

fn between_pair(syntax: &TextSyntax, at: Pos) -> bool {
    pair_at(syntax, at).is_some()
}

/// Quotes don't trigger the extra line break on electric newline.
pub(crate) fn between_parens(syntax: &TextSyntax, at: Pos) -> bool {
    matches!(pair_at(syntax, at), Some(Kind::Open(_)))
}

fn between(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    let Some(v) = k.view().and_then(|v| ed.views.get(v)) else {
        return false;
    };
    if k.prefix().is_given() || (v.sels.rect && v.sels.region.is_active()) {
        return false;
    }
    TextSyntax::of(ed, k.buffer()).is_some_and(|s| {
        v.sels
            .as_slice()
            .iter()
            .any(|sel| ops::active_region(&v.sels, sel).is_none() && between_pair(&s, sel.head))
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Typed {
    /// Insert `text`, the cursor `back` bytes before its end.
    Insert {
        text: String,
        back: usize,
    },
    Skip {
        to: Pos,
    },
    Wrap {
        open: char,
        close: char,
        after_open: bool,
    },
}

/// Whether the delimiters matched and which delimiter the scan crossed on exit.
type Exit = (bool, char);

/// `outermost` is the first enclosing list with mismatched delimiters, if any.
#[derive(Debug, Default)]
struct Balance {
    innermost: Option<Exit>,
    outermost: Option<Exit>,
}

fn balance(syntax: &Syntax<'_>, at: Pos, forward: bool) -> Balance {
    let mut out = Balance::default();
    let mut from = at;
    loop {
        let up = syntax.scan_lists(from, if forward { 1 } else { -1 }, 1, false);
        let Ok(Some(to)) = up else {
            return out;
        };
        // Forward the list ends before `to`; backward it starts at `to`.
        let (open, close) = if forward {
            let opener = syntax.forward_list(to, -1).ok();
            (opener, Some(syntax.prev(to)))
        } else {
            let end = syntax.forward_list(to, 1).ok();
            (Some(to), end.map(|end| syntax.prev(end)))
        };
        let char_of = |p: Option<Pos>| p.and_then(|p| syntax.char_at(p));
        let (open, close) = (char_of(open), char_of(close));
        let matched = open.is_some_and(|o| syntax.def().table.get(o).matching() == close);
        let Some(delimiter) = (if forward { close } else { open }) else {
            return out;
        };
        out.innermost.get_or_insert((matched, delimiter));
        if !matched {
            out.outermost = Some((false, delimiter));
            return out;
        }
        if to == from {
            return out;
        }
        from = to;
    }
}

/// Strings and comments can contain lists of their own. Scan those within the current line.
/// For quotes, check the whole window so a single typed quote can close an unmatched one.
fn around_cursor<R>(
    full: &Syntax<'_>,
    head: Pos,
    f: impl FnOnce(&Syntax<'_>, &Syntax<'_>, Option<InString>, &dyn Fn() -> Option<InString>) -> R,
) -> R {
    let text = full.text();
    let start = text.floor_char_boundary(head.saturating_sub(BALANCE_REACH));
    let end = text.floor_char_boundary(head.saturating_add(BALANCE_REACH));
    let cache = PpssCache::new();
    let window = full.narrowed_with(start..end, &cache);
    // A narrowed scan that begins mid-string would miss its opener. Use a
    // nearby syntax checkpoint when available, keeping a cold scan bounded.
    let seed = if start > 0 {
        full.fontify_state(head, BALANCE_REACH)
    } else {
        None
    };
    let here = seed
        .as_ref()
        .map_or_else(|| window.ppss(head), |seed| seed.ppss());
    let at_end = || {
        seed.as_ref()
            .map_or_else(
                || window.ppss(end),
                |seed| full.fontify_from(seed, head, end).ppss(),
            )
            .string
    };
    match here.comment_or_string_start {
        Some(construct) => {
            let line = text.line_range(text.line_of(head));
            let inside = full.next(construct).max(line.start).max(start).min(head)..line.end.min(end);
            let inner = PpssCache::new();
            f(&window, &full.narrowed_with(inside, &inner), here.string, &at_end)
        }
        None => f(&window, &window, here.string, &at_end),
    }
}

/// If the opener alone balances a closer ahead, adding its mate would leave that closer unmatched.
fn opener_balances(syntax: &Syntax<'_>, head: Pos, close: char) -> bool {
    balance(syntax, head, true).outermost == Some((false, close))
}

/// In `((x|)`, skipping the closer at the cursor would leave the outer list open.
fn skip_balances(syntax: &Syntax<'_>, head: Pos, open: char) -> bool {
    let b = balance(syntax, head, false);
    let inner = b.innermost.is_none_or(|(matched, _)| matched);
    match b.outermost {
        None => inner,
        Some((_, delimiter)) => inner && delimiter != open,
    }
}

fn in_string_of(string: Option<InString>, quote: char) -> bool {
    match string {
        Some(InString::Delimited(c)) => c == quote,
        Some(InString::Fence) => true,
        None => false,
    }
}

/// Skipping blanks must stay in the same string or comment, even across a newline.
fn skip_target(syntax: &Syntax<'_>, head: Pos, c: char) -> Option<Pos> {
    let mut at = head;
    while at < syntax.end()
        && let Some(blank) = syntax.char_at(at).filter(|b| matches!(b, ' ' | '\t' | '\n'))
    {
        at += blank.len_utf8();
    }
    if at != head && syntax.ppss(at).comment_or_string_start != syntax.ppss(head).comment_or_string_start {
        at = head;
    }
    (at < syntax.end() && syntax.char_at(at) == Some(c)).then(|| at + c.len_utf8())
}

fn typed(syntax: &Syntax<'_>, c: char, head: Pos, region: Option<(Pos, Pos)>) -> Typed {
    let plain = Typed::Insert {
        text: c.to_string(),
        back: 0,
    };
    let Some(kind) = kind_of(syntax.def(), c) else {
        return plain;
    };
    if let Some((start, _)) = region {
        let (open, close, after_open) = match kind {
            Kind::Open(close) => (c, close, true),
            Kind::Close(open) => (open, c, false),
            Kind::Quote => (c, c, head == start),
        };
        return Typed::Wrap {
            open,
            close,
            after_open,
        };
    }
    around_cursor(syntax, head, |s, lists, inside, open| {
        if s.char_quoted(head) {
            return plain;
        }
        let skip = match kind {
            Kind::Close(open) => skip_balances(lists, head, open),
            Kind::Quote => in_string_of(inside, c),
            Kind::Open(_) => false,
        };
        if skip && let Some(to) = skip_target(s, head, c) {
            return Typed::Skip { to };
        }
        match kind {
            Kind::Open(close) if !opener_balances(lists, head, close) => Typed::Insert {
                text: format!("{c}{close}"),
                back: close.len_utf8(),
            },
            Kind::Quote if !in_string_of(open(), c) => Typed::Insert {
                text: format!("{c}{c}"),
                back: c.len_utf8(),
            },
            _ => plain,
        }
    })
}

fn insert(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let Some(c) = args.get(0).and_then(|a| match a {
        ned_core::command::ArgValue::Text(t) => t.chars().next(),
        _ => None,
    }) else {
        return Err(CmdError::user(
            "pairs.insert runs from a typed parenthesis or quote",
        ));
    };
    let n = crate::insert::times(inv.prefix.numeric())?;
    if n == 0 {
        return Ok(());
    }
    if n == 1 {
        insert_one(cx, inv, c)?;
    } else {
        let typed = c.to_string();
        let copies = crate::insert::replacement(cx, inv, &typed, n)?;
        let points = InsertionPoints::new(cx.editor(), inv)?;
        run_each_replacing(cx, inv, |s| {
            points.place(s);
            s.insert(&copies).map_err(edit_error)?;
            s.set_mark(None);
            Ok(())
        })?;
    }
    if let Some(v) = cx.editor().views.get_mut(inv.view) {
        v.sels.set_region(RegionState::Inactive);
    }
    Ok(())
}

fn insert_one(cx: &mut Cx<'_>, inv: &Invocation, c: char) -> CmdResult {
    ops::select_wrap_rows(cx, inv)?;
    let points = InsertionPoints::new(cx.editor(), inv)?;
    let region = cx
        .editor()
        .views
        .get(inv.view)
        .is_some_and(|v| v.sels.region.is_active());
    // We visit right to left. A closer typed at a later cursor is not
    // an existing closer for this cursor to skip across whitespace.
    let mut skip_limit = Pos::MAX;
    run_each(cx, inv, |s| {
        points.place(s);
        let sel = s.selection();
        let wrapped = sel
            .mark
            .filter(|m| region && *m != sel.head)
            .map(|m| (m.min(sel.head), m.max(sel.head)));
        let buffer = s.buffer();
        let Some(mut what) = ned_core::syntax::state::with_syntax(s.cx().editor(), buffer, |syntax, _| {
            typed(syntax, c, sel.head, wrapped)
        }) else {
            return Ok(());
        };
        if let Typed::Skip { to } = what
            && to > skip_limit
        {
            what = Typed::Insert {
                text: c.to_string(),
                back: 0,
            };
        }
        match what {
            Typed::Insert { text, back } => {
                if let Some((start, end)) = wrapped {
                    s.delete(start..end).map_err(edit_error)?;
                    s.set_head(start);
                }
                s.insert(&text).map_err(edit_error)?;
                skip_limit = s.selection().head - text.len();
                let head = s.selection().head - back;
                s.set_head(head);
            }
            Typed::Skip { to } => s.set_head(to),
            Typed::Wrap {
                open,
                close,
                after_open,
            } => {
                let (start, end) = wrapped.unwrap_or((sel.head, sel.head));
                s.replace(end..end, &close.to_string()).map_err(edit_error)?;
                s.replace(start..start, &open.to_string()).map_err(edit_error)?;
                skip_limit = start;
                let head = if after_open {
                    start + open.len_utf8()
                } else {
                    end + open.len_utf8() + close.len_utf8()
                };
                s.set_head(head);
            }
        }
        s.set_mark(None);
        Ok(())
    })
}

fn delete_backward(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let rectangle = cx
        .editor()
        .views
        .get(inv.view)
        .is_some_and(|v| v.sels.rect && v.sels.region.is_active());
    if inv.prefix.is_given() || rectangle {
        return crate::delete::delete_backward_char(cx, inv, args);
    }
    delete_original_ranges(cx, inv, |syntax, head| {
        let head = deletion_head(&syntax.text, head, -1);
        let before = syntax.text.grapheme_prev(head);
        let after = if between_pair(syntax, head) {
            around(&syntax.text, head).1.map_or(0, char::len_utf8)
        } else {
            0
        };
        Ok(before..head + after)
    })
}

fn mode_id(ed: &Editor) -> Option<ModeId> {
    ed.reg.modes.id(MODE)
}

pub(crate) fn active(ed: &Editor, b: BufferId) -> bool {
    mode_id(ed).is_some_and(|mode| active_minors(ed, b).contains(&mode))
}

fn apply_auto_pairs(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let on = matches!(args.first(), Some(Value::Bool(true)));
    if let Some(mode) = mode_id(cx.editor()) {
        set_global_minor(cx, mode, on, HookErrors::Report).map_err(|e| CmdError::user(e.to_string()))?;
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Minor { global: true },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: None,
        keymap: ned_base::KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: ned_base::UnitId::default(),
        doc: Arc::from(
            "Typed parentheses and string quotes come in pairs; \
             `editing.auto_pairs` turns it on.",
        ),
    })?;
    install_options(reg)?;
    reg.command(CommandDef {
        kind: CommandKind::PerSelection,
        ..CommandDef::at(
            StaticPlace::Internal,
            "pairs.insert",
            "Insert the typed parenthesis or quote at every cursor with its closer, the cursor between, \
             unless that unbalances the text; move over a closer already there, or wrap the active region.",
            Handler::Sync(insert),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text()
    })?;
    reg.command(CommandDef {
        kind: CommandKind::PerSelection,
        delsel: Some(DelSel::Supersede),
        ..CommandDef::anywhere(
            "pairs.delete_backward",
            "Delete each selection. At empty cursors, delete the surrounding pair of delimiters \
             or the preceding character.",
            Handler::Sync(delete_backward),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text()
    })?;
    define_predicate(reg, TYPED_PAIR, Predicate::Key(typed_pair))?;
    define_predicate(reg, BETWEEN, Predicate::Key(between))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(text: &str, head: Pos, mark: Option<Pos>, c: char) -> (String, Pos) {
        let syntax = TextSyntax::plain(text);
        let region = mark.map(|m| (m.min(head), m.max(head)));
        let mut out = text.to_owned();
        let at = match syntax.with(|full| typed(full, c, head, region)) {
            Typed::Insert { text, back } => {
                out.insert_str(head, &text);
                head + text.len() - back
            }
            Typed::Skip { to } => to,
            Typed::Wrap {
                open,
                close,
                after_open,
            } => {
                let (start, end) = region.unwrap_or((head, head));
                out.insert(end, close);
                out.insert(start, open);
                if after_open {
                    start + open.len_utf8()
                } else {
                    end + open.len_utf8() + close.len_utf8()
                }
            }
        };
        (out, at)
    }

    /// Input text, point, active mark, typed character, resulting text and point.
    type Case = (&'static str, Pos, Option<Pos>, char, &'static str, Pos);

    /// Recorded with GNU Emacs 32.0.50 -Q (elec-pair.el 31.1) in `fundamental-mode` using
    /// `electric-pair-mode`, `transient-mark-mode` and `self-insert-command`. Positions are 0-based.
    #[test]
    fn pairs_keep_the_balance_as_emacs_does() {
        let cases: [Case; 23] = [
            ("", 0, None, '(', "()", 1),
            ("foo", 0, None, '(', "()foo", 1),
            (" x)", 0, None, '(', "( x)", 1),
            ("x", 1, None, '(', "x()", 2),
            ("a", 1, None, '"', "a\"\"", 2),
            ("", 0, None, '"', "\"\"", 1),
            ("()", 1, None, ')', "()", 2),
            ("((x)", 3, None, ')', "((x))", 4),
            ("(x  )", 2, None, ')', "(x  )", 5),
            ("x)", 1, None, ')', "x)", 2),
            ("\"\"", 1, None, '"', "\"\"", 2),
            ("\"abc\"", 4, None, '"', "\"abc\"", 5),
            ("x \"abc\"", 2, None, '"', "x \"\"\"abc\"", 3),
            ("\\", 1, None, '(', "\\(", 2),
            ("(]", 1, None, ']', "(]]", 2),
            ("ab", 0, Some(2), '(', "(ab)", 1),
            ("ab", 2, Some(0), '(', "(ab)", 1),
            ("ab", 2, Some(0), ')', "(ab)", 4),
            ("ab", 0, Some(2), ')', "(ab)", 4),
            ("ab", 0, Some(2), '"', "\"ab\"", 1),
            ("ab", 2, Some(0), '"', "\"ab\"", 4),
            ("\"a", 2, None, '"', "\"a\"", 3),
            ("[(])", 2, None, '(', "[(()])", 3),
        ];
        for (text, head, mark, c, want, at) in cases {
            assert_eq!(
                after(text, head, mark, c),
                (want.to_owned(), at),
                "{text:?} at {head}, typing {c:?}"
            );
        }
    }

    #[test]
    fn characters_of_several_bytes_around_the_cursor_are_read_whole() {
        for text in ["x 中文", "xabcé", "(😀)", "é(", "ab\u{10348}"] {
            for head in (0..=text.len()).filter(|&h| text.is_char_boundary(h)) {
                let syntax = TextSyntax::plain(text);
                let (before, after) = around(&syntax.text, head);
                assert_eq!(before, text[..head].chars().next_back(), "{text:?} at {head}");
                assert_eq!(after, text[head..].chars().next(), "{text:?} at {head}");
                for c in ['(', ')', '"'] {
                    let _ = syntax.with(|full| typed(full, c, head, None));
                }
            }
        }
    }

    #[test]
    fn a_cached_string_opener_before_the_window_still_allows_skipping() {
        let source = format!("\"{}\"", "x".repeat(BALANCE_REACH + 12));
        let head = source.len() - 1;
        TextSyntax::plain(&source).with(|full| {
            assert!(full.ppss(head).string.is_some());
            assert!(matches!(typed(full,'"',head,None),Typed::Skip{to} if to==source.len()));
        });
    }
}
