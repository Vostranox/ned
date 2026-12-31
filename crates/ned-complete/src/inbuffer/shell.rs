// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shell completion uses the shell of the window that opened the prompt.
//! Backslashes escape metacharacters in POSIX shells but separate folders in cmd and PowerShell.

use std::borrow::Cow;
use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use ned_base::{BufferId, CancelToken, CpuPool, Pos, Prio};
use ned_core::buffer::BufferKind;
use ned_core::command::args::cancellable;
use ned_core::keymap::map::ancestors;
use ned_core::list::index::Target;
use ned_core::prompt::{self, SHELL_MAP};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::shell::{self, ShellKind};
use ned_core::{CmdError, Cx, Editor};
use ned_match::{Pattern, PatternConfig};
use ned_platform::fs::{DirEntry, FileKind, Stat, Vfs};
use ned_platform::path::{Style, shown_in};
use ned_platform::remote::wsl::{self, Feature};
use ned_proc::{ChildContext, EnvPolicy};

use super::providers::{list_entries, resolve_dir, stream_candidates, stream_dir};
use super::{Acceptance, CompletionProvider, CompletionRequest, current_range, define_provider, place_point};
use crate::source::builtin::{self, Listing, Made};
use crate::source::{Candidate, CandidateSink};

const PROGRAM: &str = "program";

const VARIABLE: &str = "variable";

pub const SHELL_PRIORITY: i32 = 300;

/// Offsets are relative to the prompt's input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Word {
    Command(usize),
    Variable(usize),
    Path { start: usize, name: usize },
}

impl Word {
    fn field(self) -> usize {
        match self {
            Word::Command(at) | Word::Variable(at) => at,
            Word::Path { name, .. } => name,
        }
    }

    /// A path keeps its anchor when a `/` starts the next directory.
    fn anchor(self) -> usize {
        match self {
            Word::Command(at) | Word::Variable(at) => at,
            Word::Path { start, .. } => start,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Quote {
    Bare,
    Double,
    Single,
}

impl Quote {
    fn closing(self) -> &'static str {
        match self {
            Quote::Bare => "",
            Quote::Double => "\"",
            Quote::Single => "'",
        }
    }

    fn escape(self, kind: ShellKind) -> Option<char> {
        match (kind, self) {
            (ShellKind::Cmd, Quote::Bare) => Some('^'),
            (ShellKind::PowerShell | ShellKind::Pwsh, Quote::Bare | Quote::Double) => Some('`'),
            (ShellKind::Posix | ShellKind::Fish, Quote::Bare | Quote::Double)
            | (ShellKind::Nu, Quote::Double) => Some('\\'),
            _ => None,
        }
    }

    /// A doubled quote can stand for one literal quote, even a curly apostrophe in PowerShell.
    fn doubled(self, kind: ShellKind, c: char) -> bool {
        match (kind, self) {
            (ShellKind::Cmd | ShellKind::PowerShell | ShellKind::Pwsh, Quote::Double) => c == '"',
            (ShellKind::PowerShell | ShellKind::Pwsh, Quote::Single) => "'‘’‚‛".contains(c),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scan {
    word: Word,
    quote: Quote,
    kind: ShellKind,
}

fn ends_command(c: char) -> bool {
    matches!(c, ';' | '|' | '&' | '(' | '`' | '\n')
}

fn ends_word(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')')
}

const ESCAPED_BARE: &str = " \t|&<>();$*?[]!\"'`#\\";

fn escapes_bare(c: char) -> bool {
    ESCAPED_BARE.contains(c)
}

/// POSIX keeps the backslash before any other character inside double quotes.
fn escapes_double(c: char) -> bool {
    matches!(c, '"' | '\\' | '$' | '`')
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// An unquoted `NAME=value` leaves the next word in command position.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.chars().all(is_name_char)
    })
}

fn variable_at(word: &str, escape: Option<char>) -> Option<usize> {
    let dollar = word.rfind('$')?;
    if let Some(escape) = escape
        && word[..dollar].chars().rev().take_while(|&c| c == escape).count() % 2 == 1
    {
        return None;
    }
    let name = if word[dollar + 1..].starts_with('{') {
        dollar + 2
    } else {
        dollar + 1
    };
    word[name..].chars().all(is_name_char).then_some(name)
}

fn scan(input: &str, kind: ShellKind) -> Scan {
    let mut command = true;
    let mut word_start = 0;
    let mut start = 0;
    let mut quote = Quote::Bare;
    let mut chars = input.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if quote.escape(kind) == Some(c) {
            chars.next();
            continue;
        }
        match quote {
            Quote::Double if c != '"' => continue,
            Quote::Single if c != '\'' => continue,
            Quote::Double | Quote::Single => {
                if quote.doubled(kind, c) && chars.next_if(|&(_, next)| next == c).is_some() {
                    continue;
                }
                quote = Quote::Bare;
            }
            Quote::Bare if kind == ShellKind::Cmd && matches!(c, '\'' | '`' | ';') => continue,
            Quote::Bare if ends_command(c) => {
                command = true;
                word_start = i + c.len_utf8();
            }
            Quote::Bare if ends_word(c) => {
                quote = match c {
                    '"' => Quote::Double,
                    '\'' => Quote::Single,
                    _ => {
                        // Quoted fragments belong to the assignment until an unquoted boundary.
                        command &= word_start == i || is_assignment(&input[word_start..i]);
                        word_start = i + c.len_utf8();
                        Quote::Bare
                    }
                };
            }
            Quote::Bare => continue,
        }
        start = i + c.len_utf8();
    }
    let text = &input[start..];
    let variable = if quote == Quote::Single {
        None
    } else {
        variable_at(text, quote.escape(kind))
    };
    let slash = text.rfind(|c| c == '/' || (kind.is_windows() && c == '\\'));
    let word = if let Some(name) = variable {
        Word::Variable(start + name)
    } else if command && slash.is_none() {
        Word::Command(start)
    } else {
        Word::Path {
            start,
            name: start + slash.map_or(0, |slash| slash + 1),
        }
    };
    Scan { word, quote, kind }
}

fn value_of(env: &[(OsString, OsString)], name: &str) -> Option<String> {
    env.iter()
        .find(|(var, _)| var == name)
        .map(|(_, value)| value.to_string_lossy().into_owned())
}

fn reference(rest: &str) -> Option<(&str, usize)> {
    if let Some(braced) = rest.strip_prefix('{') {
        let end = braced.find('}')?;
        let name = &braced[..end];
        return (!name.is_empty() && name.chars().all(is_name_char)).then_some((name, end + 2));
    }
    let len = rest.find(|c: char| !is_name_char(c)).unwrap_or(rest.len());
    let name = &rest[..len];
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        .then_some((name, len))
}

fn unquoted(text: &str, kind: ShellKind, quote: Quote, env: Option<&[(OsString, OsString)]>) -> String {
    let escape = quote.escape(kind);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            _ if Some(c) == escape => match rest.chars().next() {
                Some(next) if quote == Quote::Bare || kind.is_windows() || escapes_double(next) => {
                    out.push(next);
                    rest = &rest[next.len_utf8()..];
                }
                _ => out.push(c),
            },
            _ if quote.doubled(kind, c) && rest.starts_with(c) => {
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
            // ShellKind::quoted spells a literal percent this way in cmd.
            '%' if kind == ShellKind::Cmd && quote == Quote::Double => {
                out.push('%');
                rest = rest.strip_prefix("%cd:~,%").unwrap_or(rest);
            }
            '$' if quote != Quote::Single => {
                let value = env
                    .zip(reference(rest))
                    .and_then(|(env, (name, len))| value_of(env, name).map(|value| (value, len)));
                match value {
                    Some((value, len)) => {
                        out.push_str(&value);
                        rest = &rest[len..];
                    }
                    None => out.push('$'),
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Backslash-newline would drop the line break. Inside single quotes, fish treats a
/// backslash before an apostrophe as an escape, so quote both characters separately.
fn quoted(text: &str, quote: Quote) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match quote {
            Quote::Bare if c == '\n' => {
                out.push_str("'\n'");
                continue;
            }
            Quote::Bare if escapes_bare(c) => out.push('\\'),
            Quote::Double if escapes_double(c) => out.push('\\'),
            Quote::Single if matches!(c, '\'' | '\\') => {
                out.push_str("'\\");
                out.push(c);
                out.push('\'');
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    out
}

impl Scan {
    /// Keep the popup anchored at the start of a word when completing a prefix opens quotes.
    fn anchor(self) -> usize {
        let start = self.word.anchor();
        if matches!(self.kind, ShellKind::Cmd | ShellKind::Nu)
            && self.quote != Quote::Bare
            && !matches!(self.word, Word::Variable(_))
        {
            start - 1
        } else {
            start
        }
    }

    fn fragment(self, text: &str) -> String {
        match (self.kind, self.quote) {
            (ShellKind::Posix | ShellKind::Fish, _) => quoted(text, self.quote),
            (ShellKind::Cmd, Quote::Double) | (ShellKind::PowerShell | ShellKind::Pwsh, Quote::Single) => {
                let word = self.kind.quoted(text);
                word[1..word.len() - 1].to_owned()
            }
            (ShellKind::PowerShell | ShellKind::Pwsh, Quote::Double) => escaped(text, '`', "`$\"“”„‟"),
            (ShellKind::PowerShell | ShellKind::Pwsh, Quote::Bare) => {
                escaped(text, '`', " \t`$\"'{}(),;|&<>@#‘’‚‛“”„‟")
            }
            (ShellKind::Nu, Quote::Double) => escaped(text, '\\', "\\\""),
            // In single quotes nu can extend a prefix only up to the first apostrophe.
            (ShellKind::Nu, Quote::Single) => text.split('\'').next().unwrap_or_default().to_owned(),
            (ShellKind::Cmd | ShellKind::Nu, _) => text.to_owned(),
        }
    }

    /// Cmd and nu need the whole path in one pair of quotes. Leave a prefix or directory
    /// open for more typing.
    fn replacement(
        self,
        input: &str,
        mut range: Range<Pos>,
        text: &str,
        complete: bool,
    ) -> (Range<Pos>, String) {
        if self.quote != Quote::Bare || matches!(self.word, Word::Variable(_)) {
            return (range, self.fragment(text));
        }
        if complete && matches!(self.word, Word::Command(_)) {
            return (range, self.kind.command_word(text));
        }
        let finished = complete && !text.ends_with('/');
        if matches!(self.kind, ShellKind::Cmd | ShellKind::Nu) {
            let mut word = self.kind.quote(text);
            if word == text {
                return (range, word);
            }
            if let Word::Path { start, name } = self.word
                && start != name
                && range.len() == input.len() - name
            {
                range.start -= name - start;
                let mut path = unquoted(&input[start..name], self.kind, self.quote, None);
                path.push_str(text);
                word = self.kind.quoted(&path);
            }
            if !finished {
                word.pop();
            }
            return (range, word);
        }
        let word = if finished && self.word.anchor() == self.word.field() {
            self.kind.quote(text)
        } else {
            self.fragment(text)
        };
        (range, word)
    }
}

fn escaped(text: &str, escape: char, special: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if special.contains(c) {
            out.push(escape);
        }
        out.push(c);
    }
    out
}

/// Only the directory lookup uses ned's slashes. Keep the spelling in the prompt.
fn path_dir(dir: &str, kind: ShellKind, base: &Path) -> PathBuf {
    if kind.is_windows() {
        resolve_dir(&shown_in(dir, Style::Windows), base)
    } else {
        resolve_dir(dir, base)
    }
}

fn suffix(read: Scan, input: &str, candidate: &Candidate) -> String {
    match read.word {
        // Leave the quote open for the next path component.
        Word::Path { .. } if candidate.text.ends_with('/') => String::new(),
        Word::Command(_) | Word::Path { .. } => format!("{} ", read.quote.closing()),
        Word::Variable(name) => {
            let brace = if input[..name].ends_with('{') { "}" } else { "" };
            let slash = if matches!(candidate.target, Some(Target::Dir(_))) {
                "/"
            } else {
                ""
            };
            format!("{brace}{slash}")
        }
    }
}

/// Reuse closing quotes and whitespace after point so acceptance doesn't insert them twice.
fn kept(suffix: &str, following: &str) -> usize {
    suffix
        .chars()
        .zip(following.chars())
        .take_while(|&(want, have)| want == have || (want == ' ' && have == '\t'))
        .map(|(want, _)| want.len_utf8())
        .sum()
}

fn reads_shell(ed: &Editor, buffer: BufferId) -> bool {
    let Some(shell) = ed.reg.keymaps.id(SHELL_MAP) else {
        return false;
    };
    prompt::buffer::local_map(ed, buffer)
        .is_some_and(|map| map == shell || ancestors(ed, map).contains(&shell))
}

/// Resolve the shell once per request. The provider also reads it when only the editor is available.
pub(super) fn prepare(cx: &mut Cx<'_>, buffer: BufferId) {
    if !reads_shell(cx.editor(), buffer) {
        return;
    }
    let r = cx.reader();
    let ed = r.editor();
    let Some(b) = ed.buffers.get(buffer) else {
        return;
    };
    let BufferKind::Prompt(id) = b.kind else {
        return;
    };
    let origin = ed.prompts.get(id).and_then(|p| ed.views.get(p.origin));
    let source = origin.map_or(buffer, |v| v.buffer);
    let feature =
        if prompt::buffer::history(ed, id).as_deref() == Some(ned_core::project::tasks::COMPILE_HISTORY) {
            Feature::Compile
        } else {
            Feature::Shell
        };
    let kind = shell::kind(ed, &r.services().env, source, &wsl::job_dir(feature, &b.dir));
    if let Some(b) = cx.editor().buffers.get_mut(buffer) {
        b.ext.insert(kind);
    }
}

fn input_before(ed: &Editor, buffer: BufferId, pos: Pos) -> Option<(Pos, String, Scan)> {
    let b = ed.buffers.get(buffer)?;
    let BufferKind::Prompt(id) = b.kind else {
        return None;
    };
    let start = prompt::buffer::input_start(ed, ed.prompts.get(id)?.view)?;
    let text = b.text();
    if !(start..=text.len()).contains(&pos) {
        return None;
    }
    let input = text.slice(start..pos).to_cow().into_owned();
    let read = scan(&input, *b.ext.get::<ShellKind>()?);
    Some((start, input, read))
}

/// The job environment as `ned.env.get` reads it, before command-specific overrides.
fn environment(env: &EnvPolicy) -> Vec<(OsString, OsString)> {
    env.build(ChildContext::Job, &[])
}

struct Commands {
    path: OsString,
    stamps: Vec<Option<SystemTime>>,
    /// A chmod or a change of link target can leave the directory timestamp alone.
    files: Arc<[(PathBuf, bool)]>,
    names: Arc<[Arc<str>]>,
}

#[derive(Default)]
struct Shell {
    commands: Rc<RefCell<Option<Commands>>>,
}

impl CompletionProvider for Shell {
    fn name(&self) -> &str {
        "shell"
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool {
        reads_shell(ed, buffer)
    }

    fn bounds(&self, ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Range<Pos>> {
        input_before(ed, buffer, pos).map(|(start, _, read)| start + read.word.field()..pos)
    }

    fn anchor(&self, ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Pos> {
        input_before(ed, buffer, pos).map(|(start, _, read)| start + read.anchor())
    }

    fn complete(&self, cx: &mut Cx<'_>, req: CompletionRequest, sink: CandidateSink) -> Result<(), CmdError> {
        self.start(cx, req, sink, false)
    }

    fn complete_listed(
        &self,
        cx: &mut Cx<'_>,
        req: CompletionRequest,
        sink: CandidateSink,
    ) -> Result<(), CmdError> {
        self.start(cx, req, sink, true)
    }

    fn unquote<'a>(&self, ed: &Editor, req: &CompletionRequest, text: &'a str) -> Cow<'a, str> {
        match input_before(ed, req.buffer, req.prefix.end) {
            Some((_, _, read)) => Cow::Owned(unquoted(text, read.kind, read.quote, None)),
            _ => Cow::Borrowed(text),
        }
    }

    fn requote(&self, ed: &Editor, req: &CompletionRequest, text: &str) -> (Range<Pos>, String) {
        match input_before(ed, req.buffer, req.prefix.end) {
            Some((_, input, read)) => read.replacement(&input, req.prefix.clone(), text, false),
            None => (req.prefix.clone(), text.to_owned()),
        }
    }

    fn accept(
        &self,
        cx: &mut Cx<'_>,
        req: &CompletionRequest,
        candidate: &Candidate,
    ) -> Result<Acceptance, CmdError> {
        let gone = || CmdError::user("The text to complete is gone");
        let ed = cx.editor();
        ed.flush(req.buffer);
        let mut range = current_range(ed, req.buffer, req.version, &req.prefix).ok_or_else(gone)?;
        let (start, input, mut read) = input_before(ed, req.buffer, range.end).ok_or_else(gone)?;
        let all = ed.buffers.get(req.buffer).ok_or_else(gone)?.text();
        // Nu needs double quotes around the entire argument if it contains an apostrophe.
        let (range, text) =
            if read.kind == ShellKind::Nu && read.quote == Quote::Single && candidate.text.contains('\'') {
                let dir = &input[read.word.anchor()..read.word.field()];
                range.start = start + read.anchor();
                read.quote = Quote::Double;
                if all
                    .get_slice(range.end..range.end + 1)
                    .is_some_and(|s| s.to_cow() == "'")
                {
                    range.end += 1;
                }
                let mut word = read.kind.quoted(&format!("{dir}{}", candidate.text));
                word.pop();
                (range, word)
            } else {
                read.replacement(&input, range, &candidate.text, true)
            };
        let suffix = suffix(read, &input, candidate);
        // The suffix is ASCII: as many characters after the field as it has bytes are compared with it.
        let upto = all.floor_char_boundary((range.end + 4 * suffix.len()).min(all.len()));
        let keep = kept(&suffix, &all.slice(range.end..upto).to_cow());
        let rest_at = range.start + text.len() + keep;
        cx.edit(req.buffer)
            .and_then(|mut tx| {
                tx.replace(range.clone(), &text)?;
                tx.insert(rest_at, &suffix[keep..])
            })
            .map_err(|err| CmdError::user(err.to_string()))?;
        let ed = cx.editor();
        ed.flush(req.buffer);
        place_point(ed, req, range.start, range.start + text.len() + suffix.len());
        Ok(Acceptance::Done)
    }
}

impl Shell {
    fn start(
        &self,
        cx: &mut Cx<'_>,
        req: CompletionRequest,
        sink: CandidateSink,
        listed: bool,
    ) -> Result<(), CmdError> {
        let ed = cx.editor();
        ed.flush(req.buffer);
        let (_, input, read) =
            input_before(ed, req.buffer, req.pos).ok_or_else(|| CmdError::user("No shell prompt here"))?;
        let base = ed
            .buffers
            .get(req.buffer)
            .map(|b| b.dir.clone())
            .unwrap_or_default();
        let services = cx.services();
        let (env, vfs, cpu) = (
            Arc::clone(&services.env),
            Arc::clone(&services.vfs),
            services.cpu.clone(),
        );
        let Scan { word, quote, kind } = read;
        match word {
            Word::Command(start) => {
                let path = ned_proc::env::var(&environment(&env), "PATH")
                    .map(OsStr::to_owned)
                    .unwrap_or_default();
                let kept = Rc::clone(&self.commands);
                let query = CommandQuery {
                    path,
                    word: unquoted(&input[start..], kind, quote, None),
                    config: crate::input::pattern_config(cx.editor()),
                    kind: listed.then_some(PROGRAM),
                };
                cx.spawn(TaskScope::Detached, "complete.shell.commands", move |_| {
                    Box::pin(stream_commands(vfs, cpu, kept, query, req.cancel, sink))
                });
            }
            Word::Variable(_) => {
                let kind = listed.then_some(VARIABLE);
                cx.spawn(TaskScope::Detached, "complete.shell.variables", move |_| {
                    Box::pin(stream_variables(vfs, cpu, env, base, kind, req.cancel, sink))
                });
            }
            Word::Path { start, name } if quote != Quote::Single && input[start..name].contains('$') => {
                // Expand variables for lookup only. Keep the user's spelling in the prompt.
                let typed = input[start..name].to_owned();
                let made = listed.then(|| made(cx));
                cx.spawn(TaskScope::Detached, "complete.shell.paths", move |_| {
                    Box::pin(async move {
                        let job = cpu.run(Prio::Interactive, req.cancel.clone(), move |_| {
                            unquoted(&typed, kind, quote, Some(environment(&env).as_slice()))
                        });
                        let Ok(dir) = job.await else {
                            sink.close();
                            return;
                        };
                        let dir = path_dir(&dir, kind, &base);
                        match made {
                            Some(made) => stream_files(vfs, cpu, dir, made, req.cancel, sink).await,
                            None => stream_dir(vfs, cpu, dir, req.cancel, sink).await,
                        }
                    })
                });
            }
            Word::Path { start, name } => {
                let dir = path_dir(&unquoted(&input[start..name], kind, quote, None), kind, &base);
                if listed {
                    let made = made(cx);
                    cx.spawn(TaskScope::Detached, "complete.shell.files", move |_| {
                        Box::pin(stream_files(vfs, cpu, dir, made, req.cancel, sink))
                    });
                } else {
                    list_entries(cx, dir, req.cancel, sink);
                }
            }
        }
        Ok(())
    }
}

/// Skip empty PATH entries to avoid suggesting programs from the current directory.
fn path_dirs(path: &OsString) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(path) {
        if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The local Windows Vfs supplies execute bits for program extensions.
pub(crate) fn runnable(stat: &Stat) -> bool {
    stat.kind == FileKind::File && stat.mode & 0o111 != 0
}

#[derive(Debug, Default)]
struct Found {
    names: Vec<Arc<str>>,
    files: Vec<(PathBuf, bool)>,
    links: Vec<PathBuf>,
    /// Keep names in link order so each gets its target's `stat_many` result.
    link_names: Vec<Arc<str>>,
}

fn runnable_names(listed: &[(PathBuf, Vec<DirEntry>)]) -> Found {
    let mut found = Found::default();
    for (dir, entries) in listed {
        for entry in entries {
            let name = || Arc::<str>::from(entry.name.to_string_lossy());
            match entry.stat.kind {
                FileKind::Symlink => {
                    found.links.push(dir.join(&entry.name));
                    found.link_names.push(name());
                }
                FileKind::File => {
                    let runs = runnable(&entry.stat);
                    found.files.push((dir.join(&entry.name), runs));
                    if runs {
                        found.names.push(name());
                    }
                }
                _ => {}
            }
        }
    }
    found
}

struct CommandQuery {
    path: OsString,
    word: String,
    config: PatternConfig,
    kind: Option<&'static str>,
}

/// Keep the full listing available as the user edits the word in the popup.
async fn stream_commands(
    vfs: Arc<dyn Vfs>,
    cpu: CpuPool,
    kept: Rc<RefCell<Option<Commands>>>,
    query: CommandQuery,
    cancel: CancelToken,
    sink: CandidateSink,
) {
    let CommandQuery {
        path,
        word,
        config,
        kind,
    } = query;
    let dirs = path_dirs(&path);
    let files = kept
        .borrow()
        .as_ref()
        .filter(|c| c.path == path)
        .map(|c| Arc::clone(&c.files));
    let mut paths = dirs.clone();
    let checked = if word.is_empty() {
        // An empty word matches every file on PATH. Check only the directory stamps.
        Some(Vec::new())
    } else if let Some(files) = files {
        let job = cpu.run(Prio::Interactive, cancel.clone(), move |cancel| {
            let pattern = Pattern::compile(&word, &config);
            let mut ran = Vec::new();
            for (file, runnable) in files.iter() {
                if cancel.is_cancelled() {
                    break;
                }
                if file
                    .file_name()
                    .is_some_and(|name| pattern.is_match(&name.to_string_lossy()))
                {
                    paths.push(file.clone());
                    ran.push(*runnable);
                }
            }
            (paths, ran)
        });
        let Ok((batch, ran)) = job.await else {
            sink.close();
            return;
        };
        paths = batch;
        Some(ran)
    } else {
        None
    };
    let Ok(stats) = cancellable(&cancel, vfs.stat_many(paths)).await else {
        sink.close();
        return;
    };
    let (dir_stats, file_stats) = stats.split_at(dirs.len().min(stats.len()));
    let stamps: Vec<Option<SystemTime>> = dir_stats
        .iter()
        .map(|s| s.as_ref().and_then(|s| s.mtime))
        .collect();
    let unchanged = checked.is_some_and(|ran| {
        ran.len() == file_stats.len()
            && ran
                .into_iter()
                .zip(file_stats)
                .all(|(before, stat)| before == stat.as_ref().is_some_and(runnable))
    });
    let cached = kept
        .borrow()
        .as_ref()
        .filter(|c| unchanged && c.path == path && c.stamps == stamps)
        .map(|c| Arc::clone(&c.names));
    let names = match cached {
        Some(names) => names,
        None => match list_commands(&*vfs, &cpu, dirs, &cancel).await {
            Some(Listed {
                names,
                files,
                complete,
            }) => {
                *kept.borrow_mut() = complete.then(|| Commands {
                    path,
                    stamps,
                    files,
                    names: Arc::clone(&names),
                });
                names
            }
            None => {
                sink.close();
                return;
            }
        },
    };
    let job = cpu.run(Prio::Interactive, cancel, move |cancel| {
        let candidates = names
            .iter()
            .map(|name| annotated(Candidate::new(Arc::clone(name)), kind))
            .collect();
        stream_candidates(candidates, &sink, cancel);
        sink.close();
    });
    let _ = job.await;
}

struct Listed {
    names: Arc<[Arc<str>]>,
    files: Arc<[(PathBuf, bool)]>,
    complete: bool,
}

/// A missing directory is empty until its stamp changes. Other errors leave a partial,
/// uncached listing. Returns `None` when cancelled.
async fn list_commands(
    vfs: &dyn Vfs,
    cpu: &CpuPool,
    dirs: Vec<PathBuf>,
    cancel: &CancelToken,
) -> Option<Listed> {
    let mut complete = true;
    let mut listed = Vec::with_capacity(dirs.len());
    for dir in dirs {
        match ned_platform::fs::if_present(cancellable(cancel, vfs.list_for_completion(&dir)).await.ok()?) {
            Ok(Some(entries)) => listed.push((dir, entries)),
            Ok(None) => {}
            Err(_) => complete = false,
        }
    }
    let Found {
        mut names,
        mut files,
        links,
        link_names,
    } = cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            runnable_names(&listed)
        })
        .await
        .ok()?;
    let targets = cancellable(cancel, vfs.stat_many(links.clone())).await.ok()?;
    cpu.run(Prio::Interactive, cancel.clone(), move |_| {
        for ((name, link), target) in link_names.into_iter().zip(links).zip(targets) {
            let runs = target.as_ref().is_some_and(runnable);
            files.push((link, runs));
            if runs {
                names.push(name);
            }
        }
        names.sort_unstable();
        names.dedup();
        Listed {
            names: Arc::from(names),
            files: Arc::from(files),
            complete,
        }
    })
    .await
    .ok()
}

async fn stream_variables(
    vfs: Arc<dyn Vfs>,
    cpu: CpuPool,
    env: Arc<EnvPolicy>,
    base: PathBuf,
    kind: Option<&'static str>,
    cancel: CancelToken,
    sink: CandidateSink,
) {
    let job = cpu.run(Prio::Interactive, cancel.clone(), move |_| {
        let mut vars: Vec<(Arc<str>, Option<PathBuf>)> = environment(&env)
            .into_iter()
            .map(|(name, value)| {
                // An empty value names no directory, though it would resolve to the prompt's.
                let path = (!value.is_empty()).then(|| resolve_dir(&value.to_string_lossy(), &base));
                (Arc::from(name.to_string_lossy()), path)
            })
            .collect();
        vars.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        vars.dedup_by(|a, b| a.0 == b.0);
        vars
    });
    let Ok(vars) = job.await else {
        sink.close();
        return;
    };
    let paths: Vec<PathBuf> = vars.iter().filter_map(|(_, path)| path.clone()).collect();
    let Ok(stats) = cancellable(&cancel, vfs.stat_many(paths)).await else {
        sink.close();
        return;
    };
    let job = cpu.run(Prio::Interactive, cancel, move |cancel| {
        // One stat per value with a path, in order.
        let mut stats = stats.into_iter();
        let candidates = vars
            .into_iter()
            .map(|(name, path)| {
                let dir = path.filter(|_| {
                    stats
                        .next()
                        .flatten()
                        .is_some_and(|stat| stat.kind == FileKind::Dir)
                });
                // The directory target tells `suffix` to append a slash.
                let candidate = match dir {
                    Some(dir) => Candidate::new(name).with_target(Target::Dir(dir)),
                    None => Candidate::new(name),
                };
                annotated(candidate, kind)
            })
            .collect();
        stream_candidates(candidates, &sink, cancel);
        sink.close();
    });
    let _ = job.await;
}

fn annotated(candidate: Candidate, kind: Option<&'static str>) -> Candidate {
    match kind {
        Some(kind) => candidate.with_annotation(kind),
        None => candidate,
    }
}

fn made(cx: &mut Cx<'_>) -> Made {
    Made {
        dir_only: false,
        ranks: Arc::new(crate::history::frecency_ranks(&cx.services().store)),
        extra: Vec::new(),
    }
}

async fn stream_files(
    vfs: Arc<dyn Vfs>,
    cpu: CpuPool,
    dir: PathBuf,
    made: Made,
    cancel: CancelToken,
    sink: CandidateSink,
) {
    let listings = match builtin::list(&*vfs, &dir, &cancel).await {
        Some(listed) => vec![Listing {
            shown: String::new(),
            dir,
            listed,
        }],
        None => Vec::new(),
    };
    builtin::deliver_listings(&cpu, listings, made, &cancel, sink).await;
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_provider(reg, SHELL_PRIORITY, Rc::new(Shell::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word_at(input: &str) -> Word {
        scan(input, ShellKind::Posix).word
    }

    #[test]
    fn the_first_word_and_the_first_after_an_operator_name_commands() {
        for prefix in [r#"CC="clang" "#, "CC='foo bar'xx ", "X=a'b' Y=2 "] {
            assert_eq!(word_at(&format!("{prefix}ma")), Word::Command(prefix.len()));
        }
        assert_eq!(word_at(""), Word::Command(0));
        assert_eq!(word_at("ech"), Word::Command(0));
        assert_eq!(word_at("  gi"), Word::Command(2));
        assert_eq!(word_at("make && gi"), Word::Command(8));
        assert_eq!(word_at("ls | gr"), Word::Command(5));
        assert_eq!(word_at("a;b"), Word::Command(2));
        assert_eq!(word_at("echo $(da"), Word::Command(7));
        assert_eq!(
            word_at("CC=clang CFLAGS=-O2 ma"),
            Word::Command(20),
            "assignments come before it"
        );
        assert_eq!(
            word_at("\"echo\" x"),
            Word::Path { start: 7, name: 7 },
            "after a quoted command"
        );
    }

    #[test]
    fn an_escape_or_a_quote_keeps_blanks_and_operators_in_the_word() {
        let scan = |input| scan(input, ShellKind::Posix);
        let path = |start, name, quote| Scan {
            word: Word::Path { start, name },
            quote,
            kind: ShellKind::Posix,
        };
        assert_eq!(scan(r"cat my\ no"), path(4, 4, Quote::Bare));
        assert_eq!(scan(r"cat a\;b\|c"), path(4, 4, Quote::Bare));
        assert_eq!(scan("cat \"my dir/a b"), path(5, 12, Quote::Double));
        assert_eq!(
            scan(r#"cat "a\"b c"#),
            path(5, 5, Quote::Double),
            "an escaped quote closes nothing"
        );
        assert_eq!(scan("cat 'it | x"), path(5, 5, Quote::Single));
        assert_eq!(
            scan("cat 'a b' c"),
            path(10, 10, Quote::Bare),
            "the closing quote ends the word"
        );
    }

    #[test]
    fn a_dollar_at_the_end_of_a_word_names_a_variable() {
        assert_eq!(word_at("echo $HO"), Word::Variable(6));
        assert_eq!(word_at("echo ${HO"), Word::Variable(7));
        assert_eq!(word_at("echo $"), Word::Variable(6));
        assert_eq!(word_at("$PA"), Word::Variable(1), "also as the first word");
        assert_eq!(word_at("cd a$B"), Word::Variable(5));
        assert_eq!(word_at("ls $HOME/"), Word::Path { start: 3, name: 9 });
        assert_eq!(word_at("echo \"$HO"), Word::Variable(7), "inside double quotes");
        assert_eq!(
            word_at("echo '$HO"),
            Word::Path { start: 6, name: 6 },
            "not inside single quotes"
        );
        assert_eq!(
            word_at(r"cat a\$b"),
            Word::Path { start: 4, name: 4 },
            "nor escaped"
        );
    }

    #[test]
    fn names_are_escaped_as_their_quotes_need_and_read_back() {
        let unquoted = |text: &str, quote| unquoted(text, ShellKind::Posix, quote, None);
        let name = r#"my notes (v2) & "it's" $x\y.txt"#;
        let bare = quoted(name, Quote::Bare);
        assert_eq!(bare, r#"my\ notes\ \(v2\)\ \&\ \"it\'s\"\ \$x\\y.txt"#);
        assert_eq!(
            quoted("a\tb|c;d<e>f*g!h`i#j", Quote::Bare),
            "a\\\tb\\|c\\;d\\<e\\>f\\*g\\!h\\`i\\#j"
        );
        let double = quoted(name, Quote::Double);
        assert_eq!(double, r#"my notes (v2) & \"it's\" \$x\\y.txt"#);
        assert_eq!(
            quoted(name, Quote::Single),
            r#"my notes (v2) & "it'\''s" $x'\\'y.txt"#
        );
        assert_eq!(
            quoted(r"a\';b", Quote::Single),
            r"a'\\''\'';b",
            "nor does fish read the backslash as an escape of the quote"
        );
        assert_eq!(
            quoted("a\nb", Quote::Bare),
            "a'\n'b",
            "a line break ends no command"
        );
        assert_eq!(quoted("plain-name_1.rs", Quote::Bare), "plain-name_1.rs");
        assert_eq!(unquoted(&bare, Quote::Bare), name);
        assert_eq!(unquoted(&double, Quote::Double), name);
        assert_eq!(
            unquoted(r"a\b", Quote::Double),
            r"a\b",
            "before another character the backslash stays"
        );
        assert_eq!(unquoted(r"a\ b", Quote::Single), r"a\ b");
    }

    #[test]
    fn posix_globs_stay_literal_in_completed_names_and_prefixes() {
        let name = "item[1]?.txt";
        let read = scan("cat sub/it", ShellKind::Posix);
        let escaped = read.fragment(name);
        assert_eq!(escaped, r"item\[1\]\?.txt");
        assert_eq!(unquoted(&escaped, read.kind, read.quote, None), name);
        assert_eq!(
            read.replacement("cat sub/it", 8..10, name, true),
            (8..10, escaped)
        );
        for input in ["cat 'it", "cat \"it"] {
            assert_eq!(scan(input, ShellKind::Posix).fragment(name), name);
        }
    }

    #[test]
    fn a_shell_prefix_reads_back_as_one_name() {
        for (kind, input, name) in [
            (ShellKind::Cmd, "type My", "My Notes & More"),
            (ShellKind::Cmd, r"type sub\My", "My 50% Notes"),
            (ShellKind::Cmd, r#"type "My"#, "My Notes & More"),
            (ShellKind::Nu, "cat sub/My", "My Notes"),
            (ShellKind::Pwsh, "cat My", "My $Notes"),
            (ShellKind::Pwsh, r#"cat "My"#, "My $Notes"),
            (ShellKind::PowerShell, "cat 'My", "My friend's ‘notes’"),
        ] {
            let read = scan(input, kind);
            let (range, prefix) = read.replacement(input, read.word.field()..input.len(), name, false);
            let line = format!("{}{prefix}", &input[..range.start]);
            let next = scan(&line, kind);
            assert_eq!(next.anchor(), read.anchor(), "{line}");
            let field = &line[next.word.field()..];
            assert_eq!(unquoted(field, kind, next.quote, None), name, "{line}");
        }
    }

    #[test]
    fn variables_in_a_directory_read_as_their_values() {
        let unquoted = |text: &str, quote, env| unquoted(text, ShellKind::Posix, quote, env);
        let env = [
            (OsString::from("DIR"), OsString::from("/tmp/d")),
            (OsString::from("SUB_1"), OsString::from("x")),
        ];
        let env = Some(&env[..]);
        assert_eq!(unquoted("$DIR/", Quote::Bare, env), "/tmp/d/");
        assert_eq!(unquoted("${DIR}/$SUB_1/", Quote::Bare, env), "/tmp/d/x/");
        assert_eq!(unquoted("$DIR/a b/", Quote::Double, env), "/tmp/d/a b/");
        assert_eq!(
            unquoted("$NONE/$/", Quote::Bare, env),
            "$NONE/$/",
            "unknown ones stay"
        );
        assert_eq!(
            unquoted(r"\$DIR/", Quote::Bare, env),
            "$DIR/",
            "an escaped one is no variable"
        );
        assert_eq!(unquoted("$DIR/", Quote::Single, env), "$DIR/");
        assert_eq!(unquoted("$DIR/", Quote::Bare, None), "$DIR/");
    }

    #[test]
    fn only_runnable_files_name_commands_and_links_are_followed() {
        let entry = |name: &str, kind: FileKind, mode: u32| DirEntry {
            name: name.into(),
            stat: Stat {
                kind,
                mode,
                ..Stat::default()
            },
            link_target: None,
        };
        let listed = vec![(
            PathBuf::from("/bin"),
            vec![
                entry("ls", FileKind::File, 0o755),
                entry("readme", FileKind::File, 0o644),
                entry("lib", FileKind::Dir, 0o755),
                entry("python", FileKind::Symlink, 0o777),
            ],
        )];
        let found = runnable_names(&listed);
        assert_eq!(found.names, [Arc::<str>::from("ls")]);
        assert_eq!(
            found.files,
            [
                (PathBuf::from("/bin/ls"), true),
                (PathBuf::from("/bin/readme"), false)
            ]
        );
        assert_eq!(found.links, [PathBuf::from("/bin/python")]);
        assert_eq!(found.link_names, [Arc::<str>::from("python")]);
    }
}
