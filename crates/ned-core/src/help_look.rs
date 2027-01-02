// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Help pages and previews share display-only markup. Search, copy and clicks use
//! the original text. Keep the parser in sync with the describe commands' output.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FaceId, LanguageId, Pos, Prio, Version, ViewId};
use ned_display::UnderlineKind;
use ned_text::{DecorFilter, DecorKind, DecorLayer, DecorScope, Decoration, Gravity};
use rustc_hash::FxHashSet;

use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::event::bus::{Scope, Subscription};
use crate::event::kinds::EventKind;
use crate::face::{BoxSpec, ColorRef, FaceSpec, Underline, Weight, palette_face};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::task::TaskScope;
use crate::syntax::languages::{self, languages};
use crate::syntax::snippet::SnippetFaces;
use crate::value::{Callback, Handle, Value};

pub const KEY_FACE: &str = "help-key";
pub const HEADING_FACES: [&str; 3] = ["help-heading-1", "help-heading-2", "help-heading-3"];
pub const BLOCK_FACE: &str = "help-code-block";
pub const CODE_FACE: &str = "help-code";
pub const LINK_FACE: &str = "help-link";
pub const LINK_HOVER_FACE: &str = "help-link-hover";
pub const VALUE_FACE: &str = "help-value";

const MODE: &str = "help-page";
const NAMESPACE: &str = "help.look";
const HOVER_NAMESPACE: &str = "help.link-hover";
/// The column of the commands of the help map's page (`help.help`), after its keys.
const HELP_MAP_COMMAND: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Heading(u8),
    Markup,
    Key,
    Code,
    /// A whole line of a code block in the language named (empty: none).
    Block(Arc<str>),
    Link,
    Value,
}

const MODIFIERS: [&str; 5] = ["C-", "M-", "S-", "s-", "H-"];
const NAMED_KEYS: [&str; 7] = ["RET", "TAB", "SPC", "ESC", "DEL", "LFD", "NUL"];

fn is_base(base: &str) -> bool {
    let mut chars = base.chars();
    let single = chars.next().is_some() && chars.next().is_none();
    let angled = base.len() > 2
        && base.starts_with('<')
        && base.ends_with('>')
        && base[1..base.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    single || angled || NAMED_KEYS.contains(&base)
}

/// A lone character can continue a key sequence in prose but cannot start one.
fn starts_keys(token: &str) -> bool {
    let mut base = token;
    let mut modified = false;
    while let Some(rest) = MODIFIERS.iter().find_map(|m| base.strip_prefix(m)) {
        if rest.is_empty() {
            break;
        }
        base = rest;
        modified = true;
    }
    if modified {
        is_base(base)
    } else {
        token.chars().count() > 1 && is_base(token)
    }
}

fn continues_keys(token: &str) -> bool {
    starts_keys(token) || token.chars().count() == 1
}

fn words(line: &str, range: Range<usize>) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = None;
    for (at, c) in line[range.clone()].char_indices() {
        let at = range.start + at;
        match (c == ' ', start) {
            (true, Some(s)) => {
                out.push(s..at);
                start = None;
            }
            (false, None) => start = Some(at),
            _ => {}
        }
    }
    if let Some(s) = start {
        out.push(s..range.end);
    }
    out
}

/// Try the whole key first because punctuation may be the key itself.
fn trimmed(line: &str, word: Range<usize>, key: fn(&str) -> bool) -> Option<Range<usize>> {
    if key(&line[word.clone()]) {
        return Some(word);
    }
    let text = &line[word.clone()];
    let inner = text.trim_start_matches(['(', '"', '\'']);
    let start = word.end - inner.len();
    let inner = inner.trim_end_matches([',', '.', ';', ':', ')', '"', '\'', '!', '?']);
    let range = start..start + inner.len();
    (!inner.is_empty() && key(inner)).then_some(range)
}

fn prose_keys(line: &str, range: Range<usize>, out: &mut Vec<Range<usize>>) {
    let words = words(line, range);
    let mut k = 0;
    while k < words.len() {
        let Some(first) = trimmed(line, words[k].clone(), starts_keys) else {
            k += 1;
            continue;
        };
        let mut ended = first.end != words[k].end;
        out.push(first);
        k += 1;
        while !ended && k < words.len() {
            let Some(next) = trimmed(line, words[k].clone(), continues_keys) else {
                break;
            };
            ended = next.end != words[k].end;
            out.push(next);
            k += 1;
        }
    }
}

fn all_keys(line: &str, range: Range<usize>) -> Option<Vec<Range<usize>>> {
    let words = words(line, range);
    let first = words.first()?;
    let keys = starts_keys(&line[first.clone()]) || words.len() == 1 && continues_keys(&line[first.clone()]);
    (keys && words[1..].iter().all(|w| continues_keys(&line[w.clone()]))).then_some(words)
}

fn is_command(word: &str) -> bool {
    word.contains('.')
        && !word.starts_with('.')
        && !word.ends_with('.')
        && word
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

struct Parser {
    out: Vec<(Range<usize>, Part)>,
    fence: Option<Arc<str>>,
    examples: bool,
    /// A title may follow a key description when its command page is appended.
    preamble: bool,
}

impl Parser {
    fn new() -> Parser {
        Parser {
            out: Vec::new(),
            fence: None,
            examples: false,
            preamble: true,
        }
    }

    fn push(&mut self, at: usize, range: Range<usize>, part: Part) {
        self.out.push((at + range.start..at + range.end, part));
    }

    fn line(&mut self, at: usize, text: &str, next: Option<&str>) {
        let whole = 0..text.len();
        if text.is_empty() && self.fence.is_none() {
            return;
        }
        let preamble = std::mem::take(&mut self.preamble);
        if let Some(fence) = text.trim_start().strip_prefix("```") {
            let lang = match self.fence.take() {
                Some(lang) => lang,
                None => {
                    let lang: Arc<str> = Arc::from(fence.trim());
                    self.fence = Some(Arc::clone(&lang));
                    lang
                }
            };
            // Hidden fences still form the top and bottom rows of the block background.
            self.push(at, whole.clone(), Part::Markup);
            self.push(at, whole, Part::Block(lang));
            return;
        }
        if let Some(lang) = &self.fence {
            let lang = Arc::clone(lang);
            self.push(at, whole, Part::Block(lang));
            return;
        }
        if self.examples && text.starts_with("  ") {
            let lang = if text.trim_start().starts_with("ned.") {
                "lua"
            } else {
                "toml"
            };
            self.push(at, whole, Part::Block(Arc::from(lang)));
            // A key's page has the line that rebinds it between its first line and its command's page.
            self.preamble = preamble;
            return;
        }
        self.examples = false;
        if let Some(hashes) = text
            .split_once(' ')
            .map(|(h, _)| h)
            .filter(|h| !h.is_empty() && h.len() <= HEADING_FACES.len() && h.bytes().all(|b| b == b'#'))
        {
            let level = u8::try_from(hashes.len()).unwrap_or(1);
            self.push(at, 0..hashes.len() + 1, Part::Markup);
            self.inline(at, text, hashes.len() + 1..text.len(), Some(Part::Heading(level)));
            return;
        }
        if self.label(at, text, next) {
            self.preamble = preamble;
            return;
        }
        if self.described_line(at, text) || preamble && self.title(at, text) {
            return;
        }
        self.inline(at, text, whole, None);
    }

    fn label(&mut self, at: usize, text: &str, next: Option<&str>) -> bool {
        let indented_next = next.is_some_and(|l| l.starts_with("  ") && !l.trim().is_empty());
        if !text.ends_with(':') || text.starts_with([' ', '-', '#']) || text.len() > 80 || !indented_next {
            return false;
        }
        self.examples =
            text.contains("init.lua") || text.contains("settings.toml") || text.starts_with("For one ");
        self.inline(at, text, 0..text.len(), Some(Part::Heading(3)));
        true
    }

    fn title(&mut self, at: usize, text: &str) -> bool {
        let Some((name, rest)) = text.split_once(" is ") else {
            return false;
        };
        if name.contains(' ') || name.is_empty() || starts_keys(name) {
            return false;
        }
        self.push(at, 0..name.len(), Part::Heading(1));
        let rest_at = name.len() + " is ".len();
        match rest.strip_prefix("an option: ") {
            Some(ty) => {
                let start = rest_at + "an option: ".len();
                let ty = ty.strip_suffix('.').unwrap_or(ty);
                self.push(at, start..start + ty.len(), Part::Value);
            }
            None => self.inline(at, text, rest_at..text.len(), None),
        }
        true
    }

    fn described_line(&mut self, at: usize, text: &str) -> bool {
        if let Some(list) = text
            .strip_prefix("It is bound to ")
            .or_else(|| text.strip_prefix("In other keymaps it is bound to "))
        {
            // `KEYS (layer, class)` or `KEYS in MAPS (class)`.
            let mut start = text.len() - list.len();
            while let Some(open) = text[start..].find(" (") {
                // Inside a prefix map, even the first key of a sequence can be a plain character.
                let end = text[start..start + open].find(" in ").unwrap_or(open);
                let keys = words(text, start..start + end);
                if !keys.is_empty() && keys.iter().all(|k| continues_keys(&text[k.clone()])) {
                    keys.into_iter().for_each(|k| self.push(at, k, Part::Key));
                }
                let Some(close) = text[start + open..].find(')') else {
                    break;
                };
                start += open + close + 1;
                start += text[start..].len() - text[start..].trim_start_matches([',', ' ']).len();
            }
            return true;
        }
        for verb in [" runs ", " is a prefix key", " is undefined"] {
            if let Some(end) = text.find(verb)
                && let Some(keys) = all_keys(text, 0..end)
            {
                self.preamble = true;
                keys.into_iter().for_each(|k| self.push(at, k, Part::Key));
                self.inline(at, text, end..text.len(), None);
                return true;
            }
        }
        if let Some(class) = text.rfind("  [").filter(|&at| {
            at > 2 && text.starts_with("  ") && !text[2..at].trim().is_empty() && text.ends_with(']')
        }) {
            // A keymap's entry: `  KEYS  BINDING  [class, shadows …]`.
            let body = 2..class;
            let keys_end = text[body.clone()].find("  ").map_or(class, |end| 2 + end);
            if let Some(keys) = all_keys(text, 2..keys_end) {
                keys.into_iter().for_each(|k| self.push(at, k, Part::Key));
                return true;
            }
        }
        let words = words(text, 0..text.len());
        if let [key, command, ..] = &words[..]
            && key.start == 0
            && command.start >= HELP_MAP_COMMAND
            && continues_keys(&text[key.clone()])
            && is_command(&text[command.clone()])
        {
            // The help map's `KEY  COMMAND  summary`.
            self.push(at, key.clone(), Part::Key);
            self.inline(at, text, command.end..text.len(), None);
            return true;
        }
        for label in ["Value: ", "Default: "] {
            if let Some(value) = text.strip_prefix(label) {
                let start = label.len();
                let end = match value.rfind(" (").filter(|_| text.ends_with(')')) {
                    Some(paren) => start + paren,
                    None => text.len(),
                };
                self.push(at, start..end, Part::Value);
                return true;
            }
        }
        if let Some(flags) = text.strip_prefix("Flags: ") {
            let mut at_flag = text.len() - flags.len();
            for flag in flags.split(", ") {
                self.push(at, at_flag..at_flag + flag.len(), Part::Value);
                at_flag += flag.len() + ", ".len();
            }
            return true;
        }
        if text.starts_with("Values: ") {
            for literal in literals(text) {
                self.push(at, literal, Part::Value);
            }
            return true;
        }
        false
    }

    fn inline(&mut self, at: usize, text: &str, range: Range<usize>, around: Option<Part>) {
        if let Some(part) = around {
            self.push(at, range.clone(), part);
        }
        let mut plain = range.start;
        let mut rest = range.start;
        while let Some(open) = text[rest..range.end].find('`') {
            let open = rest + open;
            let Some(len) = text[open + 1..range.end].find('`') else {
                break;
            };
            let close = open + 1 + len;
            self.prose(at, text, plain..open);
            self.push(at, open..open + 1, Part::Markup);
            self.push(at, close..close + 1, Part::Markup);
            let code = open + 1..close;
            if text[close + 1..].starts_with(" page") {
                self.push(at, code, Part::Link);
            } else if let Some(keys) = all_keys(text, code.clone()) {
                keys.into_iter().for_each(|k| self.push(at, k, Part::Key));
            } else {
                self.push(at, code, Part::Code);
            }
            plain = close + 1;
            rest = close + 1;
        }
        self.prose(at, text, plain..range.end);
    }

    fn prose(&mut self, at: usize, text: &str, range: Range<usize>) {
        let mut keys = Vec::new();
        let mut start = range.start;
        while let Some(found) = ["https://", "http://"]
            .iter()
            .filter_map(|scheme| text[start..range.end].find(scheme))
            .min()
        {
            let url = start + found;
            let len = text[url..range.end]
                .find(|c: char| c.is_whitespace() || matches!(c, '>' | ')' | '"'))
                .unwrap_or(range.end - url);
            let len = text[url..url + len].trim_end_matches(['.', ',']).len();
            prose_keys(text, start..url, &mut keys);
            self.push(at, url..url + len, Part::Link);
            start = url + len;
        }
        prose_keys(text, start..range.end, &mut keys);
        for key in keys {
            self.push(at, key, Part::Key);
        }
    }
}

fn literals(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        let end = if c == '"' {
            let end = text[start + 1..].find('"').map_or(text.len(), |e| start + 2 + e);
            out.push(start..end);
            end
        } else if c.is_alphanumeric() || c == '-' {
            let end = text[start..]
                .find(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '.' | '_')))
                .map_or(text.len(), |e| start + e);
            let word = text[start..end].trim_end_matches('.');
            let number = word
                .strip_prefix('-')
                .unwrap_or(word)
                .starts_with(|c: char| c.is_ascii_digit())
                && word.parse::<f64>().is_ok();
            if number || matches!(word, "true" | "false" | "nil") {
                out.push(start..start + word.len());
            }
            end
        } else {
            continue;
        };
        while chars.next_if(|&(at, _)| at < end).is_some() {}
    }
    out
}

pub(crate) fn parts(text: &str) -> Vec<(Range<usize>, Part)> {
    let mut parser = Parser::new();
    let lines: Vec<(usize, &str)> = text
        .split_inclusive('\n')
        .scan(0, |at, line| {
            let start = *at;
            *at += line.len();
            Some((start, line.trim_end_matches('\n')))
        })
        .collect();
    for (n, &(at, line)) in lines.iter().enumerate() {
        let next = lines.get(n + 1).map(|&(_, l)| l);
        parser.line(at, line, next);
    }
    parser.out
}

/// Hidden byte ranges take no cells when wrapping a preview.
pub fn hidden(text: &str) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = parts(text)
        .into_iter()
        .filter_map(|(range, part)| (part == Part::Markup).then_some(range))
        .collect();
    out.sort_by_key(|range| range.start);
    out
}

struct Faces {
    key: Option<FaceId>,
    headings: [Option<FaceId>; 3],
    block: Option<FaceId>,
    code: Option<FaceId>,
    link: Option<FaceId>,
    value: Option<FaceId>,
}

impl Faces {
    fn of(ed: &Editor) -> Faces {
        let id = |name: &str| ed.reg.faces.id(name);
        Faces {
            key: id(KEY_FACE),
            headings: HEADING_FACES.map(id),
            block: id(BLOCK_FACE),
            code: id(CODE_FACE),
            link: id(LINK_FACE),
            value: id(VALUE_FACE),
        }
    }
}

fn decoration(range: Range<Pos>, kind: DecorKind, priority: i32) -> Decoration {
    Decoration {
        range,
        kind,
        priority,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

struct Drawn(Version);

#[derive(Default)]
struct Asked(FxHashSet<LanguageId>);

/// Exclude fences because the language parser treats them as syntax errors.
fn blocks(parts: &[(Range<usize>, Part)]) -> Vec<(Range<usize>, Arc<str>)> {
    let mut out: Vec<(Range<usize>, Arc<str>)> = Vec::new();
    let mut fence = 0..0;
    for (range, part) in parts {
        if matches!(part, Part::Markup) {
            fence = range.clone();
        }
        let Part::Block(lang) = part else {
            continue;
        };
        if fence == *range && !range.is_empty() {
            continue;
        }
        match out.last_mut() {
            // Adjacent lines are one newline byte apart.
            Some((block, last)) if last == lang && range.start == block.end + 1 => block.end = range.end,
            _ => out.push((range.clone(), Arc::clone(lang))),
        }
    }
    out
}

/// Only inserted breaks shift byte offsets. Breaks replacing spaces do not.
fn added_breaks(source: &str, shown: &str) -> Option<Vec<usize>> {
    let source = source.as_bytes();
    let mut added = Vec::new();
    let mut at = 0;
    for &byte in shown.as_bytes() {
        match source.get(at) {
            Some(&was) if was == byte || (was == b' ' && byte == b'\n') => at += 1,
            _ if byte == b'\n' => added.push(at),
            _ => return None,
        }
    }
    (at == source.len()).then_some(added)
}

/// Values and inline code span breaks. Block parts stay one per line.
fn shown_parts(source: Option<&str>, shown: &str) -> Vec<(Range<usize>, Part)> {
    let Some((source, added)) = source.and_then(|s| Some((s, added_breaks(s, shown)?))) else {
        return parts(shown);
    };
    // A break added at a part's start goes before the part, one at its end after it.
    let start = |at: usize| at + added.partition_point(|&b| b <= at);
    let end = |at: usize| at + added.partition_point(|&b| b < at);
    let mut out = Vec::new();
    for (range, part) in parts(source) {
        let shown_start = start(range.start);
        let range = shown_start..end(range.end).max(shown_start);
        if let Part::Block(_) = part {
            let mut line = range.start;
            for (at, _) in shown[range.clone()].match_indices('\n') {
                out.push((line..range.start + at, part.clone()));
                line = range.start + at + 1;
            }
            out.push((line..range.end, part));
        } else {
            out.push((range, part));
        }
    }
    out
}

fn decorations(
    ed: &mut Editor,
    text: &str,
    parts: &[(Range<usize>, Part)],
    wanted: &mut Vec<LanguageId>,
) -> Vec<Decoration> {
    let faces = Faces::of(ed);
    let mut out = Vec::new();
    let face = |face: Option<FaceId>, range: &Range<usize>, priority, out: &mut Vec<Decoration>| {
        if let Some(face) = face {
            out.push(decoration(range.clone(), DecorKind::Highlight { face }, priority));
        }
    };
    for (range, part) in parts {
        match part {
            Part::Heading(level) => {
                let level = usize::from(*level).clamp(1, HEADING_FACES.len()) - 1;
                face(faces.headings[level], range, 20, &mut out);
            }
            Part::Markup => {
                let conceal = DecorKind::Conceal { replacement: None };
                out.push(decoration(range.clone(), conceal, 0));
            }
            Part::Key => face(faces.key, range, 30, &mut out),
            Part::Code => face(faces.code, range, 10, &mut out),
            Part::Link => face(faces.link, range, 30, &mut out),
            Part::Value => face(faces.value, range, 30, &mut out),
            Part::Block(_) => {
                if let Some(face) = faces.block {
                    let line = range.start..range.start;
                    out.push(decoration(line, DecorKind::LineFace { face }, 0));
                }
            }
        }
    }
    for (block, lang) in blocks(parts) {
        if lang.is_empty() {
            continue;
        }
        match SnippetFaces::named(ed, &lang) {
            Some(snippets) => {
                for (range, face) in snippets.highlight(&text[block.clone()], 0..block.len()) {
                    let range = block.start + range.start..block.start + range.end;
                    out.push(decoration(range, DecorKind::Highlight { face }, 5));
                }
            }
            None => wanted.extend(languages(ed).for_injection(&lang)),
        }
    }
    out
}

struct Unbroken(Arc<str>);

/// Parse the original page so highlighting survives breaks inserted to fit the preview float.
pub fn decorate_broken(cx: &mut Cx<'_>, buffer: BufferId, page: &str) {
    if let Some(b) = cx.editor().buffers.get_mut(buffer) {
        b.ext.insert(Unbroken(Arc::from(page)));
    }
    decorate(cx, buffer);
}

pub fn decorate(cx: &mut Cx<'_>, buffer: BufferId) {
    let ed = cx.editor();
    let ns = crate::decor::namespace(ed, NAMESPACE);
    ed.flush(buffer);
    let Some((text, version, unbroken)) = ed.buffers.get(buffer).map(|b| {
        let text = b.text();
        let unbroken = b.ext.get::<Unbroken>().map(|u| Arc::clone(&u.0));
        (
            text.slice(0..text.len()).to_cow().into_owned(),
            b.version(),
            unbroken,
        )
    }) else {
        return;
    };
    let mut wanted = Vec::new();
    let parts = shown_parts(unbroken.as_deref(), &text);
    let decorations = decorations(ed, &text, &parts, &mut wanted);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, decorations);
        b.ext.insert(Drawn(version));
    }
    let asked = ed.ext.get_or_default::<Asked>();
    wanted.retain(|id| asked.0.insert(*id));
    if wanted.is_empty() {
        return;
    }
    cx.spawn(
        TaskScope::Detached,
        "help.look languages",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                for id in wanted {
                    if let Err(err) = languages::prepare_at(&core, id, Prio::Background).await {
                        tracing::debug!(target: "ned_core", "a help page's code block: {err}");
                    }
                }
                let _ = core.update(redraw);
            })
        },
    );
}

fn redraw(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(mode) = ed.reg.modes.id(MODE) else {
        return;
    };
    let buffers: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, b)| b.major == mode)
        .map(|(id, _)| id)
        .collect();
    for buffer in buffers {
        decorate(cx, buffer);
    }
}

/// Other writers can replace the text without updating the decorations.
fn on_change(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(&Value::Handle(Handle::Buffer(buffer))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let mode = ed.reg.modes.id(MODE);
    let stale = ed.buffers.get(buffer).is_some_and(|b| {
        Some(b.major) == mode && b.ext.get::<Drawn>().is_none_or(|drawn| drawn.0 != b.version())
    });
    if stale {
        decorate(cx, buffer);
    }
    Ok(Value::Nil)
}

fn link_at(ed: &mut Editor, buffer: BufferId, view: ViewId, p: Pos) -> Option<Range<Pos>> {
    let ns = crate::decor::namespace(ed, NAMESPACE);
    let link = ed.reg.faces.id(LINK_FACE)?;
    let filter = DecorFilter {
        view: Some(view),
        layer: DecorLayer::Paint,
        namespaces: Some(vec![ns]),
    };
    let b = ed.buffers.get(buffer)?;
    b.decor()
        .query(p..p + 1, &filter)
        .find(|(range, _, d)| {
            matches!(d.kind, DecorKind::Highlight { face } if face == link) && range.contains(&p)
        })
        .map(|(range, _, _)| range)
}

#[derive(Default)]
struct Hovered(Option<(ViewId, BufferId, Range<Pos>)>);

pub fn hover(ed: &mut Editor, at: Option<(ViewId, Pos)>) {
    let target = at.and_then(|(view, p)| {
        let buffer = ed.views.get(view)?.buffer;
        let link = link_at(ed, buffer, view, p)?;
        Some((view, buffer, link))
    });
    let hovered = ed.ext.get_or_default::<Hovered>();
    if hovered.0 == target {
        return;
    }
    let left = std::mem::replace(&mut hovered.0, target.clone());
    let ns = crate::decor::namespace(ed, HOVER_NAMESPACE);
    if let Some((_, buffer, _)) = left
        && let Some(b) = ed.buffers.get_mut(buffer)
    {
        b.derived().decor.replace(ns, None, Vec::new());
    }
    let (Some((view, buffer, link)), Some(face)) = (target, ed.reg.faces.id(LINK_HOVER_FACE)) else {
        return;
    };
    if let Some(b) = ed.buffers.get_mut(buffer) {
        let underline = Decoration {
            scope: DecorScope::View(view),
            ..decoration(link, DecorKind::Highlight { face }, 40)
        };
        b.derived().decor.replace(ns, None, vec![underline]);
    }
}

fn inheriting(ed: &mut Editor, parent: &str, spec: FaceSpec) -> FaceSpec {
    FaceSpec {
        inherit: smallvec::smallvec![crate::face::ensure_face(ed, parent)],
        ..spec
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferChanged,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(on_change)),
        owner: reg.unit(),
    });
    let chip = |fg: &str| FaceSpec {
        boxed: Some(BoxSpec {
            color: Some(ColorRef::Palette(Arc::from("bg-strong"))),
            width: 1,
        }),
        ..palette_face(Some(fg), Some("bg-alt"))
    };
    let key = chip("fg");
    let key = inheriting(reg.editor(), "help-key-binding", key);
    reg.face(KEY_FACE, key);
    for (level, name) in HEADING_FACES.iter().enumerate() {
        let heading = FaceSpec {
            weight: Some(Weight(700)),
            ..FaceSpec::default()
        };
        let heading = inheriting(reg.editor(), &format!("outline-{}", level + 1), heading);
        reg.face(name, heading);
    }
    reg.face(BLOCK_FACE, palette_face(None, Some("bg-subtle")));
    reg.face(CODE_FACE, palette_face(Some("cyan"), None));
    reg.face(LINK_FACE, palette_face(Some("accent"), None));
    let underline = FaceSpec {
        underline: Some(Underline {
            kind: UnderlineKind::Line,
            color: None,
        }),
        ..FaceSpec::default()
    };
    reg.face(LINK_HOVER_FACE, underline);
    let value = chip("cyan");
    reg.face(VALUE_FACE, value);
    Ok(())
}
