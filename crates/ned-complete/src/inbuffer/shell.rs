// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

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
use ned_core::buffer::{Buffer, BufferKind};
use ned_core::command::args::cancellable;
use ned_core::keymap::map::ancestors;
use ned_core::list::index::Target;
use ned_core::prompt::{self, SHELL_MAP};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::shell::{self, ShellKind};
use ned_core::{CmdError, CmdResult, Cx, Editor};
use ned_match::{Pattern, PatternConfig};
use ned_platform::fs::{DirEntry, FileKind, Stat, Vfs};
use ned_platform::path::{Style, shown_in};
use ned_platform::remote::wsl::{self, Feature};
use ned_proc::{ChildContext, EnvPolicy};

use super::providers::{list_entries, resolve_dir, stream_candidates, stream_dir};
use super::{Acceptance, CompletionProvider, CompletionRequest, define_provider};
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

    /// The start of the fragment containing the field, before any directory.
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
    /// Start of the whole argument, including any earlier quoted fragments.
    argument: usize,
    word: Word,
    /// Quotes at the start and end of the field may differ within one filename.
    quote: Quote,
    end_quote: Quote,
    kind: ShellKind,
}

fn ends_command(c: char) -> bool {
    matches!(c, ';' | '|' | '&' | '(' | '`' | '\n')
}

fn ends_word(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')')
}

fn separator(kind: ShellKind, c: char) -> bool {
    c == '/' || (kind.is_windows() && c == '\\')
}

/// Reuse an escape or a closer before a slash, as in `dir\/file` or `"$DIR"/file`.
fn separator_len(kind: ShellKind, quote: Quote, following: &str) -> usize {
    let (quote, text) = match following.strip_prefix(quote.closing()) {
        Some(after) => (Quote::Bare, after),
        None => (quote, following),
    };
    let closer = following.len() - text.len();
    if text.starts_with(|c| separator(kind, c)) {
        return closer + 1;
    }
    if quote == Quote::Bare
        && let Some(escape) = quote.escape(kind)
        && let Some(after) = text.strip_prefix(escape)
        && after.starts_with(|c| separator(kind, c))
    {
        return closer + 2;
    }
    0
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
    scanner(kind)(input)
}

/// Each successive prefix ends at a later cursor. Restart at the current
/// word so quotes and escapes spanning a cursor are interpreted correctly.
fn scanner(kind: ShellKind) -> impl FnMut(&str) -> Scan {
    let mut command = true;
    let mut word_start = 0;
    move |input| {
        let mut start = word_start;
        let offset = word_start;
        let mut quote = Quote::Bare;
        let mut path_start = start;
        let mut path_quote = quote;
        let mut name = start;
        let mut chars = input[offset..].char_indices().peekable();

        while let Some((i, c)) = chars.next() {
            let i = offset + i;
            if separator(kind, c) {
                name = i + 1;
                path_start = start;
                path_quote = quote;
                continue;
            }
            if quote.escape(kind) == Some(c) {
                // An escaped slash still starts a path component.
                chars.next_if(|&(_, next)| !separator(kind, next));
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
            // Keep quotes before the first character, including a closing quote
            // in 'dir/'file. Later quotes belong to the name being replaced.
            if word_start == start || name == i {
                name = start;
                path_start = start;
                path_quote = quote;
            }
        }

        let text = &input[start..];
        let variable = if quote == Quote::Single {
            None
        } else {
            variable_at(text, quote.escape(kind))
        };
        let end_quote = quote;
        let word = if let Some(name) = variable {
            Word::Variable(start + name)
        } else {
            quote = path_quote;
            if command && !input[word_start..name].contains(|c| separator(kind, c)) {
                Word::Command(name)
            } else {
                Word::Path {
                    start: path_start,
                    name,
                }
            }
        };
        Scan {
            argument: word_start,
            word,
            quote,
            end_quote,
            kind,
        }
    }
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

fn unquoted(text: &str, kind: ShellKind, mut quote: Quote, env: Option<&[(OsString, OsString)]>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            _ if Some(c) == quote.escape(kind) => match rest.chars().next() {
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
            // A directory may span quoted and bare fragments of the same argument.
            '"' if quote == Quote::Bare => quote = Quote::Double,
            '\'' if quote == Quote::Bare && kind != ShellKind::Cmd => quote = Quote::Single,
            '"' if quote == Quote::Double => quote = Quote::Bare,
            '\'' if quote == Quote::Single => quote = Quote::Bare,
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
    /// Include earlier directory fragments in the popup's lookup context,
    /// even when accepting a prefix opens or closes quotes.
    fn anchor(self) -> usize {
        match self.word {
            Word::Variable(name) => name,
            Word::Command(_) | Word::Path { .. } => self.argument,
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
fn path_dir(input: &str, kind: ShellKind, base: &Path, env: Option<&[(OsString, OsString)]>) -> PathBuf {
    let dir = unquoted(input, kind, Quote::Bare, env);
    if kind.is_windows() {
        resolve_dir(&shown_in(&dir, Style::Windows), base)
    } else if matches!(kind, ShellKind::Posix | ShellKind::Fish)
        && dir.starts_with("~/")
        && !input.starts_with("~/")
    {
        // Quoting, escaping or variable expansion produced a literal tilde.
        resolve_dir(&format!("./{dir}"), base)
    } else {
        resolve_dir(&dir, base)
    }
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

fn shell_input(ed: &Editor, buffer: BufferId) -> Option<(Pos, &Buffer, ShellKind)> {
    let b = ed.buffers.get(buffer)?;
    let BufferKind::Prompt(id) = b.kind else {
        return None;
    };
    let start = prompt::buffer::input_start(ed, ed.prompts.get(id)?.view)?;
    Some((start, b, *b.ext.get::<ShellKind>()?))
}

fn input_before(ed: &Editor, buffer: BufferId, pos: Pos) -> Option<(Pos, String, Scan)> {
    let (start, b, kind) = shell_input(ed, buffer)?;
    let text = b.text();
    if !(start..=text.len()).contains(&pos) {
        return None;
    }
    let input = text.slice(start..pos).to_cow().into_owned();
    let read = scan(&input, kind);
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
        match input_before(ed, req.buffer, req.prefix.start) {
            Some((_, _, read)) => Cow::Owned(unquoted(text, read.kind, read.end_quote, None)),
            _ => Cow::Borrowed(text),
        }
    }

    fn insert_common(&self, cx: &mut Cx<'_>, req: &CompletionRequest, text: &str) -> CmdResult {
        insert(cx, req, text, None)
    }

    fn accept(
        &self,
        cx: &mut Cx<'_>,
        req: &CompletionRequest,
        candidate: &Candidate,
    ) -> Result<Acceptance, CmdError> {
        insert(cx, req, &candidate.text, Some(candidate))?;
        Ok(Acceptance::Done)
    }
}

struct Argument {
    range: Range<Pos>,
    text: String,
    back: usize,
}

impl Scan {
    fn directory(self, input: &str) -> &str {
        let prefix = &input[self.argument..self.word.field()];
        prefix
            .rfind(|c| separator(self.kind, c))
            .map_or("", |at| &prefix[..=at])
    }

    fn mixed(self) -> bool {
        self.argument + self.quote.closing().len() != self.word.anchor()
    }

    /// Candidates come from one lookup. A variable in single quotes is
    /// literal even if it looks like the directory at another cursor.
    fn compatible(self, primary: Scan, input: &str) -> bool {
        match (self.word, primary.word) {
            (Word::Variable(_), Word::Variable(_)) => true,
            (Word::Command(_), Word::Command(_)) => !self.mixed() && !primary.mixed(),
            (Word::Path { start, name }, Word::Path { start: a, name: b }) => {
                if self.mixed() || primary.mixed() {
                    return input[self.argument..name] == input[primary.argument..b];
                }
                let dir = &input[start..name];
                if matches!(self.kind, ShellKind::Posix | ShellKind::Fish)
                    && dir.starts_with("~/")
                    && (self.quote == Quote::Bare) != (primary.quote == Quote::Bare)
                {
                    return false;
                }

                // Backslashes separate directories in cmd and PowerShell, even inside quotes.
                let sensitive =
                    dir.contains(['$', '`', '^', '%']) || (!self.kind.is_windows() && dir.contains('\\'));
                dir == &input[a..b] && (self.quote == primary.quote || !sensitive)
            }
            _ => false,
        }
    }

    fn typed(self, before: &str) -> String {
        unquoted(&before[self.word.field()..], self.kind, self.quote, None)
    }

    /// A quote or brace can already be part of the replacement. Check the
    /// following space or separator separately so it is only inserted once.
    fn finish(self, input: &str, candidate: &Candidate, end: &mut Pos, text: &mut String) {
        let close = match self.word {
            Word::Path { .. } if candidate.text.ends_with('/') => return,
            Word::Command(_) | Word::Path { .. } => self.quote.closing(),
            Word::Variable(name) if input[..name].ends_with('{') => "}",
            Word::Variable(_) => "",
        };
        text.push_str(close);
        if input[*end..].starts_with(close) {
            *end += close.len();
        }

        let after = &input[*end..];
        let (keep, default) = match self.word {
            Word::Variable(_) if matches!(candidate.target, Some(Target::Dir(_))) => {
                (separator_len(self.kind, self.end_quote, after), '/')
            }
            Word::Variable(_) => return,
            _ => (usize::from(after.starts_with([' ', '\t'])), ' '),
        };
        if keep == 0 {
            text.push(default);
        } else {
            text.push_str(&after[..keep]);
            *end += keep;
        }
    }

    /// Remaining bytes of this name and the width of an existing path separator.
    fn component_tail(self, following: &str) -> Option<(&str, usize)> {
        if matches!(self.word, Word::Variable(_)) {
            let end = following.find(|c| !is_name_char(c)).unwrap_or(following.len());
            return Some((&following[..end], 0));
        }

        let boundary = |c| match c {
            '"' | '\'' => false,
            ';' | '`' if self.kind == ShellKind::Cmd => false,
            _ => ends_word(c) || ends_command(c),
        };
        let mut quote = self.end_quote;
        let mut chars = following.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            let slash = separator_len(self.kind, quote, &following[at..]);
            if slash != 0 {
                // Removing a quote transition here would change the next component.
                return (quote == self.end_quote).then_some((&following[..at], slash));
            }
            if quote.escape(self.kind) == Some(c) {
                chars.next();
                continue;
            }
            if quote.doubled(self.kind, c) && chars.next_if(|&(_, next)| next == c).is_some() {
                continue;
            }

            if quote == Quote::Bare {
                match c {
                    '"' => quote = Quote::Double,
                    '\'' if self.kind != ShellKind::Cmd => quote = Quote::Single,
                    _ if boundary(c) => return Some((&following[..at], 0)),
                    _ => {}
                }
            } else if following[at..].starts_with(quote.closing()) {
                // A closer inside a name can introduce another fragment.
                let after = &following[at + 1..];
                if quote == self.end_quote && (after.is_empty() || after.starts_with(boundary)) {
                    return Some((&following[..at], 0));
                }
                quote = Quote::Bare;
            }
        }
        Some((following, 0))
    }

    /// The replacement ends where this range starts. A non-empty range
    /// includes an existing separator to keep under the completed directory.
    fn continuation(
        self,
        input: &str,
        mut at: Pos,
        typed: &str,
        value: &str,
        complete: bool,
    ) -> Option<Range<Pos>> {
        let (tail, slash) = self.component_tail(&input[at..])?;
        if !tail.is_empty() {
            let name = value.strip_suffix('/').unwrap_or(value);
            if !complete {
                // Advance over the part of the common prefix already present.
                // Wait for a choice if the end of this name is still ambiguous.
                let extension = self.fragment(name.strip_prefix(typed)?);
                if !tail.starts_with(&extension) {
                    return None;
                }
                at += extension.len();
                if extension.len() != tail.len() {
                    return Some(at..at);
                }
            } else if name.strip_prefix(typed).is_some_and(|extension| {
                let tail = unquoted(tail, self.kind, self.end_quote, None);
                // The missing part may follow other letters already in place
                // (o|n.txt -> one.txt). An empty field can precede a new argument.
                extension.ends_with(&tail)
                    || (!typed.is_empty() && super::insert::gap(extension, &tail).is_some())
            }) {
                at += tail.len();
            } else if typed.is_empty()
                && self.end_quote == Quote::Bare
                && matches!(self.word, Word::Path { .. })
            {
                // An empty field can insert a new argument before the old one.
                return Some(at..at);
            } else {
                // Never overwrite a different name or split a quoted argument.
                return None;
            }
        }

        if slash == 0 || !complete {
            Some(at..at)
        } else {
            value.ends_with('/').then_some(at..at + slash)
        }
    }

    fn edit(
        self,
        input: &str,
        at: Pos,
        typed: &str,
        value: &str,
        candidate: Option<&Candidate>,
        whole_path: bool,
    ) -> Option<Argument> {
        // Expanding a unique name completes the component, but only accepting
        // the row should close the argument and add a space.
        let complete_name = candidate.is_some() || whole_path;
        let keep_open = candidate.is_none() || value.ends_with('/');
        let separator = self.continuation(input, at, typed, value, complete_name)?;
        let at = separator.start;
        let (before, following) = input.split_at(at);
        let mut range = self.word.field()..at;
        let mut ending = self;
        let mut back = 0;

        // Nu needs double quotes around the entire argument if it contains an apostrophe.
        let (mut range, mut text) = if complete_name
            && self.kind == ShellKind::Nu
            && self.quote == Quote::Single
            && value.contains('\'')
        {
            let dir = &before[self.word.anchor()..self.word.field()];
            range.start = self.word.anchor() - 1;
            let mut word = self.kind.quoted(&format!("{dir}{value}"));
            if self.end_quote == Quote::Single && !separator.is_empty() && following.starts_with('/') {
                // The old closing quote is beyond the next component. Nu
                // treats everything up to it literally. Without a closer we
                // cannot tell how much of the line to quote again.
                let (tail, _) = input[separator.end..].split_once('\'')?;
                let point = word.len() - 1;
                word.insert_str(point, &escaped(tail, '\\', "\\\""));
                range.end = separator.end + tail.len() + 1;
                return Some(Argument {
                    range,
                    back: word.len() - point,
                    text: word,
                });
            }

            if self.end_quote == Quote::Single && following.starts_with('\'') {
                // Keep point inside the new closing quote when the argument stays open.
                range.end += 1;
                ending.quote = Quote::Bare;
                back = usize::from(keep_open);
            } else {
                ending.quote = Quote::Double;
                word.pop();
            }
            (range, word)
        } else {
            self.replacement(before, range, value, candidate.is_some())
        };

        // A quoted fragment can start in this name and end in the next
        // component. Replacing the name must keep that component quoted.
        let reopen = (!complete_name || !separator.is_empty())
            && self.quote != self.end_quote
            && !following.is_empty()
            && !following.starts_with(self.end_quote.closing());
        if self.quote != self.end_quote {
            // Replacing a mixed name removes its quote transitions. Consume
            // the old closer and close the retained opening quote instead.
            let old = self.end_quote.closing();
            if following.starts_with(old) {
                range.end += old.len();
            }
            if !keep_open || !following.is_empty() || self.end_quote == Quote::Bare {
                let close = ending.quote.closing();
                text.push_str(close);
                ending.quote = Quote::Bare;
                if keep_open {
                    back = close.len();
                }
            }
        }

        let following = &input[range.end..];
        if let Some(candidate) = candidate {
            ending.finish(input, candidate, &mut range.end, &mut text);
        }
        // A quote opened for a partial word must not swallow later arguments.
        // Leave point inside the pair for the next component or acceptance.
        if self.quote == Quote::Bare
            && matches!(self.kind, ShellKind::Cmd | ShellKind::Nu)
            && keep_open
            && !following.is_empty()
            && let Some(quote @ ('"' | '\'')) = text.chars().next()
            && !following.starts_with(quote)
        {
            text.push(quote);
            back = 1;
        }

        if !separator.is_empty() {
            // A directory carries a slash of its own. Reuse the original
            // spelling, including a closing quote just before the separator.
            let start = text[..text.len() - back].strip_suffix('/')?.len();
            text.replace_range(start..start + 1, &input[range.end..separator.end]);
            range.end = separator.end;
        }
        if reopen {
            let quote = self.end_quote.closing();
            if back > 0 && text.ends_with(quote) {
                // Cmd or nu may have already opened the right quote.
                text.truncate(text.len() - back);
            } else {
                text.push_str(quote);
            }
            back = 0;
        }
        Some(Argument { range, text, back })
    }
}

fn insert(cx: &mut Cx<'_>, req: &CompletionRequest, value: &str, candidate: Option<&Candidate>) -> CmdResult {
    let ed = cx.editor();
    ed.flush(req.buffer);
    let (start, b, kind) = shell_input(ed, req.buffer).ok_or(CmdError::Cancelled)?;
    let view = ed.views.get(req.view).ok_or(CmdError::Cancelled)?;
    let point = view.sels.primary().head;
    if view.buffer != req.buffer
        || point != req.prefix.end
        || b.version() != req.version
        || req.prefix.start < start
    {
        return Err(CmdError::Cancelled);
    }

    let text = b.text();
    let input = text.slice(start..text.len()).to_cow();
    // M-SPC appends filters to the field. The original field still owns the edit.
    let before = &input[..point - start - req.filter_len];
    let primary = scan(before, kind);
    if primary.word.field() != req.prefix.start - start {
        return Err(CmdError::Cancelled);
    }
    let typed = primary.typed(before);
    let Some(main) = primary.edit(&input, point - start, &typed, value, candidate, req.whole_path) else {
        return if candidate.is_none() {
            Ok(())
        } else {
            Err(CmdError::user("The rest of the name does not match"))
        };
    };

    let index = view.sels.primary_index();
    let mut scan_to = scanner(kind);
    let mut edits = Vec::with_capacity(view.sels.len());
    let mut next = 0;
    let mut bytes = 0;
    let main_range = main.range.clone();
    let mut main = Some(main);
    for (i, cursor) in view.sels.as_slice().iter().enumerate() {
        let Some(at) = cursor.head.checked_sub(start) else {
            continue;
        };
        let arg = if i == index {
            main.take().ok_or(CmdError::Cancelled)?
        } else {
            let Some(end) = req.filter_start(cursor.head).and_then(|p| p.checked_sub(start)) else {
                continue;
            };
            let prior = &input[..end];
            let read = scan_to(prior);
            if !read.compatible(primary, &input) {
                continue;
            }
            let other = read.typed(prior);
            if !super::matches_prefix(&other, &typed, value) {
                continue;
            }
            let Some(arg) = read.edit(&input, at, &other, value, candidate, req.whole_path) else {
                continue;
            };
            if arg.range.start < next || super::insert::conflicts(&arg.range, &main_range) {
                continue;
            }
            arg
        };

        bytes += arg.text.len();
        if bytes > ned_core::edit::MAX_REPEATED {
            return Err(CmdError::user("The completed command would be too large"));
        }
        next = super::insert::next_field(&arg.range);
        edits.push((i, arg));
    }

    super::apply_completions(
        cx,
        req,
        edits.iter().map(|(i, arg)| {
            (
                *i,
                start + arg.range.start..start + arg.range.end,
                arg.text.as_str(),
                arg.back,
            )
        }),
    )
    .map(drop)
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
        let Scan {
            word, quote, kind, ..
        } = read;
        let directory = read.directory(&input);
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
            Word::Path { .. } if directory.contains('$') => {
                // Expand variables for lookup only. Keep the user's spelling in the prompt.
                let typed = directory.to_owned();
                let made = listed.then(|| made(cx));
                cx.spawn(TaskScope::Detached, "complete.shell.paths", move |_| {
                    Box::pin(async move {
                        let job = cpu.run(Prio::Interactive, req.cancel.clone(), move |_| {
                            path_dir(&typed, kind, &base, Some(&environment(&env)))
                        });
                        let Ok(dir) = job.await else {
                            sink.close();
                            return;
                        };
                        match made {
                            Some(made) => stream_files(vfs, cpu, dir, made, req.cancel, sink).await,
                            None => stream_dir(vfs, cpu, dir, req.cancel, sink).await,
                        }
                    })
                });
            }
            Word::Path { .. } => {
                let dir = path_dir(directory, kind, &base, None);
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
    fn scanning_successive_cursors_agrees_with_scanning_each_prefix() {
        for kind in [
            ShellKind::Posix,
            ShellKind::Fish,
            ShellKind::Cmd,
            ShellKind::PowerShell,
            ShellKind::Nu,
        ] {
            let command = r#"CC='two words' make x\ y "à ""b" ${HOME}/file | cat 'it''s' ; echo $VAR "#;
            let mut scan_to = scanner(kind);
            for at in command.char_indices().map(|(i, _)| i).chain([command.len()]) {
                let prefix = &command[..at];
                assert_eq!(scan_to(prefix), scan(prefix, kind), "{kind:?} {prefix:?}");
            }
        }
    }

    #[test]
    fn the_first_word_and_the_first_after_an_operator_name_commands() {
        for prefix in [r#"CC="clang" "#, "CC='foo bar'xx ", "X=a'b' Y=2 "] {
            assert_eq!(word_at(&format!("{prefix}ma")), Word::Command(prefix.len()));
        }
        assert_eq!(word_at(""), Word::Command(0));
        assert_eq!(word_at("ech"), Word::Command(0));
        assert_eq!(word_at("e'c'h"), Word::Command(0));
        assert_eq!(word_at("'ec'h"), Word::Command(1));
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
        let path = |start, name, quote: Quote| Scan {
            argument: start - quote.closing().len(),
            word: Word::Path { start, name },
            quote,
            end_quote: quote,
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
    fn the_lookup_keeps_earlier_quoted_directory_fragments() {
        let kind = ShellKind::Posix;
        let env = [(OsString::from("DIR"), OsString::from("some dir"))];
        let file = Candidate::new("one.txt");
        for (input, dir, expected) in [
            ("cat 'other/'on", "other/", "cat 'other/'one.txt "),
            ("cat 'other dir'/on", "other dir/", "cat 'other dir'/one.txt "),
            (
                r#"cat "$DIR"/'sub dir'/on"#,
                "some dir/sub dir/",
                r#"cat "$DIR"/'sub dir'/one.txt "#,
            ),
            (
                r#"cat '$DIR'/"sub dir/on"#,
                "$DIR/sub dir/",
                r#"cat '$DIR'/"sub dir/one.txt" "#,
            ),
        ] {
            let read = scan(input, kind);
            assert_eq!(read.anchor(), "cat ".len());
            assert_eq!(
                unquoted(read.directory(input), kind, Quote::Bare, Some(&env)),
                dir
            );

            let arg = read
                .edit(input, input.len(), "on", &file.text, Some(&file), false)
                .unwrap();
            let mut line = input.to_owned();
            line.replace_range(arg.range, &arg.text);
            assert_eq!(line, expected);
        }
    }

    #[test]
    fn a_directory_reuses_the_separator_and_leaves_point_ready_for_the_next_component() {
        for (kind, before, after, expected, rest) in [
            (ShellKind::Posix, "cat d", "/file", "cat dir/", "file"),
            (ShellKind::Posix, "cat d", r"\/file", r"cat dir\/", "file"),
            (ShellKind::Posix, "cat 'd", "ir/file'", "cat 'dir/", "file'"),
            (ShellKind::Posix, "cat 'd", "'/file", "cat 'dir'/", "file"),
            (ShellKind::Posix, "cat 'd'", "", "cat 'dir/", "'"),
            (ShellKind::Cmd, r"type sub\d", r"\file", "type sub\\dir\\", "file"),
            (ShellKind::Pwsh, "cat 'd", "\\file'", "cat 'dir\\", "file'"),
        ] {
            let line = format!("{before}{after}");
            let read = scan(before, kind);
            let entry = Candidate::new("dir/");
            for candidate in [Some(&entry), None] {
                let edit = read
                    .edit(
                        &line,
                        before.len(),
                        "d",
                        &entry.text,
                        candidate,
                        candidate.is_none(),
                    )
                    .unwrap();
                let point = edit.range.start + edit.text.len() - edit.back;
                let mut result = line.clone();
                result.replace_range(edit.range, &edit.text);
                assert_eq!(result.split_at(point), (expected, rest), "{line}");
            }
        }
    }

    #[test]
    fn a_name_can_reuse_its_escaped_tail_but_never_owns_the_next_argument() {
        let before = "cat my";
        let read = scan(before, ShellKind::Posix);
        let entry = Candidate::new("my file");
        let edit = |line| read.edit(line, before.len(), "my", &entry.text, Some(&entry), false);
        for line in [r"cat my\ file tail", "cat my file tail"] {
            let arg = edit(line).unwrap();
            let mut result = line.to_owned();
            result.replace_range(arg.range, &arg.text);
            let after = if line.contains('\\') { "tail" } else { "file tail" };
            assert_eq!(result, format!("cat 'my file' {after}"));
        }
        assert!(edit(r"cat my\ file.bak tail").is_none());
        assert!(edit("cat my/subpath").is_none());
    }

    #[test]
    fn a_quoted_directory_cannot_borrow_another_cursors_lookup() {
        let mut scan_to = scanner(ShellKind::Posix);
        let first = scan_to("cat 'other/'on");
        let second = scan_to("cat 'other/'on on");
        let input = "cat 'other/'on on 'other/'on";
        let third = scan_to(input);
        assert!(!first.compatible(second, input));
        assert!(!second.compatible(first, input));
        assert!(third.compatible(first, input));
    }

    #[test]
    fn only_a_bare_tilde_refers_to_the_shell_home() {
        let input = r#"cat '~/on' "~/on" ~/on"#;
        for kind in [ShellKind::Posix, ShellKind::Fish] {
            let single = scan("cat '~/on", kind);
            let double = scan(r#"cat '~/on' "~/on"#, kind);
            let bare = scan(input, kind);
            assert!(single.compatible(double, input));
            assert!(!single.compatible(bare, input));
            assert!(!bare.compatible(double, input));
        }
    }

    #[test]
    fn windows_backslashes_keep_quoted_and_bare_directories_compatible() {
        let input = r#"type "w\env\on" w\env\on"#;
        let at = r#"type "w\env\on"#.len();
        for kind in [ShellKind::Cmd, ShellKind::PowerShell, ShellKind::Pwsh] {
            let quoted = scan(&input[..at], kind);
            let bare = scan(input, kind);
            assert!(quoted.compatible(bare, input), "{kind:?}");
            assert!(bare.compatible(quoted, input), "{kind:?}");

            let file = Candidate::new("one.txt");
            let first = quoted
                .edit(input, at, "on", &file.text, Some(&file), false)
                .unwrap();
            let second = bare
                .edit(input, input.len(), "on", &file.text, Some(&file), false)
                .unwrap();
            let mut line = input.to_owned();
            line.replace_range(second.range, &second.text);
            line.replace_range(first.range, &first.text);
            assert_eq!(line, r#"type "w\env\one.txt" w\env\one.txt "#);
        }

        let input = r#"cat "w\env/on" w\env/on"#;
        let quoted = scan(r#"cat "w\env/on"#, ShellKind::Posix);
        assert!(!quoted.compatible(scan(input, ShellKind::Posix), input));
    }

    #[test]
    fn nu_requotes_a_directory_without_swallowing_the_next_argument() {
        let input = "cat 'w/o' tail";
        let at = "cat 'w/o".len();
        let read = scan(&input[..at], ShellKind::Nu);
        for (value, expected, point) in [
            ("o'brien/", r#"cat "w/o'brien/" tail"#, r#"cat "w/o'brien/"#),
            (
                "o'brien.txt",
                r#"cat "w/o'brien.txt" tail"#,
                r#"cat "w/o'brien.txt" "#,
            ),
        ] {
            let arg = read
                .edit(input, at, "o", value, Some(&Candidate::new(value)), false)
                .unwrap();
            let mut line = input.to_owned();
            let head = arg.range.start + arg.text.len() - arg.back;
            line.replace_range(arg.range, &arg.text);
            assert_eq!(line, expected);
            assert_eq!(&line[..head], point);
        }
    }

    #[test]
    fn nu_requotes_an_existing_suffix_only_up_to_its_closer() {
        let before = "cat 'z/o";
        let read = scan(before, ShellKind::Nu);
        let entry = Candidate::new("o'brien/");
        let edit = |line| read.edit(line, before.len(), "o", &entry.text, Some(&entry), false);
        let input = r#"cat 'z/o/a "b"\c/$n' tail"#;
        let arg = edit(input).unwrap();
        let point = arg.range.start + arg.text.len() - arg.back;
        let mut result = input.to_owned();
        result.replace_range(arg.range, &arg.text);
        assert_eq!(result, r#"cat "z/o'brien/a \"b\"\\c/$n" tail"#);
        assert_eq!(&result[..point], r#"cat "z/o'brien/"#);
        assert!(edit("cat 'z/o/file.txt tail").is_none());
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
