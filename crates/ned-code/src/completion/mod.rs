// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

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
    InsertTextFormat, request as req,
};
use ned_text::{Assoc, ChangeSet, Selection};

use self::label::Builder;
use crate::attach;
use crate::util::has_reversed_range;

/// The provider's priority: between the paths' (200) and the words' (100).
pub const PRIORITY: i32 = 150;

#[derive(Debug, PartialEq)]
struct Source {
    synced: attach::Synced,
    point: Pos,
    encoding: PositionEncoding,
}

/// The main edit and any extra edits count bytes in the same answer's text.
#[derive(Clone, Debug, PartialEq)]
struct Insertion {
    source: Arc<Source>,
    text: String,
    snippet: bool,
    range: Option<Range<Pos>>,
    additional: Vec<(Range<Pos>, String)>,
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
        if let Some(item) = insertion.unresolved.take() {
            return import::accept(cx, req, insertion, *item, &candidate.text);
        }
        if insertion.snippet || insertion.range.is_some() || !insertion.additional.is_empty() {
            return insert(cx, req, &insertion);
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
        Some(CompletionTextEdit::Edit(edit)) => (edit.new_text.clone(), Some(edit.range)),
        Some(CompletionTextEdit::InsertAndReplace(edit)) => (edit.new_text.clone(), Some(edit.replace)),
        None => (
            item.insert_text.clone().unwrap_or_else(|| item.label.clone()),
            None,
        ),
    };
    // A primary edit must contain the request point on its line. Otherwise use the word there.
    let range = range
        .filter(|r| r.start.line == r.end.line && (r.start..=r.end).contains(&take.position))
        .map(|r| encoding.byte_range(text, r));
    let snippet = item.insert_text_format == Some(InsertTextFormat::SNIPPET);
    let edits = item.additional_text_edits.as_deref().unwrap_or_default();
    let additional = if has_reversed_range(edits) {
        Vec::new()
    } else {
        edits
            .iter()
            .map(|e| (encoding.byte_range(text, e.range), e.new_text.clone()))
            .collect()
    };
    // rust-analyzer can resolve items with `data` even when it advertises no resolve support
    // to clients that resolve only edits.
    let unresolved = (edits.is_empty() && (take.resolves || item.data.is_some())).then(|| Box::new(item));
    let insertion = Insertion {
        source: Arc::clone(source),
        text: insert,
        snippet,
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

/// Include new typing at point but reject changes to the text being replaced after point.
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
    if start > end || end > b.text().len() {
        return None;
    }
    let rest = b.text().slice(rest).to_cow();
    let source = &insertion.source;
    let original = source
        .synced
        .text
        .slice(source.point.min(range.end)..range.end)
        .to_cow();
    (original.ends_with(&*rest) || original.starts_with(&*rest)).then_some(start..end)
}

type Edit = (Range<Pos>, String);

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
fn insert(cx: &mut Cx<'_>, req: &CompletionRequest, insertion: &Insertion) -> Result<Acceptance, CmdError> {
    let ed = cx.editor();
    ed.flush(req.buffer);
    let main = completed(ed, req, insertion)?;
    let mut additional = Vec::with_capacity(insertion.additional.len());
    if !insertion.additional.is_empty() {
        let b = buffer_of(ed, req)?;
        let since = import::since(b, insertion.source.synced.version).ok_or_else(gone)?;
        for (range, text) in &insertion.additional {
            let beside = if since.map(range.start, Assoc::After) == main.end {
                Some(Assoc::After)
            } else {
                (since.map(range.end, Assoc::Before) == main.start).then_some(Assoc::Before)
            };
            let range = import::place(range, text, beside, &since, b.text()).ok_or_else(gone)?;
            additional.push((range, text.clone()));
        }
    }
    write(cx, req, main, insertion, &additional).map(|(_, accepted)| accepted)
}

/// Only move point or start a snippet if the cursor is still where the item was accepted.
/// Returns where the item's text went (a snippet's [`fixed_part`]) and any choice to await.
fn write(
    cx: &mut Cx<'_>,
    req: &CompletionRequest,
    main: Range<Pos>,
    insertion: &Insertion,
    additional: &[Edit],
) -> Result<(Range<Pos>, Acceptance), CmdError> {
    let ed = cx.editor();
    let b = buffer_of(ed, req)?;
    let (now, len) = (b.version(), b.text().len());
    // Text typed since acceptance follows the original cursor position.
    let place = if now == req.version {
        Some(req.pos)
    } else {
        b.changes().map(req.version, req.pos, Assoc::Before)
    };
    let follows = ed
        .views
        .get(req.view)
        .is_some_and(|v| v.buffer == req.buffer && Some(v.sels.primary().head) == place);
    let template = insertion
        .snippet
        .then(|| snippet::template_at(ed, req.buffer, main.start, &insertion.text, ""));
    let main_text = template
        .as_ref()
        .map_or(insertion.text.as_str(), |t| t.text.as_str());
    let mut edits: Vec<(Range<Pos>, &str, bool)> = additional
        .iter()
        .filter(|(r, _)| r.end <= main.start || main.end <= r.start)
        .map(|(r, text)| (r.clone(), text.as_str(), false))
        .collect();
    edits.push((main, main_text, true));
    edits.sort_by_key(|(r, _, _)| (r.start, r.end));
    let mut builder = ChangeSet::builder(len);
    let (mut end, mut written, mut start) = (0, 0, 0);
    for (range, text, is_main) in edits {
        if range.start < end {
            continue;
        }
        // Adjacent replacements coalesce, losing the boundary of the snippet.
        written += range.start - end;
        if is_main {
            start = written;
        }
        written += text.len();
        end = range.end;
        builder.replace(range, text);
    }
    let change = builder.build();
    let point = start + main_text.len();
    let fixed = template.as_ref().map_or(0..main_text.len(), fixed_part);
    readonly::user_changes(ed, req.buffer, &change).map_err(refused)?;
    let b = buffer_of(ed, req)?;
    let prepared = ned_text::PreparedChange::from_edits(b.text(), now, change);
    cx.edit_with(req.buffer, Origin::User, Caps::empty())
        .map_err(refused)?
        .apply_prepared(prepared)
        .map_err(ned_core::edit::prepared::refused)?;
    let ed = cx.editor();
    ed.flush(req.buffer);
    let accepted = match template {
        Some(template) if follows => snippet::expand_lsp(cx, req.view, req.buffer, start, &template),
        _ => {
            if let Some(view) = ed.views.get_mut(req.view).filter(|_| follows) {
                view.sels.set(view.sels.primary_index(), Selection::at(point));
                ned_core::select::ops::deactivate(ed, req.view);
            }
            Acceptance::Done
        }
    };
    Ok((start + fixed.start..start + fixed.end, accepted))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_provider(reg, PRIORITY, Rc::new(LspCompletion))
}

#[cfg(test)]
mod tests {
    use ned_text::Text;

    use super::*;

    #[test]
    fn an_import_keeps_to_the_text_around_its_place() {
        let text = "use a;\nuse b;\nmain\n";
        let place = |at: Range<Pos>, import: &str, (edit, written): (Range<Pos>, &str)| {
            let mut change = ChangeSet::builder(text.len());
            change.replace(edit, written);
            let change = change.build();
            let mut now = Text::from(text);
            change.apply(&mut now);
            import::place(&at, import, None, &change, &now)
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
