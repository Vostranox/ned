// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Whitespace marks and cleanup. Save waits for `buffer.pre_save` before taking its snapshot.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, KeymapId, ModeId, Pos, UnitId, Version, ViewId};
use ned_core::buffer::{Buffer, Role};
use ned_core::command::{Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::edit::prepare_on_pool;
use ned_core::edit::prepared::try_prepare_on_pool;
use ned_core::editor::Editor;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::hooks::HookErrors;
use ned_core::event::kinds::EventKind;
use ned_core::mode::activate::set_minor;
use ned_core::mode::def::{Detect, ModeDef, ModeKind, ModePredicate, derived_p};
use ned_core::option::opt;
use ned_core::proposal::ReviewSave;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use ned_text::{ChangeSet, SelectionSet, Text};
use smallvec::SmallVec;

use crate::insert::edit_error;
use crate::tabify::{region_plan, regions_or_buffer};

pub const WHITESPACE_MODE: &str = ned_core::redisplay::view::WHITESPACE_MODE;
pub const LIGHTER: &str = " ws";

const UNMARKED_MODES: [&str; 4] = ["page", "diff", "git-page", "dir"];
const DEFAULT_TRIM_SKIP: [&str; 1] = ["markdown"];
const FINAL_NEWLINE_MODES: [&str; 2] = ["text", "code"];

ned_core::declare_options! {
    /// Whether a save removes trailing blanks and blank lines at the end; never in the modes of
    /// `whitespace.trim_skip_modes`.
    pub TRIM_ON_SAVE: bool = "whitespace.trim_on_save", default true,
        scopes GLOBAL | MODE | BUFFER, flags SAFE;
    /// Major modes that keep trailing blanks and blank lines at the end during cleanup or save.
    /// Derived modes keep them too. The default is Markdown, where two trailing spaces are a hard
    /// line break. Use `{}` to trim in every mode.
    pub TRIM_SKIP_MODES: Vec<Arc<str>> = "whitespace.trim_skip_modes",
        default DEFAULT_TRIM_SKIP.iter().map(|m| Arc::from(*m)).collect(), scopes GLOBAL, flags SAFE | PERSIST,
        type ned_core::option::OptType::List(Box::new(ned_core::option::OptType::Mode)), example vec![Arc::from("markdown"), Arc::from("org")];
    /// Whether cleanup or save adds a missing final line break in text and programming modes.
    /// A file of unknown type gets no added line break.
    pub FINAL_NEWLINE: bool = "whitespace.final_newline", default true,
        scopes GLOBAL | MODE | BUFFER, flags SAFE;
}

pub(crate) fn derives(ed: &Editor, b: BufferId, name: &str) -> bool {
    let (Some(buffer), Some(mode)) = (ed.buffers.get(b), ed.reg.modes.id(name)) else {
        return false;
    };
    derived_p(&ed.reg.modes, buffer.major, mode)
}

fn marked(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Bool(false));
    };
    let ed = cx.editor();
    let Some(buffer) = ed.buffers.get(*b) else {
        return Ok(Value::Bool(false));
    };
    let text = matches!(buffer.props.role, Role::File | Role::Scratch);
    let mode = !UNMARKED_MODES.iter().any(|m| derives(ed, *b, m));
    Ok(Value::Bool(text && mode))
}

fn toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let mode = ed
        .reg
        .modes
        .id(WHITESPACE_MODE)
        .ok_or_else(|| CmdError::user("No whitespace mode"))?;
    let on = ed
        .buffers
        .get(inv.buffer)
        .is_some_and(|b| b.minors.contains(&mode));
    set_minor(cx, inv.buffer, mode, !on, HookErrors::Report)?;
    Ok(())
}

/// Returns clean-up edits in descending order of position so they can be applied in turn.
pub fn cleanup(
    text: &Text,
    trim: bool,
    final_newline: Option<&'static str>,
) -> Vec<(Range<Pos>, &'static str)> {
    cleanup_range(
        text,
        0..text.len(),
        Trim::new(trim, final_newline.unwrap_or("\n")),
        final_newline,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trim {
    Off,
    Lines,
    Cr,
}

impl Trim {
    fn new(enabled: bool, eol: &str) -> Self {
        if !enabled {
            Self::Off
        } else if eol == "\r" {
            Self::Cr
        } else {
            Self::Lines
        }
    }
}

fn cleanup_range(
    text: &Text,
    range: Range<Pos>,
    trim: Trim,
    final_newline: Option<&'static str>,
) -> Vec<(Range<Pos>, &'static str)> {
    let len = text.len();
    let at_eof = range.end == len;
    let keep = if trim != Trim::Off && at_eof {
        final_line_end(text, trim)
    } else {
        len
    };
    let end = range.end.min(keep);
    let mut blanks = if trim != Trim::Off && range.start < end {
        trailing_blank_ranges(text, range.start..end, trim)
    } else {
        Vec::new()
    };
    if keep < len {
        let mut from = keep.max(range.start);
        // Preserve the whole CRLF if the region starts between its bytes.
        if from < len && text.rope().byte(from) == b'\n' && text.rope().byte(from - 1) == b'\r' {
            from += 1;
        }
        if from < len {
            blanks.push(from..len);
        }
    }

    let mut edits = Vec::new();
    let mut remaining = len;
    for blank in blanks.into_iter().rev() {
        if blank.end == remaining {
            remaining = blank.start;
        }
        edits.push((blank, ""));
    }
    if at_eof
        && remaining > 0
        && let Some(eol) = final_newline
    {
        let last = text.rope().byte(remaining - 1);
        if last != b'\n' && !(last == b'\r' && eol == "\r") {
            edits.insert(0, (len..len, eol));
        }
    }
    edits
}

/// The start of the line after the last nonblank byte, preserving its line break if present.
fn final_line_end(text: &Text, trim: Trim) -> Pos {
    let mut end = text.len();
    let rope = text.rope();
    while end > 0 {
        match rope.byte(end - 1) {
            b' ' | b'\t' => end -= 1,
            b'\n' => {
                end -= 1;
                if end > 0 && rope.byte(end - 1) == b'\r' {
                    end -= 1;
                }
            }
            b'\r' if trim == Trim::Cr => end -= 1,
            _ => break,
        }
    }
    if trim == Trim::Cr {
        while end < text.len() && matches!(rope.byte(end), b' ' | b'\t') {
            end += 1;
        }
        if end < text.len() && rope.byte(end) == b'\r' {
            end += 1;
        }
        if end < text.len() && rope.byte(end) == b'\n' {
            end += 1;
        }
        return end;
    }
    text.line_range(text.line_of(end).saturating_add(1)).start
}

fn trailing_blank_ranges(text: &Text, range: Range<Pos>, trim: Trim) -> Vec<Range<Pos>> {
    let mut ranges = Vec::new();
    let rope = text.rope();
    let blank_run = |line_end: Pos| -> Range<Pos> {
        let mut start = line_end;
        while start > range.start && matches!(rope.byte(start - 1), b' ' | b'\t') {
            start -= 1;
        }
        start..line_end
    };
    let mut last_end = text.line_range(text.line_of(range.end - 1)).end;
    if trim == Trim::Cr && range.end < last_end {
        let mut at = range.end;
        while at < last_end && matches!(rope.byte(at), b' ' | b'\t') {
            at += 1;
        }
        if at < last_end && rope.byte(at) == b'\r' {
            last_end = at;
        }
    }
    let end = range.end.min(last_end);
    if end <= range.start {
        return ranges;
    }
    let mut offset = range.start;
    for chunk in text.chunks(range.start..end) {
        let bytes = chunk.as_bytes();
        // The byte before a line break may be in the previous chunk.
        let byte_at = |p: Pos| p.checked_sub(offset).map_or_else(|| rope.byte(p), |i| bytes[i]);
        for i in memchr::memchr_iter(if trim == Trim::Cr { b'\r' } else { b'\n' }, bytes) {
            let at = offset + i;
            let line_end = if trim != Trim::Cr && at > 0 && byte_at(at - 1) == b'\r' {
                at - 1
            } else {
                at
            };
            if line_end > range.start && matches!(byte_at(line_end - 1), b' ' | b'\t') {
                ranges.push(blank_run(line_end));
            }
        }
        offset += bytes.len();
    }
    // The region may end in the middle of a line, even inside its trailing blanks.
    if matches!(rope.byte(end - 1), b' ' | b'\t') {
        let start = blank_run(last_end).start;
        if start < end {
            ranges.push(start..end);
        }
    }
    ranges
}

pub(crate) fn skip_trim(ed: &Editor, b: BufferId, view: ViewId) -> bool {
    opt(ed, TRIM_SKIP_MODES, b, view)
        .iter()
        .any(|m| derives(ed, b, m))
}

fn cleanup_options(ed: &Editor, buffer: &Buffer, view: ViewId, trim: bool) -> (Trim, Option<&'static str>) {
    let b = buffer.id;
    let trim = trim && !skip_trim(ed, b, view);
    let eol = buffer.form().text_eol().line_break();
    let final_newline = (opt(ed, FINAL_NEWLINE, b, view)
        && FINAL_NEWLINE_MODES.iter().any(|m| derives(ed, b, m))
        && !ned_core::mode::detect::plain_fallback(ed, b))
    .then_some(eol);
    (Trim::new(trim, eol), final_newline)
}

fn save_plan(ed: &Editor, b: BufferId) -> Option<(Trim, Option<&'static str>, Version)> {
    let view = ed.view_showing(b).unwrap_or_default();
    let buffer = ed.buffers.get(b)?;
    if buffer
        .ext
        .get::<ReviewSave>()
        .is_some_and(|save| save.0.strong_count() != 0)
    {
        return None;
    }
    let (trim, final_newline) = cleanup_options(ed, buffer, view, opt(ed, TRIM_ON_SAVE, b, view));
    Some((trim, final_newline, buffer.version()))
}

fn before_save(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    ed.flush(b);
    let (Some((trim, final_newline, _)), Some(buffer)) = (save_plan(ed, b), ed.buffers.get(b)) else {
        return Ok(Value::Nil);
    };
    let text = buffer.text();
    let changes = cleanup_change(text, std::iter::once(0..text.len()), trim, final_newline);
    if changes.is_empty() {
        return Ok(Value::Nil);
    }
    ned_core::edit::readonly::user_changes(ed, b, &changes).map_err(edit_error)?;
    let mut tx = cx.edit(b).map_err(edit_error)?;
    for edit in changes.edits().iter().rev() {
        tx.replace(edit.at.clone(), &edit.text).map_err(edit_error)?;
    }
    Ok(Value::Nil)
}

/// Regions must be sorted and disjoint. The change builder needs edits in ascending order.
fn cleanup_change(
    text: &Text,
    regions: impl IntoIterator<Item = Range<Pos>>,
    trim: Trim,
    final_newline: Option<&'static str>,
) -> ChangeSet {
    let mut builder = ChangeSet::builder(text.len());
    for region in regions {
        for (range, with) in cleanup_range(text, region, trim, final_newline).into_iter().rev() {
            builder.replace(range, with);
        }
    }
    builder.build()
}

struct CleanUpBeforeSave;

impl ScriptFn for CleanUpBeforeSave {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        core.update(|cx| before_save(cx, &args))
            .map_err(|_| ScriptError::Reentrant {
                origin: self.origin(),
            })?
            .map_err(|err| err.into_script(core.interrupt_key()))
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        let core = core.clone();
        Box::pin(async move {
            clean_up(&core, &args, &cancel)
                .await
                .map_err(|err| err.into_script(core.interrupt_key()))
        })
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc {
            file: Arc::from("ned-edit whitespace clean-up"),
            line: 0,
        }
    }
}

/// Recompute on the pool if an edit invalidated the prepared change.
async fn clean_up(core: &AsyncCx, args: &[Value], cancel: &CancelToken) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    loop {
        cancel.check()?;
        let plan = core.update(|cx| {
            // An earlier hook can have uncommitted edits at the same version.
            ned_core::edit::commit::commit_buffer(cx, b);
            save_plan(cx.editor(), b)
        })?;
        let Some((trim, final_newline, version)) = plan else {
            return Ok(Value::Nil);
        };
        let build =
            move |text: &Text| cleanup_change(text, std::iter::once(0..text.len()), trim, final_newline);
        let prepared = prepare_on_pool(core, b, version, build, cancel).await?;
        match core.update(|cx| ned_core::files::save::stage_cleanup(cx, b, prepared))? {
            Ok(()) => return Ok(Value::Nil),
            Err(ned_core::edit::EditError::Stale) => {}
            Err(err) => return Err(edit_error(err)),
        }
    }
}

fn cleanup_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let CommandPlan {
            sels,
            tab,
            trim,
            final_newline,
            version,
        } = core.update(|cx| command_plan(cx.editor(), &inv))??;
        let build = move |text: &Text, cancel: &CancelToken| {
            let regions = regions_or_buffer(&sels, text, tab, cancel);
            let changes = cleanup_change(text, regions, trim, final_newline);
            cancel.check()?;
            Ok(changes)
        };
        let prepared = try_prepare_on_pool(&core, inv.buffer, version, build, &inv.cancel).await?;
        core.update(|cx| {
            let empty = prepared.changes.is_empty();
            crate::stale::apply_user_change(cx, inv.buffer, prepared, ned_core::edit::prepared::changed)?;
            if empty && inv.origin.is_interactive() {
                cx.editor().message("No whitespace to clean up");
            }
            Ok(())
        })?
    })
}

struct CommandPlan {
    sels: SelectionSet,
    tab: u32,
    trim: Trim,
    final_newline: Option<&'static str>,
    version: Version,
}

fn command_plan(ed: &mut Editor, inv: &Invocation) -> Result<CommandPlan, CmdError> {
    let (sels, version, tab) = region_plan(ed, inv)?;
    let buffer = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(ned_core::edit::prepared::changed)?;
    let (trim, final_newline) = cleanup_options(ed, buffer, inv.view, true);
    Ok(CommandPlan {
        sels,
        tab,
        trim,
        final_newline,
        version,
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(WHITESPACE_MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from(LIGHTER)),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: Some(ModePredicate::Script(Callback::Rust(Rc::new(marked)))),
        owner: UnitId::default(),
        doc: Arc::from("Show spaces, tabs and trailing blanks."),
    })?;
    reg.command(CommandDef::anywhere(
        "whitespace.toggle",
        "Show or hide spaces, tabs and trailing blanks in the buffer.",
        Handler::Sync(toggle),
    ))?;
    reg.command(
        CommandDef::anywhere(
            "whitespace.cleanup",
            "Trim trailing whitespace in the active region, else the whole buffer, as a save does. A region \
             that reaches the end of the buffer also loses extra blank lines and gains a missing final \
             newline in text and programming modes. Modes in `whitespace.trim_skip_modes` keep their \
             blanks; `whitespace.final_newline` turns the newline off.",
            Handler::Async(cleanup_command),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE),
    )?;
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferPreSave,
        // Plan cleanup on the text produced by formatters and other hooks.
        priority: i16::MIN,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Script(Rc::new(CleanUpBeforeSave)),
        owner: reg.unit(),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_preserve_line_endings_and_trim_only_as_requested() {
        for (source, trim, eol, expected) in [
            ("foo   \nbar\t\n\n\n", true, Some("\n"), "foo\nbar\n"),
            ("foo", true, Some("\n"), "foo\n"),
            ("\n\nfoo  ", true, Some("\n"), "\n\nfoo\n"),
            ("a  \nb", false, Some("\n"), "a  \nb\n"),
            ("a  \n", true, None, "a\n"),
            ("", true, Some("\n"), ""),
            ("x\r\n\r\n", true, Some("\n"), "x\r\n"),
            ("foo\n  ", true, Some("\n"), "foo\n"),
            ("foo\n\n  ", true, Some("\n"), "foo\n"),
            (
                "def f():\n    return 1\n    ",
                true,
                Some("\n"),
                "def f():\n    return 1\n",
            ),
            ("a  \rb\t\r \r", true, Some("\r"), "a\rb\r"),
            ("a  \rb\r\r", true, Some("\n"), "a  \rb\r\r\n"),
            ("a\r\nb", true, Some("\r\n"), "a\r\nb\r\n"),
            ("a  \r\nb  ", true, Some("\r\n"), "a\r\nb\r\n"),
            ("a\rb\r", true, Some("\r"), "a\rb\r"),
        ] {
            let mut text = Text::from(source);
            let mut saved = source.to_owned();
            for (range, with) in cleanup(&text, trim, eol) {
                saved.replace_range(range, with);
            }
            assert_eq!(saved, expected, "{source:?}");
            cleanup_change(
                &text,
                std::iter::once(0..text.len()),
                Trim::new(trim, eol.unwrap_or("\n")),
                eol,
            )
            .apply(&mut text);
            assert_eq!(text.slice(0..text.len()).to_string(), expected, "{source:?}");
        }
    }

    #[test]
    fn a_region_that_reaches_eof_uses_the_files_line_ending() {
        for (source, start, expected) in [
            ("keep  \r\ntrim  ", 8, "keep  \r\ntrim\r\n"),
            ("one\r\n\r\n\r\n", 5, "one\r\n"),
            ("one\r\n\r\n\r\n", 6, "one\r\n\r\n"),
            ("one\r\n   ", 6, "one\r\n \r\n"),
        ] {
            let text = Text::from(source);
            let mut out = source.to_owned();
            for (range, with) in cleanup_range(&text, start..text.len(), Trim::Lines, Some("\r\n")) {
                out.replace_range(range, with);
            }
            assert_eq!(out, expected);
        }
    }
}
