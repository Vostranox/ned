// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! LSP completions use the server's snapshot. Map edits through changes made since the request.
//! An incomplete list needs a fresh request as the user types. Filtering it can miss matches.

mod import;
mod label;

use std::iter;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, Pos, Prio, Version};
use ned_complete::inbuffer::{
    Acceptance, CompletionProvider, CompletionRequest, ItemInfo, ItemKind, define_provider, insert_word,
    matching_symbols, word_suffix,
};
use ned_complete::snippet;
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink};
use ned_core::buffer::Buffer;
use ned_core::edit::{Caps, EditError, Origin, readonly};
use ned_core::list::Target;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::language_def;
use ned_core::syntax::snippet::SnippetFaces;
use ned_core::{CmdError, Cx, Editor, TaskScope, Value};
use ned_lsp::PositionEncoding;
use ned_lsp::lsp_types::{
    self, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, Documentation,
    InsertTextFormat, InsertTextMode, request as req,
};
use ned_text::{Assoc, ChangeSet, RegionState, Selection, Text};

use self::label::Builder;
use crate::attach;
use crate::util::{symbol_bounds, symbol_char};

/// The provider's priority: between the paths' (200) and the words' (100).
pub const PRIORITY: i32 = 150;

#[derive(Debug, PartialEq)]
struct Source {
    synced: attach::Synced,
    serial: u64,
    prefix_start: Pos,
    point: Pos,
    encoding: PositionEncoding,
}

/// The main edit and any extra edits count bytes in the same answer's text.
#[derive(Clone, Debug, PartialEq)]
struct Insertion {
    source: Arc<Source>,
    text: String,
    snippet: bool,
    adjust_indent: bool,
    range: Option<Range<Pos>>,
    /// None means the server's edit ranges could not be used.
    additional: Option<Vec<Edit>>,
    unresolved: Option<Box<CompletionItem>>,
    info: ItemInfo,
    doc: Option<Arc<str>>,
}

struct LspCompletion;

pub(crate) fn apply_snippets(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    ned_lua::unit::apply_after_reload(cx, attach::SNIPPETS.name, |cx| {
        ned_complete::inbuffer::popup::refilter(cx, LspCompletion.name());
    });
    Ok(Value::Nil)
}

impl CompletionProvider for LspCompletion {
    fn name(&self) -> &str {
        "lsp"
    }

    fn suffix(&self, typed: &str, after: &str, value: &str, partial: bool) -> Option<usize> {
        word_suffix(typed, after, value, partial)
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool {
        attach::server_for(ed, buffer)
            .and_then(|server| server.capabilities())
            .is_some_and(|caps| caps.completion_provider.is_some())
    }

    fn complete(&self, cx: &mut Cx<'_>, req: CompletionRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let Some(prepared) =
            attach::prepared_now(cx.editor(), req.buffer).filter(|p| p.synced.version == req.version)
        else {
            sink.close();
            return Ok(());
        };
        let params = lsp_types::CompletionParams {
            text_document_position: prepared.at(req.pos),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: Some(lsp_types::CompletionContext {
                trigger_kind: lsp_types::CompletionTriggerKind::INVOKED,
                trigger_character: None,
            }),
        };
        let labels = Labels::of(cx.editor(), req.buffer);
        let take = Take {
            position: params.text_document_position.position,
            resolves: prepared
                .server
                .capabilities()
                .and_then(|caps| caps.completion_provider.as_ref()?.resolve_provider)
                .unwrap_or(false),
        };
        let cpu = cx.services().cpu.clone();
        cx.spawn(TaskScope::Detached, "lsp.complete", move |_| {
            Box::pin(async move {
                let cancel = req.cancel.clone();
                let answer = prepared
                    .server
                    .request_on::<req::Completion>(prepared.synced.connection, params, &cancel)
                    .await;
                let (items, cut) = match answer {
                    Ok(Some(CompletionResponse::Array(items))) => (items, false),
                    Ok(Some(CompletionResponse::List(list))) => (list.items, list.is_incomplete),
                    Ok(None) | Err(_) => (Vec::new(), false),
                };
                if cut {
                    req.mark_incomplete();
                }
                let source = Arc::new(Source {
                    synced: prepared.synced,
                    serial: prepared.serial,
                    prefix_start: req.prefix.start,
                    point: req.pos,
                    encoding: prepared.encoding,
                });
                let made = cpu
                    .run(Prio::Interactive, cancel, move |_| {
                        candidates(&source, items, &labels, take)
                    })
                    .await;
                if let Ok(candidates) = made {
                    let _ = sink.push(CandidateBatch(candidates)).await;
                }
                sink.close();
            })
        });
        Ok(())
    }

    fn candidate_filter(&self, ed: &Editor, req: &CompletionRequest) -> Option<fn(&Candidate) -> bool> {
        (!opt(ed, attach::SNIPPETS, req.buffer, req.view)).then_some(|candidate| {
            insertion_of(candidate).is_none_or(|item| item.info.kind != Some(ItemKind::Snippet))
        })
    }

    fn accept(
        &self,
        cx: &mut Cx<'_>,
        req: &CompletionRequest,
        candidate: &Candidate,
    ) -> Result<Acceptance, CmdError> {
        let Some(mut insertion) = insertion_of(candidate).cloned() else {
            return insert_word(cx, req, &candidate.text).map(|()| Acceptance::Done);
        };
        if let Some(keep) = self.candidate_filter(cx.editor(), req) {
            // A postfix template can replace an entire expression. Never apply just its prefix.
            if !keep(candidate) {
                return Ok(Acceptance::Done);
            }
            if insertion.snippet {
                insertion.text = plain_text(&insertion.text, &candidate.text);
                insertion.snippet = false;
            }
        }
        if insertion.unresolved.is_some()
            || insertion
                .additional
                .as_ref()
                .is_some_and(|edits| !edits.is_empty())
        {
            return import::accept(cx, req, insertion, &candidate.text);
        }
        if insertion.snippet
            || insertion.range.is_some()
            || insertion.additional.is_none()
            || insertion.text.contains('\n')
            || insertion.text != candidate.text.as_ref()
        {
            return insert(cx, req, &insertion, &candidate.text);
        }
        insert_word(cx, req, &insertion.text)?;
        Ok(Acceptance::Done)
    }

    fn info(&self, candidate: &Candidate) -> Option<ItemInfo> {
        insertion_of(candidate).map(|insertion| insertion.info.clone())
    }

    fn documentation(&self, _ed: &Editor, candidate: &Candidate) -> Option<String> {
        insertion_of(candidate)?.doc.as_deref().map(str::to_owned)
    }
}

fn insertion_of(candidate: &Candidate) -> Option<&Insertion> {
    match &candidate.target {
        Some(Target::Custom(payload)) => payload.downcast_ref::<Insertion>(),
        _ => None,
    }
}

struct Labels {
    builder: Builder,
    snippets: Option<SnippetFaces>,
    captures: Vec<(&'static str, Option<FaceId>)>,
}

impl Labels {
    fn of(ed: &mut Editor, b: BufferId) -> Labels {
        let language = language_def(ed, b);
        let builder = Builder::for_language(language.as_ref().map_or("", |def| &*def.name));
        let captures = ["function", "type", "constructor", "keyword", "constant", "module"]
            .map(|name| (name, SnippetFaces::capture(ed, name)))
            .to_vec();
        Labels {
            builder,
            snippets: SnippetFaces::of_buffer(ed, b),
            captures,
        }
    }

    /// Leave names and punctuation unstyled so parameters appear dimmer than types and keywords.
    fn label(&self, item: &CompletionItem) -> ned_complete::inbuffer::CodeLabel {
        let highlight = |source: &str, range: Range<usize>| {
            self.snippets.as_ref().map_or_else(Vec::new, |s| {
                s.highlight_where(source, range, |name| !plain(name))
            })
        };
        let capture = |name: &str| {
            self.captures
                .iter()
                .find(|(n, _)| *n == name)
                .and_then(|(_, face)| *face)
        };
        let highlight: &label::Highlight<'_> = &highlight;
        label::draft(self.builder, item).paint(self.snippets.as_ref().map(|_| highlight), &capture)
    }
}

fn plain(name: &str) -> bool {
    const PLAIN: [&str; 8] = [
        "variable",
        "punctuation",
        "operator",
        "syntax-variable",
        "syntax-punctuation",
        "syntax-bracket",
        "syntax-delimiter",
        "syntax-operator",
    ];
    PLAIN.iter().any(|prefix| name.starts_with(prefix))
}

#[derive(Clone, Copy)]
struct Take {
    position: lsp_types::Position,
    resolves: bool,
}

fn candidates(
    source: &Arc<Source>,
    mut items: Vec<CompletionItem>,
    labels: &Labels,
    take: Take,
) -> Vec<Candidate> {
    items.sort_by(|a, b| sort_key(a).cmp(sort_key(b)));
    items
        .into_iter()
        .map(|item| {
            let label = Arc::new(labels.label(&item));
            candidate(source, item, label, take)
        })
        .collect()
}

/// Drop the opening bracket too, so clangd's `emplace_back(${1:Args &&args...})` gives `emplace_back`.
fn plain_text(body: &str, name: &str) -> String {
    let template = snippet::parse(body, &|_| None);
    let first = template
        .stops
        .values()
        .flat_map(|stop| iter::once(&stop.field).chain(&stop.mirrors))
        .map(|range| range.start)
        .fold(template.exit, usize::min);
    let text = template.text[..first].trim_end();
    let text = text.strip_suffix(['(', '[', '{', '<']).unwrap_or(text).trim_end();
    if text.is_empty() {
        name.to_owned()
    } else {
        text.to_owned()
    }
}

/// Track the longest span that filling snippet fields leaves intact.
fn fixed_part(template: &snippet::Template) -> Range<usize> {
    let len = template.text.len();
    let mut fields: Vec<Range<usize>> = template
        .stops
        .values()
        .flat_map(|stop| iter::once(&stop.field).chain(&stop.mirrors))
        .cloned()
        .chain([template.exit..template.exit, len..len])
        .collect();
    fields.sort_by_key(|field| field.start);
    let (mut from, mut longest) = (0, 0..0);
    for field in fields {
        if field.start.saturating_sub(from) > longest.len() {
            longest = from..field.start;
        }
        from = from.max(field.end);
    }
    if longest.is_empty() { 0..len } else { longest }
}

fn sort_key(item: &CompletionItem) -> &str {
    item.sort_text.as_deref().unwrap_or(&item.label)
}

/// Server edits may use CRLF even in an LF buffer. Parse fields against logical
/// lines so the template and its imports each apply the buffer's EOL only once.
fn logical_lines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn candidate(
    source: &Arc<Source>,
    item: CompletionItem,
    label: Arc<ned_complete::inbuffer::CodeLabel>,
    take: Take,
) -> Candidate {
    let (text, encoding) = (&source.synced.text, source.encoding);
    let name = item.filter_text.clone().unwrap_or_else(|| item.label.clone());
    let annotation = item
        .detail
        .as_deref()
        .map(|d| d.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|d| !d.is_empty())
        .or_else(|| item.kind.map(|kind| format!("{kind:?}")));
    let info = ItemInfo {
        label: Some(label),
        ..item_info(&item)
    };
    let doc = item
        .documentation
        .as_ref()
        .map(doc_text)
        .filter(|d| !d.trim().is_empty());
    let (insert, range) = match &item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) => (&edit.new_text, Some(edit.range)),
        Some(CompletionTextEdit::InsertAndReplace(edit)) => (&edit.new_text, Some(edit.replace)),
        None => (item.insert_text.as_ref().unwrap_or(&item.label), None),
    };
    let insert = logical_lines(insert);
    // A primary edit must contain the request point on its line. Otherwise use the word there.
    let range = range
        .filter(|r| r.start.line == r.end.line && (r.start..=r.end).contains(&take.position))
        .and_then(|r| encoding.edit_range(text, r));
    let snippet = item.insert_text_format == Some(InsertTextFormat::SNIPPET);
    let adjust_indent = item.insert_text_mode != Some(InsertTextMode::AS_IS);
    let edits = item.additional_text_edits.as_deref().unwrap_or_default();
    // If the primary edit was invalid, its companion edits may no longer make sense either.
    let valid = item.text_edit.is_none() || range.is_some();
    let additional = valid.then(|| import::ranges(text, encoding, edits)).flatten();
    // rust-analyzer can resolve items with `data` even when it advertises no resolve support
    // to clients that resolve only edits.
    let unresolved =
        (valid && edits.is_empty() && (take.resolves || item.data.is_some())).then(|| Box::new(item));
    let insertion = Insertion {
        source: Arc::clone(source),
        text: insert,
        snippet,
        adjust_indent,
        range,
        additional,
        unresolved,
        info,
        doc,
    };
    let mut candidate = Candidate::new(name).with_target(Target::Custom(Arc::new(insertion)));
    if let Some(annotation) = annotation {
        candidate = candidate.with_annotation(annotation);
    }
    candidate
}

/// Keep the signature's leading space because it follows the name directly.
fn item_info(item: &CompletionItem) -> ItemInfo {
    let one_line = |s: &str| -> Option<Arc<str>> {
        let words = s.split_whitespace().collect::<Vec<_>>().join(" ");
        let lead = if s.starts_with(char::is_whitespace) {
            " "
        } else {
            ""
        };
        (!words.is_empty()).then(|| Arc::from(format!("{lead}{words}")))
    };
    let details = item.label_details.as_ref();
    let description = details.and_then(|d| d.description.as_deref());
    ItemInfo {
        kind: item.kind.and_then(kind_of),
        signature: details.and_then(|d| d.detail.as_deref()).and_then(one_line),
        detail: description
            .or(item.detail.as_deref())
            .and_then(|d| one_line(d.trim_start())),
        label: None,
    }
}

fn kind_of(kind: CompletionItemKind) -> Option<ItemKind> {
    use CompletionItemKind as K;
    Some(match kind {
        K::TEXT => ItemKind::Text,
        K::METHOD => ItemKind::Method,
        K::FUNCTION => ItemKind::Function,
        K::CONSTRUCTOR => ItemKind::Constructor,
        K::FIELD => ItemKind::Field,
        K::VARIABLE => ItemKind::Variable,
        K::CLASS => ItemKind::Class,
        K::INTERFACE => ItemKind::Interface,
        K::MODULE => ItemKind::Module,
        K::PROPERTY => ItemKind::Property,
        K::UNIT => ItemKind::Unit,
        K::VALUE => ItemKind::Value,
        K::ENUM => ItemKind::Enum,
        K::KEYWORD => ItemKind::Keyword,
        K::SNIPPET => ItemKind::Snippet,
        K::COLOR => ItemKind::Color,
        K::FILE => ItemKind::File,
        K::REFERENCE => ItemKind::Reference,
        K::FOLDER => ItemKind::Folder,
        K::ENUM_MEMBER => ItemKind::EnumMember,
        K::CONSTANT => ItemKind::Constant,
        K::STRUCT => ItemKind::Struct,
        K::EVENT => ItemKind::Event,
        K::OPERATOR => ItemKind::Operator,
        K::TYPE_PARAMETER => ItemKind::TypeParameter,
        _ => return None,
    })
}

fn doc_text(doc: &Documentation) -> Arc<str> {
    match doc {
        Documentation::String(text) => Arc::from(text.as_str()),
        Documentation::MarkupContent(markup) => Arc::from(markup.value.as_str()),
    }
}

// A qualified receiver can continue on the next line after a dot or ::.
fn before_whitespace(text: &Text, at: Pos) -> Pos {
    let blanks = text
        .rope()
        .bytes_at(at)
        .reversed()
        .take_while(u8::is_ascii_whitespace)
        .count();
    at - blanks
}

fn receiver_separator(text: &Text, at: Pos) -> Option<Pos> {
    let rope = text.rope();
    let at = before_whitespace(text, at);
    if at > 0 && rope.byte(at - 1) == b'.' {
        Some(at - 1)
    } else if at >= 2 && rope.byte(at - 1) == b':' && rope.byte(at - 2) == b':' {
        Some(at - 2)
    } else {
        None
    }
}

/// An unchanged `items.fo` can now be the tail of `other. items.fo`.
/// Indentation and a line boundary are interchangeable here.
fn before_receiver(text: &Text, at: Pos) -> Option<char> {
    let from = text.floor_char_boundary(at.checked_sub(1)?);
    let before = text.chunks(from..at).next()?.chars().next()?;
    if before.is_whitespace() {
        receiver_separator(text, at).map(|p| char::from(text.rope().byte(p)))
    } else {
        Some(before)
    }
}

/// Include new typing at point but protect any expression before the prefix and text after point.
fn replaced(
    b: &Buffer,
    req: &CompletionRequest,
    insertion: &Insertion,
    range: &Range<Pos>,
) -> Option<Range<Pos>> {
    let map = |from: Version, at: Pos, assoc: Assoc| {
        if from == b.version() {
            Some(at)
        } else {
            b.changes().map(from, at, assoc)
        }
    };
    let since = |at: Pos, assoc: Assoc| map(insertion.source.synced.version, at, assoc);
    let point = map(req.version, req.pos, Assoc::Before)?;
    // Text at the start of the range that reaches point was typed after the word was deleted.
    let start = match since(range.start, Assoc::After)? {
        start if start < point => start,
        _ => since(range.start, Assoc::Before)?,
    };
    let typed_to = since(insertion.source.point, Assoc::After)?.min(point);
    let mut end = since(range.end, Assoc::Before)?;
    if range.end >= insertion.source.point {
        end = end.max(typed_to);
    }
    let rest = since(insertion.source.point, Assoc::Before)?
        .max(typed_to)
        .min(end)..end;
    // Moving across existing text can narrow the popup without extending
    // the server's edit. It must still contain the point of acceptance.
    if !(start..=end).contains(&point) || end > b.text().len() {
        return None;
    }
    let source = &insertion.source;
    // A postfix completion can replace more than the symbol tracked by the popup.
    if range.start < source.prefix_start {
        let prefix = map(req.version, req.prefix.start, Assoc::Before)?;
        let before = source.synced.text.slice(range.start..source.prefix_start);
        if b.text().get_slice(start..prefix)?.to_cow() != before.to_cow()
            || before_receiver(b.text(), start) != before_receiver(&source.synced.text, range.start)
        {
            return None;
        }
    }
    let rest = b.text().slice(rest).to_cow();
    let original = source
        .synced
        .text
        .slice(source.point.min(range.end)..range.end)
        .to_cow();
    (original.ends_with(&*rest) || original.starts_with(&*rest)).then_some(start..end)
}

type Edit = (Range<Pos>, String);

enum Additional<'a> {
    Pending,
    Unavailable,
    Ready(&'a [Edit]),
}

fn gone() -> CmdError {
    CmdError::user("The text to complete is gone")
}

fn refused(err: EditError) -> CmdError {
    CmdError::user(err.to_string())
}

fn buffer_of<'a>(ed: &'a Editor, req: &CompletionRequest) -> Result<&'a Buffer, CmdError> {
    ed.buffers
        .get(req.buffer)
        .ok_or_else(|| CmdError::user("The buffer was killed"))
}

fn completed(ed: &Editor, req: &CompletionRequest, insertion: &Insertion) -> Result<Range<Pos>, CmdError> {
    let b = buffer_of(ed, req)?;
    let (now, len) = (b.version(), b.text().len());
    let map = |r: &Range<Pos>, from: Version| -> Option<Range<Pos>> {
        if now == from {
            return (r.end <= len).then(|| r.clone());
        }
        let changes = b.changes();
        let start = changes.map(from, r.start, Assoc::Before)?;
        let end = changes.map(from, r.end, Assoc::After)?;
        (start <= end && end <= len).then_some(start..end)
    };
    // The item uses the server's snapshot. The popup updates the prefix version on acceptance.
    match &insertion.range {
        Some(range) => replaced(b, req, insertion, range),
        None => map(&req.prefix, req.version),
    }
    .ok_or_else(gone)
}

/// An additional edit with no safe placement invalidates the whole change.
fn insert(
    cx: &mut Cx<'_>,
    req: &CompletionRequest,
    insertion: &Insertion,
    name: &str,
) -> Result<Acceptance, CmdError> {
    let ed = cx.editor();
    ed.flush(req.buffer);
    let main = completed(ed, req, insertion)?;
    let Some(edits) = &insertion.additional else {
        return write(cx, req, main, insertion, name, Additional::Unavailable, true)
            .map(|(_, accepted)| accepted);
    };
    let mut additional = Vec::with_capacity(edits.len());
    if !edits.is_empty() {
        let b = buffer_of(ed, req)?;
        let since = import::since(b, insertion.source.synced.version).ok_or_else(gone)?;
        let filters = if b.version() == req.version {
            req.filter_ranges()
        } else {
            Vec::new()
        };
        for (range, text) in edits {
            let beside = if since.map(range.start, Assoc::After) == main.end {
                Some(Assoc::After)
            } else {
                (since.map(range.end, Assoc::Before) == main.start).then_some(Assoc::Before)
            };
            let range = import::place(
                range,
                text,
                beside,
                &since,
                &insertion.source.synced.text,
                b.text(),
                &filters,
            )
            .ok_or_else(gone)?;
            additional.push((range, import::edit_text(b, text.clone())));
        }
    }
    write(
        cx,
        req,
        main,
        insertion,
        name,
        Additional::Ready(&additional),
        true,
    )
    .map(|(_, accepted)| accepted)
}

impl Insertion {
    /// Variables use the original line. Indentation follows the server's other edits.
    fn template(
        &self,
        ed: &Editor,
        b: &Buffer,
        (text, start): (&Text, Pos),
        head: Pos,
        filters: &[Range<Pos>],
        budget: &mut usize,
    ) -> Result<snippet::Template, CmdError> {
        let template = if self.snippet {
            snippet::template_unindented_at(ed, b.id, head, &self.text, "", filters)
        } else {
            snippet::Template {
                text: self.text.clone(),
                exit: self.text.len(),
                ..Default::default()
            }
        };
        snippet::indent_completion(
            template,
            text,
            b.form().text_eol(),
            start,
            self.adjust_indent,
            budget,
        )
    }
}

/// Some servers complete `items.fo` by replacing `fo` and separately deleting
/// `items.`. Match that whole expression at each cursor. Leave insertions such
/// as a leading import at their one server-specified position.
fn repeated_range(text: &Text, main: &Range<Pos>, additional: &[Edit]) -> Option<Range<Pos>> {
    let mut range = main.clone();
    for (other, replacement) in additional.iter().rev() {
        if other.is_empty() || (other.end != range.start && other.start != range.end) {
            continue;
        }
        if other.end != range.start || text.line_of(other.start) != text.line_of(range.start) {
            return None;
        }
        // A separate indentation edit belongs to this line alone.
        let blanks = |s: &str| s.trim_matches([' ', '\t']).is_empty();
        let line = text.line_range(text.line_of(other.start));
        if blanks(replacement) && text.chunks(line.start..other.end).all(blanks) {
            continue;
        }
        if !replacement.is_empty() {
            return None;
        }
        range.start = other.start;
    }
    Some(range)
}

/// While resolve is pending we cannot repeat a postfix template's receiver
/// deletion. Ordinary members and method calls can already be inserted.
fn may_remove_receiver(text: &Text, at: Pos, kind: Option<ItemKind>, inserted: &str) -> bool {
    let Some(separator) = receiver_separator(text, at) else {
        return false;
    };
    let rest = inserted.trim_start_matches(symbol_char);
    if kind == Some(ItemKind::Snippet) || rest == inserted {
        return true;
    }
    if rest.is_empty() || rest == "()" {
        return false;
    }
    // A call like `consume(items)` can itself be a rewrite of `items.co`.
    let Some(args) = rest.strip_prefix('(').and_then(|args| args.strip_suffix(')')) else {
        return true;
    };
    let Some(receiver) = symbol_bounds(text, before_whitespace(text, separator)) else {
        return true;
    };
    let receiver = text.slice(receiver).to_cow();
    args.split(|c| !symbol_char(c))
        .any(|arg| arg == receiver.as_ref())
}

/// A server can replace a postfix expression or the rest of the word after point.
/// Only repeat those edits where the same bytes and symbol boundaries are present.
fn other_range(
    text: &Text,
    req: &CompletionRequest,
    main: &Range<Pos>,
    word: Range<Pos>,
) -> Option<Range<Pos>> {
    if main == &req.prefix {
        return Some(word);
    }
    let start = word.end.checked_sub(req.pos.checked_sub(main.start)?)?;
    let range = start..start.checked_add(main.len())?;
    (text.get_slice(range.clone())?.to_cow() == text.slice(main.clone()).to_cow()
        && text.slice(word).to_cow() == text.slice(req.prefix.clone()).to_cow()
        && (main.start >= req.prefix.start
            || before_receiver(text, start) == before_receiver(text, main.start))
        && import::joined(text, &range) == import::joined(text, main))
    .then_some(range)
}

struct Replacement {
    cursor: usize,
    range: Range<Pos>,
    template: snippet::Template,
    start: Pos,
}

impl Replacement {
    fn fixed_range(&self) -> Range<Pos> {
        let fixed = fixed_part(&self.template);
        self.start + fixed.start..self.start + fixed.end
    }
}

fn overlaps(a: &Range<Pos>, b: &Range<Pos>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Record each start before adjacent edits coalesce and lose their boundary.
fn completion_changes(
    len: usize,
    targets: &mut [Replacement],
    additional: &[Edit],
    filters: Option<&CompletionRequest>,
) -> ChangeSet {
    let mut edits: Vec<_> = additional
        .iter()
        .map(|(r, text)| (r.clone(), text.as_str(), None))
        .chain(
            targets
                .iter_mut()
                .map(|t| (t.range.clone(), t.template.text.as_str(), Some(&mut t.start))),
        )
        .collect();
    if let Some(req) = filters {
        let unused = req.unused_filters(edits.iter().map(|(r, _, _)| r));
        edits.extend(unused.into_iter().map(|range| (range, "", None)));
    }
    edits.sort_by_key(|(r, _, _)| (r.start, r.end));
    let mut builder = ChangeSet::builder(len);
    let (mut end, mut written) = (0, 0);
    for (range, text, at) in edits {
        written += range.start - end;
        if let Some(start) = at {
            *start = written;
        }
        written += text.len();
        end = range.end;
        builder.replace(range, text);
    }
    builder.build()
}

/// Only move point or start a snippet if the cursor is still where the item was accepted.
/// Keep the primary replacement first so a late import can check which copies survived.
fn write(
    cx: &mut Cx<'_>,
    req: &CompletionRequest,
    main: Range<Pos>,
    insertion: &Insertion,
    name: &str,
    additional: Additional<'_>,
    same_cursors: bool,
) -> Result<(Vec<Replacement>, Acceptance), CmdError> {
    let ed = cx.editor();
    let b = buffer_of(ed, req)?;
    let (now, len) = (b.version(), b.text().len());
    // Text typed since acceptance follows the original cursor position.
    let place = if now == req.version {
        Some(req.pos)
    } else {
        b.changes().map(req.version, req.pos, Assoc::Before)
    };
    let view = ed
        .views
        .get(req.view)
        .filter(|v| v.buffer == req.buffer && Some(v.sels.primary().head) == place);
    let primary = view.map_or(0, |v| v.sels.primary_index());
    let mut budget = ned_core::edit::MAX_REPEATED;
    let filters = if insertion.snippet && now == req.version {
        req.filter_ranges()
    } else {
        Vec::new()
    };
    // A missing or conflicting companion edit may have deleted the receiver.
    // Only a pending request can still supply it after we insert the name.
    let (additional, resolved, repeat) = match additional {
        Additional::Ready(edits)
            if import::apart(edits) && !edits.iter().any(|(r, _)| overlaps(r, &main)) =>
        {
            (edits, true, same_cursors)
        }
        Additional::Pending => (&[][..], false, same_cursors),
        Additional::Unavailable | Additional::Ready(_) => {
            if may_remove_receiver(b.text(), main.start, insertion.info.kind, &insertion.text) {
                return Err(gone());
            }
            (&[][..], false, false)
        }
    };
    let repeated = repeated_range(b.text(), &main, additional);
    // A shared edit can replace indentation or delete a receiver immediately
    // before any target. Use one projected text for all continuation lines.
    let indented =
        (insertion.adjust_indent && insertion.text.contains('\n') && !additional.is_empty()).then(|| {
            let mut changes = ChangeSet::builder(len);
            for (range, text) in additional {
                changes.replace(range.clone(), text);
            }
            let changes = changes.build();
            let mut text = b.text().clone();
            changes.apply(&mut text);
            (text, changes)
        });
    // A prefix-only replacement can complete can|date to candidate at
    // one cursor while preserving can|Other at another. Wider server
    // ranges and edits to the suffix always take precedence.
    let prefix_only = now == req.version && repeated.as_ref() == Some(&req.prefix);
    let mut make = |cursor, head: Pos, mut range: Range<Pos>| -> Result<_, CmdError> {
        // M-SPC filters narrow the list without changing the word at the cursor.
        let head = head.saturating_sub(req.filter_len());
        let start = indented
            .as_ref()
            .map_or((b.text(), range.start), |(text, changes)| {
                (text, changes.map(range.start, Assoc::After))
            });
        let template = insertion.template(ed, b, start, head, &filters, &mut budget)?;
        if prefix_only {
            let end = req.word_end(b.text(), &range, &template.text);
            let next = additional.partition_point(|(r, _)| r.start < range.end);
            if additional.get(next).is_none_or(|(r, _)| r.start >= end) {
                range.end = end;
            }
        }
        Ok(Replacement {
            cursor,
            template,
            range,
            start: 0,
        })
    };
    let mut targets = vec![make(primary, place.unwrap_or(main.end), main.clone())?];
    let value = &targets[0].template.text;
    if repeat
        && now == req.version
        && view.is_some_and(|v| v.sels.len() > 1)
        && (resolved || !may_remove_receiver(b.text(), main.start, insertion.info.kind, value))
        && let Some(repeated) = &repeated
    {
        let mut end = 0;
        // A wider edit requires the same prefix. Reject shorter prefixes before
        // reserving the word, so c|an|date can still match can|date.
        for (index, word) in matching_symbols(ed, req, prefix_only.then_some(name)) {
            if index == primary {
                continue;
            }
            let head = word.end;
            let Some(range) = other_range(b.text(), req, repeated, word) else {
                continue;
            };
            // The server's own edits take precedence over a secondary completion.
            let next = additional.partition_point(|(r, _)| r.end <= range.start);
            if range.start < end
                || overlaps(&range, &main)
                || additional.get(next).is_some_and(|(r, _)| overlaps(r, &range))
            {
                continue;
            }
            let other = make(index, head, range)?;
            if !overlaps(&other.range, &targets[0].range) {
                end = other.range.end;
                targets.push(other);
            }
        }
    }
    // Moving cursors during resolve cancels repetition. The filter ranges
    // verified at acceptance still belong to this request until the text changes.
    let change = completion_changes(len, &mut targets, additional, (now == req.version).then_some(req));
    // Flushing can merge heads in a replacement. Map all cursors before normalizing once.
    let mapped = view.map(|v| {
        let mut sels = v.sels.as_slice().to_vec();
        for sel in &mut sels {
            sel.head = change.map(sel.head, v.head_gravity);
            sel.mark = sel.mark.map(|p| change.map(p, Assoc::Before));
        }
        // Two heads in the same word share its completion. Mapping the
        // skipped one through a merged edit can put it before an import
        // or after a delimiter instead of at the completed word.
        if repeat && now == req.version && sels.len() > 1 {
            let original = v.sels.as_slice();
            for target in &targets {
                let first = original.partition_point(|s| s.head < target.range.start);
                let end = original.partition_point(|s| s.head <= target.range.end);
                sels[first..end].fill(Selection::at(target.start + target.template.text.len()));
            }
        }
        // A new selection can still end at the accepted prefix. Keep its
        // mark and region while following the primary replacement.
        if !same_cursors {
            let end = targets[0].start + targets[0].template.text.len();
            sels[primary].head = end;
            if v.sels.primary().mark == place {
                sels[primary].mark = Some(end);
            }
            return (sels, v.sels.region, v.sels.rect);
        }
        // At a shared boundary each accepted cursor owns its own edit.
        for target in &targets {
            sels[target.cursor] = Selection::at(target.start + target.template.text.len());
        }
        (sels, RegionState::Inactive, false)
    });
    readonly::user_changes(ed, req.buffer, &change).map_err(refused)?;
    let b = buffer_of(ed, req)?;
    let prepared = ned_text::PreparedChange::from_edits(b.text(), now, change);
    cx.edit_with(req.buffer, Origin::User, Caps::empty())
        .map_err(refused)?
        .apply_prepared(prepared)
        .map_err(ned_core::edit::prepared::refused)?;
    let ed = cx.editor();
    ed.flush(req.buffer);
    let accepted = if let Some((sels, region, rect)) = mapped {
        let placed = ed.views[req.view].sels.assign(&sels, primary, region, rect);
        if insertion.snippet && same_cursors {
            snippet::expand_completions(
                cx,
                req.view,
                req.buffer,
                targets.iter().map(|t| (placed[t.cursor], t.start, &t.template)),
            )
        } else {
            Acceptance::Done
        }
    } else {
        Acceptance::Done
    };
    Ok((targets, accepted))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_provider(reg, PRIORITY, Rc::new(LspCompletion))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_method_call_can_include_arguments_but_might_copy_its_receiver() {
        for prefix in ["items.", "items. ", "items::", "items \t:: "] {
            let text = Text::from(prefix);
            let may_remove = |inserted| may_remove_receiver(&text, prefix.len(), None, inserted);
            assert!(!may_remove("count"));
            assert!(!may_remove("collect(other_items)"));
            assert!(may_remove("consume(items)"));
            assert!(may_remove("consume(&items)"));
        }
    }

    #[test]
    fn a_pending_snippet_only_needs_a_receiver_guard_after_a_member_or_path_separator() {
        let needs_guard = |prefix: &str| {
            may_remove_receiver(
                &Text::from(prefix),
                prefix.len(),
                Some(ItemKind::Snippet),
                "call(arg)",
            )
        };
        assert!(needs_guard("items. "));
        assert!(needs_guard("items::"));
        assert!(!needs_guard(""));
        assert!(!needs_guard("    "));
        assert!(!needs_guard("let value: "));
    }

    #[test]
    fn a_filter_cannot_hide_real_edits_next_to_a_server_replacement() {
        let text = Text::from("can");
        let place = |written: &str| {
            let mut change = ChangeSet::builder(text.len());
            change.replace(3..3, written);
            let change = change.build();
            let mut now = text.clone();
            change.apply(&mut now);
            let filter = now.len() - " date".len()..now.len();
            import::place(&(0..3), "first", None, &change, &text, &now, &[filter])
        };
        assert_eq!(place(" date"), Some(0..3));
        assert_eq!(place("s date"), None);
    }

    #[test]
    fn a_filter_separates_a_leading_import_from_a_trailing_delimiter() {
        for (prefix, insert, expected) in [("", "use x;\n", 0), ("can", ";", 8)] {
            let text = Text::from(prefix);
            let at = text.len();
            let mut change = ChangeSet::builder(at);
            change.insert(at, " date");
            let change = change.build();
            let mut now = text.clone();
            change.apply(&mut now);
            let filter = at..now.len();
            let placed = import::place(&(at..at), insert, None, &change, &text, &now, &[filter]);
            assert_eq!(placed, Some(expected..expected));
        }
    }

    #[test]
    fn whole_line_imports_can_share_a_boundary_before_crlf() {
        let old = Text::from("use a;\r\ncan\r\ncan\r\n");
        let mut change = ChangeSet::builder(old.len());
        change.insert(6, "\r\nuse c;");
        let change = change.build();
        let mut now = old.clone();
        change.apply(&mut now);
        let place = |s| import::place(&(6..6), s, None, &change, &old, &now, &[]);
        assert_eq!(place("\nuse b;"), Some(6..6));
        assert_eq!(place(", other"), None);
    }

    #[test]
    fn an_import_keeps_to_the_text_around_its_place() {
        let text = "use a;\nuse b;\nmain\n";
        let place = |at: Range<Pos>, import: &str, (edit, written): (Range<Pos>, &str)| {
            let mut change = ChangeSet::builder(text.len());
            change.replace(edit, written);
            let change = change.build();
            let mut now = Text::from(text);
            change.apply(&mut now);
            import::place(&at, import, None, &change, &Text::from(text), &now, &[])
        };
        for (at, import, edit, to) in [
            (13..13, ", c", (0..0, "// a\n"), Some(18..18)),
            (4..5, "{a, c}", (8..9, "S"), Some(4..5)),
            (13..13, "\nuse c;", (11..13, "z;"), None),
            (7..7, "use c;\n", (0..7, "use z;\n"), None),
            (5..5, ", c", (5..6, ""), None),
            (4..5, "{a, c}", (3..5, " z"), None),
            (5..5, ", c", (5..5, ", d"), None),
            (4..5, "{a, c}", (5..5, "z"), None),
            (13..13, "\nuse c;", (13..13, " // z"), None),
            (13..13, "\nuse c;", (13..13, "\nuse d;"), Some(13..13)),
            (7..7, "use c;\n", (7..7, "use d;\n"), Some(7..7)),
            (14..14, "use c;\n", (14..18, "fn main"), Some(14..14)),
            (7..14, "use c;\n", (0..7, ""), Some(0..7)),
            (7..14, "use c;\n", (3..7, " "), None),
        ] {
            let case = format!("{import:?} at {at:?} after {edit:?}");
            assert_eq!(place(at, import, edit), to, "{case}");
        }
    }
}
