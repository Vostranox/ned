// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `man.open` displays manual pages. The page patterns are
//! ported from GNU Emacs's lisp/man.el (Emacs 32.0.50, GPL-3.0-or-later;
//! docs/legal/THIRD_PARTY.d/editor-ports.md).

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, ErrorKind, FaceId, ItemKey, ModeId, Pos, Prio, TimerId, ViewId};
use ned_complete::pickers::symbols::{SymbolsSource, define_symbols_source};
use ned_complete::session::{PickerContext, PickerDef, SessionSpec, define_picker};
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};
use ned_core::buffer::{BufferKind, BufferProvider, BufferSpec, Refresh};
use ned_core::command::StaticPlace;
use ned_core::command::args::{ArgSpec, ArgValue, Args, SourceSpec};
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::event::{EventKind, Scope};
use ned_core::face::{FaceSpec, ensure_face};
use ned_core::list::{FileRef, Item, ItemKind, ListBehavior, LocPos, Target, Visit, define_behavior};
use ned_core::mode::activate::set_major;
use ned_core::mode::{ModeDef, ModeKind};
use ned_core::option::{OptType, OrFalse, opt};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::Handle;
use ned_core::view::pointer::MouseButton;
use ned_core::view::{DisplayAction, DisplayParams, buffer_dir, display_buffer};
use ned_core::{AsyncCx, Callback, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, Value};
use ned_proc::spec::Capture;
use ned_proc::{ChildContext, JobError, JobIo, JobSpec, KillPolicy, Owner, Session};
use ned_text::{Selection, SpanKeys, SpanPatch, SpanProps};
use smallvec::smallvec;

use crate::file_at_point::around;
use crate::util::{run_at, subscription, symbol_char};

ned_core::declare_options! {
    /// The man program. A path (`~` is your home directory), or a name looked up in `PATH`
    /// (`env.path_prepend` included). `man.open` runs it for a page (`man 3 printf`) and for the pages its
    /// prompt completes (`man -k ^`); `man` when empty. A change applies to the pages formatted from then on.
    pub PROGRAM: Arc<str> = "man.program", default Arc::from("man"), scopes GLOBAL,
        example Arc::from("/usr/local/bin/man"), apply ned_core::exec::program_applier("man");
    /// The widest a man page is formatted, in columns. A page is formatted for the width of the window that
    /// shows it (`MANWIDTH`), at most this many columns; false formats it for the whole window however wide.
    /// `buffer.revert` (`u`) formats a page again for its window, as a window that changes its width does a
    /// second after the change.
    pub WIDTH_MAX: OrFalse<u32> = "man.width_max", default OrFalse::Value(80), scopes GLOBAL,
        type OptType::OrFalse(Box::new(OptType::Int { min: 10, max: 10_000 })), example OrFalse::Value(100);
}

pub const MODE: &str = "manual-page";

const KIND: &str = "man";

pub const BOLD_FACE: &str = "man-bold";

pub const UNDERLINE_FACE: &str = "man-underline";

const REFERENCE_FACE: &str = "link";

const PAGES: &str = "man-pages";

const HISTORY: &str = "man";

/// `man` output past this byte limit is truncated.
const OUTPUT_LIMIT: usize = 64 << 20;

/// Large pages such as bash(1) have thousands of runs. Batch them to keep updates short.
const FACES_PER_UPDATE: usize = 1024;

/// The width a page is formatted for when no window shows it.
const DEFAULT_WIDTH: u32 = 80;

const SEE_ALSO: [&str; 11] = [
    "SEE ALSO",
    "VOIR AUSSI",
    "SIEHE AUCH",
    "VÉASE TAMBIÉN",
    "VEJA TAMBÉM",
    "VEDERE ANCHE",
    "ZOBACZ TAKŻE",
    "İLGİLİ BELGELER",
    "参照",
    "参见 SEE ALSO",
    "參見 SEE ALSO",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Bold,
    /// Both italic (SGR 3) and underline (SGR 4) use this face.
    Underline,
    Reference,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Plain,
    Styled(Style),
    /// `_` struck over `_` takes the style of the character after it.
    AsNext,
}

#[derive(Clone, Copy, Debug, Default)]
struct Sgr {
    bold: bool,
    underline: bool,
}

impl Sgr {
    fn apply(&mut self, params: &str) {
        for param in params.split(';') {
            match param {
                "" | "0" => *self = Sgr::default(),
                "1" => self.bold = true,
                "22" => self.bold = false,
                "3" | "4" => self.underline = true,
                "23" | "24" => self.underline = false,
                _ => {}
            }
        }
    }

    fn mark(self) -> Mark {
        match (self.bold, self.underline) {
            (true, _) => Mark::Styled(Style::Bold),
            (false, true) => Mark::Styled(Style::Underline),
            (false, false) => Mark::Plain,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Rendered {
    text: String,
    styled: Vec<(Range<usize>, Style)>,
}

/// `X^HX` prints bold X and `_^HX` underlines X, where `^H` is a backspace.
/// `+` over `o` represents a bullet, and `-` over a vertical bar represents a corner.
fn strike(output: &str, cancel: &CancelToken) -> Vec<(char, Mark)> {
    let mut out: Vec<(char, Mark)> = Vec::with_capacity(output.len());
    let mut sgr = Sgr::default();
    let mut chars = output.chars().peekable();
    while let Some(c) = chars.next() {
        if out.len().is_multiple_of(4096) && cancel.is_cancelled() {
            return Vec::new();
        }
        match c {
            '\u{8}' => {
                let mut wide = 1;
                while chars.next_if_eq(&'\u{8}').is_some() {
                    wide += 1;
                }
                let Some(next) = chars.next() else { break };
                overstrike(&mut out, &mut chars, wide, next);
            }
            '\u{1b}' => escape(&mut chars, &mut sgr),
            _ => out.push((c, sgr.mark())),
        }
    }
    out
}

fn overstrike(
    out: &mut Vec<(char, Mark)>,
    rest: &mut std::iter::Peekable<std::str::Chars<'_>>,
    wide: usize,
    next: char,
) {
    let Some(&(prev, mark)) = out.last() else {
        out.push((next, Mark::Plain));
        return;
    };
    let struck = match (prev, next) {
        ('_', '_') => ('_', Mark::AsNext),
        ('_', _) => {
            // A wide character underlined: one underscore per column, all struck at once.
            for _ in 1..wide {
                if out.len() > 1 && out[out.len() - 2].0 == '_' {
                    out.remove(out.len() - 2);
                }
            }
            (next, Mark::Styled(Style::Underline))
        }
        (_, '_') => {
            for _ in 1..wide {
                rest.next_if_eq(&'_');
            }
            (prev, Mark::Styled(Style::Underline))
        }
        _ if prev == next => (prev, Mark::Styled(Style::Bold)),
        ('+', 'o') | ('o', '+') => ('o', Mark::Styled(Style::Bold)),
        ('-' | '|', '-' | '|') => ('+', Mark::Styled(Style::Bold)),
        // In groff's condensed headers the new character wins and keeps any explicit style.
        _ => (next, if mark == Mark::AsNext { Mark::Plain } else { mark }),
    };
    if let Some(last) = out.last_mut() {
        *last = struck;
    }
}

/// After ESC, apply SGR styles and discard OSC hyperlinks through BEL or ESC `\`.
fn escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, sgr: &mut Sgr) {
    match chars.next() {
        Some('[') => {
            let mut params = String::new();
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    if c == 'm' {
                        sgr.apply(&params);
                    }
                    return;
                }
                params.push(c);
            }
        }
        Some(']') => {
            while let Some(c) = chars.next() {
                if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn render(output: &str, cancel: &CancelToken) -> Rendered {
    let marked = strike(output, cancel);
    let mut rendered = Rendered {
        text: String::with_capacity(marked.len()),
        styled: Vec::new(),
    };
    let mut after = Mark::Plain;
    let marks: Vec<Mark> = marked
        .iter()
        .rev()
        .map(|&(_, mark)| {
            if mark != Mark::AsNext {
                after = mark;
            }
            after
        })
        .collect();
    for (&(c, _), &mark) in marked.iter().zip(marks.iter().rev()) {
        if rendered.text.len().is_multiple_of(4096) && cancel.is_cancelled() {
            return Rendered::default();
        }
        let start = rendered.text.len();
        rendered.text.push(c);
        let Mark::Styled(style) = mark else { continue };
        let end = rendered.text.len();
        match rendered.styled.last_mut() {
            Some((run, s)) if *s == style && run.end == start => run.end = end,
            _ => rendered.styled.push((start..end, style)),
        }
    }
    rendered
}

fn is_heading(line: &str) -> bool {
    let mut chars = line.chars();
    chars.next().is_some_and(char::is_uppercase)
        && line.chars().count() >= 2
        && chars.all(|c| c.is_uppercase() || c.is_ascii_digit() || matches!(c, ' ' | '/' | '-'))
}

fn is_section(section: &str) -> bool {
    let mut chars = section.chars();
    match chars.next() {
        Some(first) if first.is_ascii_digit() => chars.all(|c| c.is_ascii_alphanumeric() || c == '+'),
        Some('L' | 'N' | 'l' | 'n') => chars.next().is_none(),
        _ => false,
    }
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '+' | '\u{ad}')
}

/// Ranges include whitespace before `(` that the reference text omits.
fn references(line: &str) -> Vec<(Range<usize>, String)> {
    let mut found = Vec::new();
    for (open, _) in line.match_indices('(') {
        let Some(len) = line[open + 1..].find(')') else {
            break;
        };
        let section = &line[open + 1..open + 1 + len];
        if !is_section(section) {
            continue;
        }
        let before = line[..open].trim_end_matches([' ', '\t']);
        let start = before
            .char_indices()
            .rev()
            .take_while(|&(_, c)| is_name_char(c))
            .last()
            .map_or(before.len(), |(i, _)| i);
        let name = before[start..].trim_start_matches(['.', ':']);
        if name.is_empty() {
            continue;
        }
        let start = before.len() - name.len();
        found.push((start..open + len + 2, format!("{name}({section})")));
    }
    found
}

fn entry_at(line: &str, col: usize) -> Option<String> {
    let col = col.min(line.len());
    if let Some((_, reference)) = references(line)
        .into_iter()
        .find(|(range, _)| range.start <= col && col <= range.end)
    {
        return Some(reference);
    }
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '+' | ':');
    let gap = |c: char| matches!(c, ' ' | '\t' | ',' | ';');
    let end_of = |from: usize| line[from..].find(|c| !word(c)).map_or(line.len(), |n| from + n);
    let start_of = |to: usize| {
        line[..to]
            .char_indices()
            .rev()
            .find(|&(_, c)| !word(c))
            .map_or(0, |(i, c)| i + c.len_utf8())
    };
    let (mut start, mut end) = (start_of(col), end_of(col));
    if start == end {
        let back = line[..col].trim_end_matches(gap).len();
        (start, end) = (start_of(back), back);
        if start == end {
            let ahead = line.len() - line[col..].trim_start_matches(gap).len();
            (start, end) = (ahead, end_of(ahead));
        }
    }
    let name = line[start..end].trim_end_matches(['-', '.', '_']);
    (!name.is_empty()).then(|| name.to_owned())
}

/// Translate a lone `printf(3)` to `3 printf`. Other input may contain `man` options.
fn translate(answer: &str) -> String {
    let answer = answer.split_whitespace().collect::<Vec<_>>().join(" ");
    match references(&answer).as_slice() {
        [(range, reference)] if *range == (0..answer.len()) => {
            let (name, section) = reference.split_once('(').unwrap_or((reference, ""));
            format!("{} {name}", section.trim_end_matches(')').to_lowercase())
        }
        _ => answer,
    }
}

fn page_of(args: &str) -> String {
    args.split_whitespace()
        .filter(|word| !word.starts_with('-'))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `man -k` can list several names per description and man-db puts a space before `(`.
fn listing(output: &str) -> Vec<(String, String)> {
    let mut pages = Vec::new();
    for line in output.lines() {
        let (names, description) = line.split_once(" - ").unwrap_or((line, ""));
        let names = names.trim_end();
        let (names, section) = match names.rfind(" (").or_else(|| names.rfind("\t(")) {
            Some(open) if names.ends_with(')') => (&names[..open], &names[open + 2..names.len() - 1]),
            _ => (names, ""),
        };
        for name in names.split(',').map(str::trim).filter(|name| !name.is_empty()) {
            let page = if name.ends_with(')') || section.is_empty() {
                name.to_owned()
            } else {
                format!("{name}({section})")
            };
            pages.push((page, description.trim().to_owned()));
        }
    }
    pages
}

fn candidates(output: &str, default: Option<&str>) -> Vec<Candidate> {
    let pages = listing(output);
    let default = default.filter(|d| !pages.iter().any(|(page, _)| page == d));
    default
        .map(Candidate::new)
        .into_iter()
        .chain(pages.into_iter().map(|(page, description)| {
            let candidate = Candidate::new(page);
            if description.is_empty() {
                candidate
            } else {
                candidate.with_annotation(description)
            }
        }))
        .collect()
}

fn width_for(cols: u32, max: Option<u32>) -> u32 {
    max.map_or(cols, |max| cols.min(max)).max(1)
}

#[derive(Debug, Default)]
struct Page {
    headings: Vec<(Pos, Arc<str>)>,
    see_also: Option<Pos>,
    references: Vec<Arc<str>>,
    last_section: Option<Arc<str>>,
    last_reference: Option<Arc<str>>,
    /// Assigned at launch, so only the newest request can fill and paint the page.
    generation: u64,
    columns: u32,
    /// Held by the format under way: a format that ends, or is dropped midway, lets it go.
    formatting: Weak<CancelToken>,
}

impl Drop for Page {
    fn drop(&mut self) {
        if let Some(running) = self.formatting.upgrade() {
            running.cancel();
        }
    }
}

impl Page {
    fn start(&mut self, cancel: &Arc<CancelToken>) -> u64 {
        if let Some(previous) = self.formatting.upgrade() {
            previous.cancel();
        }
        self.formatting = Arc::downgrade(cancel);
        self.generation += 1;
        self.generation
    }

    fn formatting(&self) -> bool {
        self.formatting.strong_count() > 0
    }
}

#[derive(Debug, Default)]
struct Formatted {
    text: String,
    /// Paint links last so they take precedence over bold and underline.
    faces: Vec<(Range<Pos>, Style)>,
    headings: Vec<(Pos, Arc<str>)>,
    see_also: Option<Pos>,
    buttons: Vec<(Range<Pos>, Arc<str>)>,
}

/// References come from SEE ALSO, excluding the last nonblank line to skip the footer (`LS(1)`).
/// In an `apropos` (`-k`) listing, all non-heading lines can contain references.
fn format_output(output: &str, apropos: bool, cancel: &CancelToken) -> Formatted {
    let Rendered { text, styled } = render(output, cancel);
    let mut formatted = Formatted::default();
    let footer = text.trim_end().rfind('\n').map_or(0, |n| n + 1);
    let mut in_see_also = false;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if cancel.is_cancelled() {
            return Formatted::default();
        }
        let text = line.trim_end_matches(['\n', '\r']);
        let heading = is_heading(text);
        let see_also = SEE_ALSO.iter().any(|h| text.starts_with(h));
        if heading {
            formatted.headings.push((at, Arc::from(text)));
        }
        if see_also && formatted.see_also.is_none() {
            formatted.see_also = Some(at);
        }
        if heading || see_also {
            in_see_also = see_also;
        } else if apropos || (in_see_also && at < footer) {
            formatted.buttons.extend(
                references(text)
                    .into_iter()
                    .map(|(range, reference)| (at + range.start..at + range.end, Arc::from(reference))),
            );
        }
        at += line.len();
    }
    let references = formatted
        .buttons
        .iter()
        .map(|(range, _)| (range.clone(), Style::Reference));
    formatted.faces = styled.into_iter().chain(references).collect();
    formatted.text = text;
    formatted
}

struct ManPage {
    args: Arc<str>,
    dir: PathBuf,
}

impl BufferProvider for ManPage {
    fn refresh(&self, core: AsyncCx, buf: BufferId, _why: Refresh) -> LocalBoxFuture<'static, CmdResult> {
        let (args, dir) = (Arc::clone(&self.args), self.dir.clone());
        Box::pin(async move { format(&core, buf, &args, dir).await })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Owned(format!("man {}", self.args))
    }
}

fn page(ed: &Editor, buf: BufferId) -> Option<&Page> {
    ed.buffers.get(buf)?.ext.get::<Page>()
}

fn page_here<'e>(ed: &'e Editor, inv: &Invocation) -> Result<&'e Page, CmdError> {
    page(ed, inv.buffer).ok_or_else(|| CmdError::user("Not in a man page"))
}

/// Only new buffers return a width for formatting.
fn page_buffer(cx: &mut Cx<'_>, args: &str, dir: PathBuf) -> Result<(BufferId, Option<u32>), CmdError> {
    let name = format!("Man {args}");
    if let Some(buf) = cx.editor().buffers.find(KIND, &name) {
        display_buffer(cx, buf, DisplayAction::Other, DisplayParams::PLAIN);
        return Ok((buf, None));
    }
    let mode = ned_core::mode::named(cx.editor(), MODE)
        .ok_or_else(|| CmdError::user("The manual-page mode is not defined"))?;
    let buf = cx
        .editor()
        .create_buffer(BufferSpec::new(&name, BufferKind::Special).tool(KIND));
    if let Some(b) = cx.editor().buffers.get_mut(buf) {
        b.dir.clone_from(&dir);
        b.provider = Some(Rc::new(ManPage {
            args: Arc::from(args),
            dir,
        }));
        b.ext.insert(Page::default());
    }
    // A change to the page's visible range can signal a resize.
    if let Some(&ManUnit(owner)) = cx.editor().ext.get::<ManUnit>() {
        let sub = subscription(
            owner,
            Scope::Buffer(buf),
            EventKind::ViewVisibleRange,
            window_changed,
        );
        cx.editor().subscribe(sub);
    }
    set_major(cx, buf, mode).map_err(|e| CmdError::user(e.to_string()))?;
    cx.emit(EventKind::BufferCreated, Some(buf), Vec::new());
    let shown = display_buffer(cx, buf, DisplayAction::Other, DisplayParams::PLAIN);
    Ok((buf, Some(width(cx, shown))))
}

fn width(cx: &mut Cx<'_>, view: Option<ViewId>) -> u32 {
    let metrics = cx.services().metrics.load();
    let ed = cx.editor();
    let cols = view
        .and_then(|v| ned_core::view::ops::body_grid(ed, v, &metrics))
        .map_or(DEFAULT_WIDTH, |(cols, _)| cols);
    let max = opt(ed, WIDTH_MAX, BufferId::default(), ViewId::default());
    width_for(cols, max.value().copied())
}

fn show(core: &AsyncCx, answer: &str, dir: PathBuf) -> CmdResult {
    let args = translate(answer);
    if args.is_empty() {
        return Err(CmdError::user("No man args given"));
    }
    let (buf, width) = core.update(|cx| page_buffer(cx, &args, dir.clone()))??;
    if let Some(width) = width {
        let task = core.clone();
        core.spawn(TaskScope::Detached, "man", async move {
            if let Err(err) = format_for(&task, buf, &args, dir, width).await {
                // This detached task has no caller to handle a failed attempt to borrow the editor.
                let _ = task.update(|cx| cx.editor().report_error("man", &err));
            }
        });
    }
    Ok(())
}

async fn format(core: &AsyncCx, buf: BufferId, args: &str, dir: PathBuf) -> CmdResult {
    let width = core.update(|cx| {
        let view = cx.editor().view_showing(buf);
        width(cx, view)
    })?;
    format_for(core, buf, args, dir, width).await
}

/// Close an empty page on failure, but keep the old text if a refresh fails.
async fn format_for(core: &AsyncCx, buf: BufferId, args: &str, dir: PathBuf, width: u32) -> CmdResult {
    let cancel = Arc::new(CancelToken::detached());
    let Some((generation, _work)) = core.update(|cx| {
        let page = cx.editor().buffers.get_mut(buf)?.ext.get_mut::<Page>()?;
        let generation = page.start(&cancel);
        let program = cx.services().jobs.program(OsStr::new("man"));
        let message = format!("Invoking {} {args} in the background", program.to_string_lossy());
        let work = ned_core::redisplay::modeline::WorkerActivity::begin(cx, message, Some("man.kill"));
        Some((generation, work))
    })?
    else {
        return Ok(());
    };
    let result = run_man(core, buf, args, dir, width, &cancel).await;
    let Some(formatted) = core.update(|cx| {
        let Some(current) = page(cx.editor(), buf).filter(|p| p.generation == generation) else {
            return Ok(None);
        };
        match result {
            Ok(formatted) => {
                fill(cx, buf, &formatted, width)?;
                // A resize during formatting may have skipped this page.
                let shown = cx.editor().view_showing(buf);
                if shown.is_some() && self::width(cx, shown) != width {
                    arm_fit(cx);
                }
                Ok(Some(formatted))
            }
            Err(err) => {
                if current.columns == 0 {
                    drop_page(cx, buf);
                }
                Err(err)
            }
        }
    })??
    else {
        return Ok(());
    };
    let mut painted = 0;
    while painted < formatted.faces.len() {
        painted = core.update(|cx| paint(cx, buf, generation, &formatted.faces, painted))??;
    }
    core.update(|cx| {
        if page(cx.editor(), buf).is_some_and(|p| p.generation == generation) {
            cx.editor()
                .message(format!("{} man page formatted", page_of(args)));
        }
    })?;
    Ok(())
}

async fn run_man(
    core: &AsyncCx,
    buf: BufferId,
    args: &str,
    dir: PathBuf,
    width: u32,
    cancel: &CancelToken,
) -> Result<Formatted, CmdError> {
    let jobs = core.services().jobs.clone();
    let program = jobs.program(OsStr::new("man"));
    let shown = program.to_string_lossy().into_owned();
    let spec = JobSpec {
        program,
        args: args.split_whitespace().map(OsString::from).collect(),
        cwd: dir,
        context: ChildContext::Job,
        extra_env: vec![
            (
                OsString::from("MANWIDTH"),
                Some(OsString::from(width.to_string())),
            ),
            // man-db writes plain text when its output is no terminal, unless asked.
            (OsString::from("MAN_KEEP_FORMATTING"), Some(OsString::from("1"))),
            (OsString::from("TERM"), Some(OsString::from("dumb"))),
        ],
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: OUTPUT_LIMIT },
            stderr: Capture::Discard,
        },
        input: None,
        label: format!("{shown} {args}"),
        session: Session::Group,
        owner: Owner::Buffer(buf),
        kill: KillPolicy::immediate(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    let output = match jobs.run(spec).await {
        Ok(finished) => finished.stdout,
        Err(JobError::Spawn {
            kind: ErrorKind::NotFound,
            ..
        }) => {
            return Err(CmdError::user(format!(
                "The man program {shown} is not installed (man.program)"
            )));
        }
        Err(err) => return Err(CmdError::user(format!("{shown}: {err}"))),
    };
    let apropos = args.split_whitespace().any(|word| word == "-k");
    let formatted = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |token| {
            format_output(&String::from_utf8_lossy(&output), apropos, token)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?;
    if formatted.text.trim().is_empty() {
        return Err(CmdError::user(format!(
            "Can't find the {} manpage",
            page_of(args)
        )));
    }
    Ok(formatted)
}

fn drop_page(cx: &mut Cx<'_>, buf: BufferId) {
    let views: Vec<ViewId> = cx
        .editor()
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buf)
        .map(|(id, _)| id)
        .collect();
    for view in views {
        // A window that cannot be quit keeps showing another buffer once the page is killed.
        let _ = ned_core::view::ops::quit_window(cx, view, false);
    }
    cx.editor().kill_buffer(buf);
}

fn fill(cx: &mut Cx<'_>, buf: BufferId, formatted: &Formatted, columns: u32) -> CmdResult {
    let ed = cx.editor();
    ed.flush(buf);
    let Some(old) = ed.buffers.get(buf).map(|b| b.text()) else {
        return Ok(());
    };
    let len = old.len();
    let heads: Vec<(ViewId, Pos, Option<String>)> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buf)
        .map(|(id, v)| {
            let head = v.sels.primary().head;
            (id, head, word_at(old, head))
        })
        .collect();
    {
        let mut tx = cx
            .edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .map_err(|e| CmdError::user(e.to_string()))?;
        tx.delete(0..len).map_err(|e| CmdError::user(e.to_string()))?;
        tx.insert(0, &formatted.text)
            .map_err(|e| CmdError::user(e.to_string()))?;
    }
    let ed = cx.editor();
    ed.flush(buf);
    let Some(text) = ed.buffers.get(buf).map(|b| b.text()) else {
        return Ok(());
    };
    let shrank = len > text.len();
    for (view, head, word) in heads {
        let at = match word {
            Some(word) if len != text.len() => near_word(text, head, &word, shrank),
            _ => head,
        };
        if let Some(v) = ed.views.get_mut(view) {
            let primary = v.sels.primary_index();
            // The text moved: a point kept as it was may fall inside a character (`‐`, `’`).
            v.sels.set(primary, Selection::at(text.floor_char_boundary(at)));
        }
    }
    let Some(b) = ed.buffers.get_mut(buf) else {
        return Ok(());
    };
    let buttons = formatted
        .buttons
        .iter()
        .map(|(range, reference)| {
            let item = Item::new(ItemKind::Button).with_payload(Arc::new(Arc::clone(reference)));
            (range.clone(), item)
        })
        .collect();
    b.items.replace_all(buttons);
    let mut references: Vec<Arc<str>> = Vec::new();
    for (_, reference) in &formatted.buttons {
        if !references.contains(reference) {
            references.push(Arc::clone(reference));
        }
    }
    let page = b.ext.get_or_default::<Page>();
    page.headings.clone_from(&formatted.headings);
    page.see_also = formatted.see_also;
    page.references = references;
    page.columns = columns;
    Ok(())
}

fn word_at(text: &ned_text::Text, at: Pos) -> Option<String> {
    let line = text.line_range(text.line_of(at.min(text.len())));
    let source = text.slice(line.clone()).to_string();
    let col = at.saturating_sub(line.start).min(source.len());
    let Range { start, end } = run_at(&source, col, symbol_char);
    (start < end).then(|| source[start..end].to_owned())
}

fn floor_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

const WORD_REACH: usize = 64 * 1024;

/// Runs [`back_to_word`] on a slice around `at` to avoid copying the whole page.
fn near_word(text: &ned_text::Text, at: Pos, word: &str, shrank: bool) -> Pos {
    let at = at.min(text.len());
    let start = text.floor_char_boundary(at.saturating_sub(WORD_REACH));
    let end = text.floor_char_boundary((at + WORD_REACH).min(text.len()));
    let near = text.slice(start..end).to_cow();
    start + back_to_word(&near, at - start, word, shrank)
}

/// A shorter page may have moved the word before the old point, so look back first.
fn back_to_word(text: &str, at: Pos, word: &str, shrank: bool) -> Pos {
    let mut at = floor_boundary(text, at);
    let around = floor_boundary(text, at + word.len());
    if shrank && let Some(found) = text[..around].rfind(word) {
        at = found;
    }
    text[at..].find(word).map_or(at, |found| at + found + word.len())
}

#[derive(Clone, Copy)]
struct ManUnit(ned_base::UnitId);

#[derive(Default)]
struct FitTimer {
    armed: Option<TimerId>,
    widths: HashMap<ViewId, u32>,
}

const FIT_DELAY: Duration = Duration::from_secs(1);

fn window_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    // Reformatting can itself trigger a scroll. Only rearm the timer if the width changed.
    match args.get(1) {
        Some(Value::Handle(Handle::View(view))) => {
            let ed = cx.editor();
            if !ed.views.get(*view).is_some_and(|v| page(ed, v.buffer).is_some()) {
                return Ok(Value::Nil);
            }
            let columns = width(cx, Some(*view));
            let widths = &mut cx.editor().ext.get_or_default::<FitTimer>().widths;
            if widths.insert(*view, columns) == Some(columns) {
                return Ok(Value::Nil);
            }
        }
        _ => {
            let ed = cx.editor();
            if !ed.views.iter().any(|(_, v)| page(ed, v.buffer).is_some()) {
                return Ok(Value::Nil);
            }
        }
    }
    arm_fit(cx);
    Ok(Value::Nil)
}

fn arm_fit(cx: &mut Cx<'_>) {
    let due = cx.services().clock.now() + FIT_DELAY;
    let ed = cx.editor();
    if let Some(armed) = ed.ext.get_or_default::<FitTimer>().armed.take() {
        ed.timers.cancel(armed);
    }
    let timer = ed.timers.add(
        due,
        None,
        Callback::Rust(Rc::new(|cx: &mut Cx<'_>, _: &[Value]| {
            cx.editor().ext.get_or_default::<FitTimer>().armed = None;
            fit_windows(cx);
            Ok(Value::Nil)
        })),
    );
    ed.ext.get_or_default::<FitTimer>().armed = Some(timer);
}

/// Choose one window per page to avoid alternating between widths.
fn fit_windows(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let timer = ed.ext.get_or_default::<FitTimer>();
    timer.widths.retain(|view, _| ed.views.get(*view).is_some());
    let mut pages: Vec<BufferId> = Vec::new();
    for (_, v) in ed.views.iter() {
        if !pages.contains(&v.buffer) && page(ed, v.buffer).is_some_and(|p| p.columns != 0 && !p.formatting())
        {
            pages.push(v.buffer);
        }
    }
    for buf in pages {
        let view = cx.editor().view_showing(buf);
        let columns = width(cx, view);
        if page(cx.editor(), buf).is_none_or(|p| p.columns == columns) {
            continue;
        }
        let Some(provider) = cx.editor().buffers.get(buf).and_then(|b| b.provider.clone()) else {
            continue;
        };
        cx.spawn(TaskScope::Detached, "man", move |core| {
            Box::pin(async move {
                if let Err(err) = provider.refresh(core.clone(), buf, Refresh::Shown).await {
                    let _ = core.update(|cx| cx.editor().report_error("man", &err));
                }
            })
        });
    }
}

fn face_patch(face: FaceId) -> SpanPatch {
    SpanPatch {
        keys: SpanKeys::FACE,
        props: SpanProps {
            face: Some(face),
            ..SpanProps::default()
        },
    }
}

/// References keep their bold or underlined look when the `link` face is undefined.
fn paint(
    cx: &mut Cx<'_>,
    buf: BufferId,
    generation: u64,
    faces: &[(Range<Pos>, Style)],
    from: usize,
) -> Result<usize, CmdError> {
    let ed = cx.editor();
    if page(ed, buf).is_none_or(|p| p.generation != generation) {
        return Ok(faces.len());
    }
    let id = |name| ed.reg.faces.id(name);
    let (bold, underline, reference) = (id(BOLD_FACE), id(UNDERLINE_FACE), id(REFERENCE_FACE));
    let to = faces.len().min(from + FACES_PER_UPDATE);
    let mut tx = cx
        .edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(|e| CmdError::user(e.to_string()))?;
    for (range, style) in &faces[from..to] {
        let face = match style {
            Style::Bold => bold,
            Style::Underline => underline,
            Style::Reference => reference,
        };
        if let Some(face) = face {
            tx.set_span(range.clone(), face_patch(face))
                .map_err(|e| CmdError::user(e.to_string()))?;
        }
    }
    Ok(to)
}

fn at_point(ed: &Editor, view: ViewId) -> Option<(String, usize)> {
    let v = ed.views.get(view)?;
    let b = ed.buffers.get(v.buffer)?;
    let at = around(b.text(), v.sels.primary().head);
    Some((at.text, at.col))
}

fn default_entry(ed: &Editor, view: ViewId) -> Option<String> {
    at_point(ed, view).and_then(|(line, col)| entry_at(&line, col))
}

struct Pages {
    default: Option<Arc<str>>,
}

impl Source for Pages {
    fn name(&self) -> &str {
        PAGES
    }

    fn category(&self) -> Category {
        Category::Text
    }

    /// Runs `man -k ^` with `COLUMNS=999` to avoid truncation at 80 columns.
    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let services = cx.services().clone();
        let default = self.default.clone();
        cx.spawn(TaskScope::Detached, "man-pages", move |_| {
            Box::pin(async move {
                let spec = JobSpec {
                    program: services.jobs.program(OsStr::new("man")),
                    args: vec![OsString::from("-k"), OsString::from("^")],
                    cwd: req.dir,
                    context: ChildContext::Job,
                    extra_env: vec![(OsString::from("COLUMNS"), Some(OsString::from("999")))],
                    io: JobIo::Pipes {
                        stdin: false,
                        stdout: Capture::Collect { limit: OUTPUT_LIMIT },
                        stderr: Capture::Discard,
                    },
                    input: None,
                    label: "man -k ^".to_owned(),
                    session: Session::Group,
                    owner: Owner::Feature("man"),
                    kill: KillPolicy::immediate(),
                    cancel: req.cancel.clone(),
                    query_on_exit: false,
                };
                let output = services.jobs.run(spec).await.map(|f| f.stdout).ok();
                let made = services.cpu.run(Prio::Interactive, req.cancel, move |_| {
                    let output = output.as_deref().map(String::from_utf8_lossy);
                    candidates(output.as_deref().unwrap_or_default(), default.as_deref())
                });
                if let Ok(candidates) = made.await {
                    let _ = sink.push(CandidateBatch(candidates)).await;
                }
                sink.close();
            })
        });
        Ok(())
    }
}

fn build_pages(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let default = default_entry(cx.editor(), ctx.view).map(Arc::from);
    Ok(SessionSpec {
        default: default.clone(),
        history: Some(Arc::from(HISTORY)),
        ..SessionSpec::new(prompt_label(default.as_deref()), Rc::new(Pages { default }))
    })
}

fn prompt_label(default: Option<&str>) -> String {
    match default {
        Some(default) => format!("Manual entry (default {default}): "),
        None => "Manual entry: ".to_owned(),
    }
}

async fn ask(
    core: &AsyncCx,
    inv: &Invocation,
    spec: ArgSpec,
    default: Option<&str>,
) -> Result<String, CmdError> {
    let answer = match default {
        Some(default) => prompt::ask_with_default(core, Asker::of(inv), &spec, default).await?,
        None => prompt::ask(core, Asker::of(inv), &spec, None).await?,
    };
    let ArgValue::Text(text) = answer else {
        return Err(CmdError::Quit);
    };
    Ok(match (text.trim(), default) {
        ("", Some(default)) => default.to_owned(),
        (text, _) => text.to_owned(),
    })
}

fn open(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (default, dir) = core.read(|r| {
            let ed = r.editor();
            (default_entry(ed, inv.view), buffer_dir(ed, inv.view))
        })?;
        let spec = ArgSpec::Choose {
            prompt: Arc::from(prompt_label(default.as_deref())),
            source: SourceSpec::Named(Arc::from(PAGES)),
        };
        let answer = ask(&core, &inv, spec, default.as_deref()).await?;
        show(&core, &answer, dir)
    })
}

fn follow(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (entry, dir) = core.read(|r| {
            let ed = r.editor();
            (default_entry(ed, inv.view), buffer_dir(ed, inv.view))
        })?;
        let entry = entry.ok_or_else(|| CmdError::user("No item under point"))?;
        show(&core, &entry, dir)
    })
}

fn go(cx: &mut Cx<'_>, inv: &Invocation, at: Pos) {
    cx.editor().flush(inv.buffer);
    if let Some(v) = cx.editor().views.get_mut(inv.view) {
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    }
}

fn point(ed: &Editor, inv: &Invocation) -> Pos {
    ed.views.get(inv.view).map_or(0, |v| v.sels.primary().head)
}

/// Zero counts as one step forward. Backward motion stops at the buffer's start.
/// Past the last heading, forward motion goes back one line from the end, never before `point`.
fn section_from(headings: &[Pos], text: &ned_text::Text, point: Pos, n: i64) -> Pos {
    let steps = usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX).max(1);
    if n >= 0 {
        headings
            .iter()
            .filter(|&&at| at > point)
            .nth(steps - 1)
            .copied()
            .unwrap_or_else(|| {
                let last = text.line_of(text.len()).saturating_sub(1);
                text.line_range(last).start.max(point)
            })
    } else {
        headings
            .iter()
            .rev()
            .filter(|&&at| at < point)
            .nth(steps - 1)
            .copied()
            .unwrap_or(0)
    }
}

fn step_sections(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let headings: Vec<Pos> = page_here(ed, inv)?.headings.iter().map(|(at, _)| *at).collect();
    let n = inv.prefix.numeric();
    let n = if forward { n } else { n.saturating_neg() };
    let Some(b) = ed.buffers.get(inv.buffer) else {
        return Ok(());
    };
    let at = section_from(&headings, b.text(), point(ed, inv), n);
    go(cx, inv, at);
    Ok(())
}

fn next_section(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    step_sections(cx, inv, true)
}

fn previous_section(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    step_sections(cx, inv, false)
}

fn see_also(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let at = page_here(cx.editor(), inv)?
        .see_also
        .ok_or_else(|| CmdError::user("No SEE ALSO section found in the current manpage"))?;
    go(cx, inv, at);
    Ok(())
}

fn goto_section(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (names, default) = core.read(|r| {
            let page = page_here(r.editor(), &inv)?;
            let mut names: Vec<Arc<str>> = Vec::new();
            for (_, name) in &page.headings {
                if !names.contains(name) {
                    names.push(Arc::clone(name));
                }
            }
            let default = page
                .last_section
                .clone()
                .filter(|last| names.contains(last))
                .or_else(|| names.first().cloned());
            Ok::<_, CmdError>((names, default))
        })??;
        let prompt = match &default {
            Some(default) => format!("Go to section (default {default}): "),
            None => "Go to section: ".to_owned(),
        };
        let spec = ArgSpec::Choose {
            prompt: Arc::from(prompt),
            source: SourceSpec::Static(Arc::from(names)),
        };
        let section = ask(&core, &inv, spec, default.as_deref()).await?;
        core.update(|cx| {
            let ed = cx.editor();
            let page = page_here(ed, &inv)?;
            let found = page.headings.iter().find(|(_, name)| name.starts_with(&*section));
            let at = found
                .map(|(at, _)| *at)
                .ok_or_else(|| CmdError::user(format!("Section {section} not found")))?;
            if let Some(page) = ed
                .buffers
                .get_mut(inv.buffer)
                .and_then(|b| b.ext.get_mut::<Page>())
            {
                page.last_section = Some(Arc::from(section.as_str()));
            }
            go(cx, &inv, at);
            Ok(())
        })?
    })
}

fn follow_reference(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (references, default, dir) = core.read(|r| {
            let ed = r.editor();
            let page = page_here(ed, &inv)?;
            if page.references.is_empty() {
                return Err(CmdError::user("There are no references in the current man page"));
            }
            let word = default_entry(ed, inv.view).unwrap_or_default();
            let name = word.split('(').next().unwrap_or_default();
            let refs = &page.references;
            let default = refs
                .iter()
                .find(|r| !name.is_empty() && r.starts_with(name))
                .or_else(|| page.last_reference.as_ref().filter(|last| refs.contains(last)))
                .or_else(|| refs.first())
                .cloned();
            Ok((refs.clone(), default, buffer_dir(ed, inv.view)))
        })??;
        let prompt = match &default {
            Some(default) => format!("Refer to (default {default}): "),
            None => "Refer to: ".to_owned(),
        };
        let spec = ArgSpec::Choose {
            prompt: Arc::from(prompt),
            source: SourceSpec::Static(Arc::from(references)),
        };
        let reference = ask(&core, &inv, spec, default.as_deref()).await?;
        core.update(|cx| {
            let page = cx
                .editor()
                .buffers
                .get_mut(inv.buffer)
                .and_then(|b| b.ext.get_mut::<Page>());
            if let Some(page) = page {
                page.last_reference = Some(Arc::from(reference.as_str()));
            }
        })?;
        show(&core, &reference, dir)
    })
}

fn kill(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    page_here(cx.editor(), inv)?;
    ned_core::view::ops::quit_window(cx, inv.view, false).map_err(|e| CmdError::user(e.to_string()))?;
    cx.editor().kill_buffer(inv.buffer);
    Ok(())
}

struct References;

fn reference_of(ed: &Editor, buf: BufferId, key: ItemKey) -> Option<(Arc<str>, PathBuf)> {
    let b = ed.buffers.get(buf)?;
    let reference = b.items.get(key)?.payload.as_ref()?.downcast_ref::<Arc<str>>()?;
    Some((Arc::clone(reference), b.dir.clone()))
}

async fn show_reference(core: &AsyncCx, buf: BufferId, key: ItemKey) -> CmdResult {
    let (reference, dir) = core
        .read(|r| reference_of(r.editor(), buf, key))?
        .ok_or_else(|| CmdError::user("No item under point"))?;
    show(core, &reference, dir)
}

impl ListBehavior for References {
    fn visit(
        &self,
        core: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        _how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move { show_reference(&core, buf, item).await })
    }

    fn click(
        &self,
        core: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        button: MouseButton,
        clicks: u8,
    ) -> LocalBoxFuture<'static, Result<bool, CmdError>> {
        Box::pin(async move {
            if clicks != 1 || !matches!(button, MouseButton::Left | MouseButton::Middle) {
                return Ok(false);
            }
            show_reference(&core, buf, item).await.map(|()| true)
        })
    }
}

struct Sections;

impl SymbolsSource for Sections {
    fn name(&self) -> &str {
        KIND
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool {
        page(ed, buffer).is_some()
    }

    fn items(
        &self,
        cx: &mut Cx<'_>,
        buffer: BufferId,
        sink: CandidateSink,
        _: CancelToken,
    ) -> Result<(), CmdError> {
        let headings = page(cx.editor(), buffer)
            .map(|p| p.headings.clone())
            .unwrap_or_default();
        let batch = headings
            .into_iter()
            .map(|(at, name)| {
                let target = Target::Location {
                    file: FileRef::Buffer(buffer),
                    at: LocPos::Byte(at),
                    end: Some(LocPos::Byte(at + name.len())),
                };
                Candidate::new(name).with_target(target)
            })
            .collect();
        cx.spawn(TaskScope::Detached, "man.imenu", move |_| {
            Box::pin(async move {
                let _ = sink.push(CandidateBatch(batch)).await;
                sink.close();
            })
        });
        Ok(())
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    for (face, inherited) in [(BOLD_FACE, "bold"), (UNDERLINE_FACE, "underline")] {
        let parent = ensure_face(reg.editor(), inherited);
        reg.face(
            face,
            FaceSpec {
                inherit: smallvec![parent],
                ..FaceSpec::default()
            },
        );
    }
    let page = ned_core::mode::named(reg.editor(), "page").ok_or_else(|| RegisterError::Unknown {
        what: "mode",
        name: Arc::from("page"),
    })?;
    let mode = reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Major,
        parent: Some(page),
        extra_parents: Default::default(),
        lighter: Some(Arc::from("Man")),
        keymap: ned_base::KeymapId(0),
        options: Vec::new(),
        detect: Default::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: reg.unit(),
        doc: Arc::from("A man page."),
    })?;
    define_behavior(reg, mode, Rc::new(References));
    define_picker(
        reg,
        PickerDef {
            name: Arc::from(PAGES),
            build: Rc::new(build_pages),
        },
    )?;
    define_symbols_source(reg, Rc::new(Sections))?;
    let asynchronous: [(&str, StaticPlace, &str, Handler); 4] = [
        (
            "man.open",
            StaticPlace::Anywhere,
            "Show a man page, the one named at point offered (man).",
            Handler::Async(open),
        ),
        (
            "man.follow",
            StaticPlace::Modes(&["manual-page"]),
            "In a man page (`man.open`): show the man page named at point.",
            Handler::Async(follow),
        ),
        (
            "man.goto_section",
            StaticPlace::Modes(&["manual-page"]),
            "In a man page (`man.open`): go to a section of this man page.",
            Handler::Async(goto_section),
        ),
        (
            "man.follow_reference",
            StaticPlace::Modes(&["manual-page"]),
            "In a man page (`man.open`): show one of the pages this man page refers to in its SEE ALSO \
             section.",
            Handler::Async(follow_reference),
        ),
    ];
    let synchronous: [(&str, StaticPlace, &str, Handler); 4] = [
        (
            "man.next_section",
            StaticPlace::Modes(&["manual-page"]),
            "In a man page (`man.open`): move to the next section of this man page.",
            Handler::Sync(next_section),
        ),
        (
            "man.previous_section",
            StaticPlace::Modes(&["manual-page"]),
            "In a man page (`man.open`): move to the previous section of this man page.",
            Handler::Sync(previous_section),
        ),
        (
            "man.see_also",
            StaticPlace::Modes(&["manual-page"]),
            "In a man page (`man.open`): move to the SEE ALSO section of this man page.",
            Handler::Sync(see_also),
        ),
        (
            "man.kill",
            StaticPlace::Modes(&["manual-page"]),
            "In a man page (`man.open`): kill this man page and quit its window.",
            Handler::Sync(kill),
        ),
    ];
    for (name, place, doc, handler) in asynchronous.into_iter().chain(synchronous) {
        reg.command(CommandDef::at(place, name, doc, handler))?;
    }
    reg.on(subscription(
        reg.unit(),
        Scope::Global,
        EventKind::LayoutChanged,
        window_changed,
    ));
    let unit = reg.unit();
    reg.extension(ManUnit(unit));
    Ok(())
}
