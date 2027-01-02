// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Chunks run synchronously. Tasks started with `ned.spawn` register under the same load unit.
//! Lua evaluation replaces registrations by load unit. Compile before rolling back
//! the previous unit. A runtime failure rolls back only the failing unit.
//! Evaluating the whole buffer replaces all its region units.

use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ErrorKind, Pos};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation, Prefix,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops;
use ned_core::value::{ScriptError, ScriptHost, Value};
use ned_text::{Anchor, AnchorTree, Gravity, Selection, Text};

use crate::help::pages::value_text;

const EXPRESSION_PROMPT: &str = "Eval: ";

const EXPRESSION_HISTORY: &str = "read-expression";

/// Start at the first complete line within this many bytes of point.
pub const SCAN_LIMIT: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    /// The load unit, which names the chunk in error messages too.
    pub unit: String,
    pub source: String,
}

pub fn buffer_unit(name: &str, file: Option<&Path>) -> String {
    file.map_or_else(|| name.to_owned(), |path| path.display().to_string())
}

pub fn region_unit(buffer: &str, n: u64) -> String {
    format!("region #{n} of {buffer}")
}

/// Repeating the same expression replaces its previous registrations.
pub fn expression_unit(expression: &str) -> String {
    format!("[M-:] {}", expression.trim())
}

/// Pad with blank lines so Lua errors use buffer line numbers.
pub fn padded(code: &str, line: u32) -> String {
    let mut source = "\n".repeat(line as usize);
    source.push_str(code);
    source
}

/// Like the Lua REPL, try an expression first and fall back to statements.
/// Keep the wrapper on one line and report `load` errors without the wrapper's position.
pub fn as_expression(unit: &str, code: &str) -> String {
    let name = long_string(&format!("@{unit}"));
    let code = long_string(code);
    format!(
        "local function run(code, name) \
         local chunk, err = load(\"return \" .. code, name, \"t\", _ENV) \
         if not chunk then chunk, err = load(code, name, \"t\", _ENV) end \
         if not chunk then error(err, 0) end \
         return chunk() end \
         return run({code}, {name})"
    )
}

/// `s` as a Lua long string literal. The bracket level prevents a closing delimiter from appearing
/// inside `s` or across its end. Lua drops the newline after the opening bracket.
fn long_string(s: &str) -> String {
    let mut level = String::new();
    loop {
        let close = format!("]{level}]");
        if !s.contains(&close) && !s.ends_with(&close[..close.len() - 1]) {
            return format!("[{level}[\n{s}{close}");
        }
        level.push('=');
    }
}

pub fn last_code(text: &Text, at: Pos) -> Range<Pos> {
    let limit = at.saturating_sub(SCAN_LIMIT);
    let line = text.line_of(limit);
    let from = if text.line_range(line).start == limit {
        limit
    } else {
        text.line_range(line + 1).start.min(at)
    };
    let before = text.slice(from..at).to_string();
    let code = before.trim_end();
    from + statement_start(code)..from + code.len()
}

/// Inside unfinished brackets or blocks, use the last visible line start at the
/// innermost open depth. Strings and comments hide the lines they span.
fn statement_start(code: &str) -> usize {
    let b = code.as_bytes();
    let mut starts = LineStarts::default();
    let mut i = 0;
    while i < b.len() {
        i = match b[i] {
            b'\n' => {
                starts.line(i + 1);
                i + 1
            }
            b'-' if b.get(i + 1) == Some(&b'-') => skip_comment(b, i + 2),
            quote @ (b'"' | b'\'') => skip_quoted(b, i + 1, quote),
            b'[' => match long_bracket(b, i) {
                Some(level) => skip_long(b, i + level + 2, level),
                None => {
                    starts.open();
                    i + 1
                }
            },
            b'(' | b'{' => {
                starts.open();
                i + 1
            }
            b')' | b']' | b'}' => {
                starts.close();
                i + 1
            }
            c if c == b'_' || c.is_ascii_alphanumeric() => {
                let end = word_end(b, i);
                match &b[i..end] {
                    b"function" | b"if" | b"do" | b"repeat" => starts.open(),
                    b"end" | b"until" => starts.close(),
                    _ => {}
                }
                end
            }
            _ => i + 1,
        };
    }
    starts.last()
}

#[derive(Debug)]
struct LineStarts {
    /// One entry per open bracket or block and one for the code around them, never empty.
    depths: Vec<usize>,
}

impl Default for LineStarts {
    fn default() -> Self {
        Self { depths: vec![0] }
    }
}

impl LineStarts {
    fn line(&mut self, at: usize) {
        if let Some(start) = self.depths.last_mut() {
            *start = at;
        }
    }

    /// Inherit the enclosing statement's start until the first line break inside the block.
    fn open(&mut self) {
        let start = self.last();
        self.depths.push(start);
    }

    fn close(&mut self) {
        if self.depths.len() > 1 {
            self.depths.pop();
        }
    }

    fn last(&self) -> usize {
        self.depths.last().copied().unwrap_or(0)
    }
}

fn word_end(b: &[u8], i: usize) -> usize {
    b[i..]
        .iter()
        .position(|&c| c != b'_' && !c.is_ascii_alphanumeric())
        .map_or(b.len(), |n| i + n)
}

fn long_bracket(b: &[u8], i: usize) -> Option<usize> {
    let level = b[i + 1..].iter().take_while(|&&c| c == b'=').count();
    (b.get(i + 1 + level) == Some(&b'[')).then_some(level)
}

fn skip_long(b: &[u8], i: usize, level: usize) -> usize {
    let mut close = vec![b']'];
    close.extend(std::iter::repeat_n(b'=', level));
    close.push(b']');
    b[i.min(b.len())..]
        .windows(close.len())
        .position(|w| w == close.as_slice())
        .map_or(b.len(), |n| i + n + close.len())
}

/// Leave the newline after a line comment for the statement scanner.
fn skip_comment(b: &[u8], i: usize) -> usize {
    if i < b.len()
        && b[i] == b'['
        && let Some(level) = long_bracket(b, i)
    {
        return skip_long(b, i + level + 2, level);
    }
    b[i.min(b.len())..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |n| i + n)
}

fn skip_quoted(b: &[u8], mut i: usize, quote: u8) -> usize {
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'\n' => return i,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    b.len()
}

fn buffer_text(ed: &Editor, b: BufferId) -> Result<(Text, Arc<str>), CmdError> {
    ed.buffers
        .get(b)
        .map(|buffer| (buffer.text().clone(), Arc::clone(buffer.name())))
        .ok_or_else(|| CmdError::user("The buffer was killed"))
}

fn buffer_chunk(ed: &Editor, b: BufferId) -> Result<Chunk, CmdError> {
    let (text, name) = buffer_text(ed, b)?;
    let file = ed.buffers.get(b).and_then(|buffer| buffer.file.as_ref());
    Ok(Chunk {
        unit: buffer_unit(&name, file.map(|f| f.path.as_path())),
        source: text.slice(0..text.len()).to_string(),
    })
}

/// Number regions across buffers so their load units never collide.
#[derive(Debug, Default)]
struct RegionUnits(u64);

/// Keep regions in evaluation order. Both `claim` and `unit_for` take the first overlap.
#[derive(Debug, Default)]
struct EvaluatedRegions(Vec<EvaluatedRegion>);

#[derive(Debug)]
struct EvaluatedRegion {
    /// Its start, which moves past text inserted there: new lines above stay out of the region.
    start: Anchor,
    /// Its end, which stays before text inserted there: new lines below stay out of the region.
    end: Anchor,
    unit: Arc<str>,
}

impl EvaluatedRegion {
    /// Where its text is now; `None` once that text is gone (deleted, or replaced as a whole).
    fn range(&self, anchors: &AnchorTree) -> Option<Range<Pos>> {
        let (start, end) = (anchors.pos(self.start.id())?, anchors.pos(self.end.id())?);
        (start < end).then_some(start..end)
    }
}

fn overlaps(a: &Range<Pos>, b: &Range<Pos>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Reuse the oldest overlapping unit and return the others for rollback.
fn claim(
    ed: &mut Editor,
    b: BufferId,
    name: &str,
    range: &Range<Pos>,
) -> Result<(Arc<str>, Vec<Arc<str>>), CmdError> {
    ed.flush(b);
    let buffer = ed
        .buffers
        .get_mut(b)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let regions = buffer.ext.remove::<EvaluatedRegions>().unwrap_or_default().0;
    let anchors = buffer.anchors();
    let (overlapped, mut kept): (Vec<_>, Vec<_>) = regions
        .into_iter()
        .partition(|r| r.range(anchors).is_some_and(|text| overlaps(&text, range)));
    let mut units = overlapped.into_iter().map(|r| r.unit);
    let unit = units.next().unwrap_or_else(|| {
        let named = &mut ed.ext.get_or_default::<RegionUnits>().0;
        *named += 1;
        Arc::from(region_unit(name, *named))
    });
    let replaced = units.collect();
    let anchors = buffer.derived().anchors;
    kept.push(EvaluatedRegion {
        start: anchors.hold(range.start, Gravity::Right),
        end: anchors.hold(range.end, Gravity::Left),
        unit: Arc::clone(&unit),
    });
    buffer.ext.insert(EvaluatedRegions(kept));
    Ok((unit, replaced))
}

/// The unit [`claim`] would give `range` of buffer `b` now, claiming nothing.
fn unit_for(ed: &mut Editor, b: BufferId, name: &str, range: &Range<Pos>) -> Arc<str> {
    ed.flush(b);
    let oldest = ed.buffers.get(b).and_then(|buffer| {
        let anchors = buffer.anchors();
        let regions = buffer.ext.get::<EvaluatedRegions>()?;
        regions
            .0
            .iter()
            .find(|r| r.range(anchors).is_some_and(|text| overlaps(&text, range)))
            .map(|r| Arc::clone(&r.unit))
    });
    oldest.unwrap_or_else(|| {
        let next = ed.ext.get::<RegionUnits>().map_or(0, |n| n.0) + 1;
        Arc::from(region_unit(name, next))
    })
}

fn forget_regions(ed: &mut Editor, b: BufferId) -> Vec<Arc<str>> {
    ed.buffers
        .get_mut(b)
        .and_then(|buffer| buffer.ext.remove::<EvaluatedRegions>())
        .map_or_else(Vec::new, |regions| {
            regions.0.into_iter().map(|r| r.unit).collect()
        })
}

struct Region {
    buffer: BufferId,
    range: Range<Pos>,
    name: Arc<str>,
    code: String,
}

fn region(ed: &mut Editor, b: BufferId, range: Range<Pos>) -> Result<Region, CmdError> {
    let (text, name) = buffer_text(ed, b)?;
    let code = padded(&text.slice(range.clone()).to_string(), text.line_of(range.start));
    Ok(Region {
        buffer: b,
        range,
        name,
        code,
    })
}

/// On syntax errors let the host report the failure without claiming any regions.
fn evaluate_region(core: &AsyncCx, region: Region) -> Result<Value, CmdError> {
    let unit = core.update(|cx| unit_for(cx.editor(), region.buffer, &region.name, &region.range))?;
    if !compiles(core, &format!("return {}", region.code))? && !compiles(core, &region.code)? {
        let refused = Chunk {
            unit: unit.to_string(),
            source: region.code,
        };
        return evaluate(core, &refused);
    }
    let (unit, replaced) =
        core.update(|cx| claim(cx.editor(), region.buffer, &region.name, &region.range))??;
    let chunk = Chunk {
        source: as_expression(&unit, &region.code),
        unit: unit.to_string(),
    };
    replace_and_evaluate(core, &replaced, &chunk)
}

/// Rolls back what `units` registered when they were evaluated last, by evaluating nothing as each.
fn roll_back(core: &AsyncCx, units: &[Arc<str>]) -> Result<(), CmdError> {
    for unit in units {
        let nothing = Chunk {
            unit: unit.to_string(),
            source: String::new(),
        };
        evaluate(core, &nothing)?;
    }
    Ok(())
}

/// Run outside `update` so Lua can call back into the editor.
fn evaluate(core: &AsyncCx, chunk: &Chunk) -> Result<Value, CmdError> {
    host(core)?
        .eval(core, &chunk.unit, &chunk.source)
        .map_err(script_error)
}

fn replace_and_evaluate(core: &AsyncCx, replaced: &[Arc<str>], chunk: &Chunk) -> Result<Value, CmdError> {
    roll_back(core, replaced)?;
    evaluate(core, chunk)
}

fn compiles(core: &AsyncCx, source: &str) -> Result<bool, CmdError> {
    Ok(host(core)?.compiles(core, source))
}

fn host(core: &AsyncCx) -> Result<Rc<dyn ScriptHost>, CmdError> {
    core.read(|r| r.editor().reg.hooks.script_host.clone())?
        .ok_or_else(|| CmdError::failed(ErrorKind::Unsupported, &"no script runtime evaluates Lua"))
}

fn script_error(e: ScriptError) -> CmdError {
    match e {
        ScriptError::Raised {
            kind: ErrorKind::Quit,
            ..
        } => CmdError::Quit,
        ScriptError::Raised {
            kind: ErrorKind::User,
            message,
            ..
        } => CmdError::User(message),
        e => CmdError::from(e),
    }
}

// Hooks and evaluated Lua can both replace the file in the invoking window.
fn eval_target(ed: &mut Editor, inv: &Invocation) -> Result<BufferId, CmdError> {
    crate::stale::check_view(ed, inv)?;
    ed.flush(inv.buffer);
    Ok(inv.buffer)
}

fn show(cx: &mut Cx<'_>, inv: &Invocation, value: &Value) -> CmdResult {
    let shown = value_text(value);
    if !inv.prefix.is_given() || inv.prefix == Prefix::Minus {
        cx.editor().message(shown);
        return Ok(());
    }
    let ed = cx.editor();
    let b = eval_target(ed, inv)?;
    let at = ed.views[inv.view].sels.primary().head;
    cx.edit(b)
        .and_then(|mut tx| tx.insert(at, &shown))
        .map_err(|e| CmdError::user(e.to_string()))?;
    let ed = cx.editor();
    ed.flush(b);
    let sels = &mut ed.views[inv.view].sels;
    let i = sels.primary_index();
    let mark = sels.primary().mark;
    sels.set(
        i,
        Selection {
            head: at + shown.len(),
            mark,
            goal: None,
        },
    );
    Ok(())
}

fn eval_buffer(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (chunk, b) = core.update(|cx| {
            let ed = cx.editor();
            let b = eval_target(ed, &inv)?;
            Ok::<_, CmdError>((buffer_chunk(ed, b)?, b))
        })??;
        if !compiles(&core, &chunk.source)? {
            // The host refuses it and reports the error.
            return evaluate(&core, &chunk).map(drop);
        }
        let replaced = core.update(|cx| forget_regions(cx.editor(), b))?;
        replace_and_evaluate(&core, &replaced, &chunk).map(drop)
    })
}

fn eval_region(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let planned = core.update(|cx| {
            let ed = cx.editor();
            let b = eval_target(ed, &inv)?;
            let range = ops::region_or_mark(ed.views[inv.view].sels.primary())?;
            if range.is_empty() {
                return Ok(None);
            }
            region(ed, b, range).map(Some)
        })??;
        let Some(region) = planned else {
            return Ok(());
        };
        evaluate_region(&core, region).map(drop)
    })
}

fn eval_last(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let region = core.update(|cx| {
            let ed = cx.editor();
            let b = eval_target(ed, &inv)?;
            let (text, _) = buffer_text(ed, b)?;
            let range = last_code(&text, ed.views[inv.view].sels.primary().head);
            if range.is_empty() {
                return Err(CmdError::user("No Lua code before point"));
            }
            region(ed, b, range)
        })??;
        let value = evaluate_region(&core, region)?;
        core.update(|cx| show(cx, &inv, &value))?
    })
}

fn eval_expression(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let Some(ArgValue::Text(code)) = args.get(0).cloned() else {
            return Err(CmdError::user("No expression"));
        };
        if code.trim().is_empty() {
            return Err(CmdError::user("End of file during parsing"));
        }
        core.read(|r| crate::stale::check_view(r.editor(), &inv))??;
        let unit = expression_unit(&code);
        let chunk = Chunk {
            source: as_expression(&unit, &code),
            unit,
        };
        let value = evaluate(&core, &chunk)?;
        core.update(|cx| show(cx, &inv, &value))?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "lua.eval_buffer",
        "Evaluate the buffer as Lua, replacing what its last evaluation registered.",
        Handler::Async(eval_buffer),
    ))?;
    reg.command(CommandDef::anywhere(
        "lua.eval_region",
        "Evaluate the text between mark and point as Lua, replacing its last evaluation.",
        Handler::Async(eval_region),
    ))?;
    reg.command(CommandDef::anywhere(
        "lua.eval_last",
        "Evaluate the Lua statement before point and show its value.",
        Handler::Async(eval_last),
    ))?;
    reg.command(CommandDef {
        args: Arc::from([ArgSpec::Text {
            prompt: Arc::from(EXPRESSION_PROMPT),
            history: Some(Arc::from(EXPRESSION_HISTORY)),
            initial: Initial::Empty,
        }]),
        ..CommandDef::anywhere(
            "lua.eval_expression",
            "Read a Lua expression or statements, evaluate them and show the value.",
            Handler::Async(eval_expression),
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_before(source: &str) -> &str {
        let text = Text::from(source);
        let range = last_code(&text, text.len());
        &source[range]
    }

    #[test]
    fn long_strings_pick_a_level_their_text_cannot_close() {
        assert_eq!(long_string("a"), "[[\na]]");
        assert_eq!(long_string("t[[1]]"), "[=[\nt[[1]]]=]");
        assert_eq!(
            long_string("x]"),
            "[=[\nx]]=]",
            "a trailing bracket would close early"
        );
        assert_eq!(long_string("]=]"), "[==[\n]=]]==]");
    }

    #[test]
    fn the_code_before_point_is_the_statement_it_ends() {
        for (source, expected) in [
            ("x = 1\ny = x + 1", "y = x + 1"),
            ("x = 1\n\n  ned.foo()  \n\n", "  ned.foo()"),
            (
                "a()\nned.keymap.set(\"global\", \"<f5>\", function()\n  print(1)\nend)",
                "ned.keymap.set(\"global\", \"<f5>\", function()\n  print(1)\nend)",
            ),
            (
                "local M = {}\nfunction M.f()\n  if x then\n    return 1\n  end\nend",
                "function M.f()\n  if x then\n    return 1\n  end\nend",
            ),
            ("t = {\n  'a',\n  \"b\",\n}", "t = {\n  'a',\n  \"b\",\n}"),
            ("if true then\n  answer = 42", "  answer = 42"),
            ("ned.keymap.set(\"global\",\n  \"<f5>\"", "  \"<f5>\""),
            (
                "ned.on(\"x\", function()\n  local n = 1\n  print(n)",
                "  print(n)",
            ),
            (
                "function f()\n  if x then\n    y()\n  end",
                "  if x then\n    y()\n  end",
            ),
            ("x = 1)\ny = 2", "y = 2"),
            ("x = \"(\"\ny = 1", "y = 1"),
            ("x = 1 -- (do\ny = 2", "y = 2"),
            ("--[[ (\nfunction ]]\nz = 3", "z = 3"),
            ("s = [==[\n(\n]==]\nw = 4", "w = 4"),
            ("q = 'it\\'s ('\nv = 5", "v = 5"),
            (
                "repeat\n  n = n + 1\nuntil n > 3",
                "repeat\n  n = n + 1\nuntil n > 3",
            ),
            ("  \n\n", ""),
            ("", ""),
        ] {
            assert_eq!(code_before(source), expected, "{source:?}");
        }
    }

    #[test]
    fn eval_last_never_executes_the_tail_of_an_oversized_line() {
        let source = format!("{}123", "a".repeat(SCAN_LIMIT));
        let text = Text::from(source.as_str());
        assert!(last_code(&text, text.len()).is_empty());
        let text = Text::from(format!("{source}\n42").as_str());
        assert_eq!(last_code(&text, text.len()), text.len() - 2..text.len());
    }
}
