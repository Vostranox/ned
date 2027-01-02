// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Snippets share a completion list with the first provider that replaces the same prefix.
//! That provider still accepts and describes its own candidates.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, Pos, ViewId};
use ned_core::list::Target;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdError, Cx, Editor};

use super::{IN_COMPLETION, Snippet, table};
use crate::inbuffer::shell::SHELL_PRIORITY;
use crate::inbuffer::{
    Acceptance, CompletionProvider, CompletionRequest, ItemInfo, ItemKind, apply_completions,
    define_provider, insert_candidate, matching_symbols, providers, symbol_before,
};
use crate::source::{Candidate, CandidateBatch, CandidateSink};

const NAME: &str = "snippets";
const PRIORITY: i32 = SHELL_PRIORITY + 10;

struct Chosen(Arc<Snippet>);

pub(crate) fn candidate(snippet: &Arc<Snippet>) -> Candidate {
    let note = snippet
        .doc
        .clone()
        .unwrap_or_else(|| Arc::from(snippet.body.lines().next().unwrap_or_default()));
    Candidate::new(Arc::clone(&snippet.key))
        .with_annotation(note)
        .with_target(Target::Custom(Arc::new(Chosen(Arc::clone(snippet)))))
}

pub(crate) fn snippet_of(candidate: &Candidate) -> Option<Arc<Snippet>> {
    match &candidate.target {
        Some(Target::Custom(payload)) => payload.downcast_ref::<Chosen>().map(|c| Arc::clone(&c.0)),
        _ => None,
    }
}

fn typed(ed: &Editor, buffer: BufferId, range: Range<Pos>) -> Option<String> {
    Some(ed.buffers.get(buffer)?.text().slice(range).to_cow().into_owned())
}

fn delegate(ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Rc<dyn CompletionProvider>> {
    let start = symbol_before(ed, buffer, pos)?.start;
    providers(ed).into_iter().find(|p| {
        p.name() != NAME
            && p.applies(ed, buffer)
            && p.bounds(ed, buffer, pos).is_some_and(|b| b.start == start)
    })
}

#[derive(Default)]
struct Snippets {
    delegate: RefCell<Option<Rc<dyn CompletionProvider>>>,
}

impl Snippets {
    fn delegate(&self) -> Option<Rc<dyn CompletionProvider>> {
        self.delegate.borrow().clone()
    }
}

impl CompletionProvider for Snippets {
    fn name(&self) -> &str {
        NAME
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool {
        opt(ed, IN_COMPLETION, buffer, ViewId::default())
            && super::serves(ed, buffer)
            && !table::applying(ed, buffer).is_empty()
    }

    fn bounds(&self, ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Range<Pos>> {
        let range = symbol_before(ed, buffer, pos).filter(|r| !r.is_empty())?;
        let typed = typed(ed, buffer, range.clone())?;
        table::applying(ed, buffer)
            .iter()
            .any(|s| s.key.starts_with(typed.as_str()))
            .then_some(range)
    }

    fn filter_bounds(&self, ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Range<Pos>> {
        // A delegated filename can extend past a snippet prefix and
        // include punctuation, as in src/m|od|.rs.
        self.delegate()
            .and_then(|provider| provider.bounds(ed, buffer, pos))
            .or_else(|| symbol_before(ed, buffer, pos))
    }

    fn complete(&self, cx: &mut Cx<'_>, req: CompletionRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let ed = cx.editor();
        let typed = typed(ed, req.buffer, req.prefix.clone()).unwrap_or_default();
        let own: Vec<Candidate> = table::applying(ed, req.buffer)
            .iter()
            .filter(|s| s.key.starts_with(typed.as_str()))
            .map(candidate)
            .collect();
        // A fresh stream has room for a first batch.
        let _ = sink.try_push(CandidateBatch(own));
        let other = delegate(ed, req.buffer, req.pos);
        self.delegate.replace(other.clone());
        match other {
            Some(other) => other.complete(cx, req, sink),
            None => {
                sink.close();
                Ok(())
            }
        }
    }

    fn candidate_filter(&self, ed: &Editor, req: &CompletionRequest) -> Option<fn(&Candidate) -> bool> {
        self.delegate()?.candidate_filter(ed, req)
    }

    fn prefix_delegate(&self, candidate: &Candidate) -> Option<Rc<dyn CompletionProvider>> {
        if snippet_of(candidate).is_some() {
            return None;
        }
        self.delegate()
    }

    fn suffix(&self, typed: &str, after: &str, value: &str, partial: bool) -> Option<usize> {
        crate::inbuffer::word_suffix(typed, after, value, partial)
    }

    fn accept(
        &self,
        cx: &mut Cx<'_>,
        req: &CompletionRequest,
        candidate: &Candidate,
    ) -> Result<Acceptance, CmdError> {
        if let Some(snippet) = snippet_of(candidate) {
            return expand(cx, req, &snippet);
        }
        match self.delegate() {
            Some(other) => other.accept(cx, req, candidate),
            None => insert_candidate(cx, req, candidate).map(|()| Acceptance::Done),
        }
    }

    fn documentation(&self, ed: &Editor, candidate: &Candidate) -> Option<String> {
        match snippet_of(candidate) {
            Some(snippet) => Some(snippet.body.to_string()),
            None => self.delegate()?.documentation(ed, candidate),
        }
    }

    fn info(&self, candidate: &Candidate) -> Option<ItemInfo> {
        match snippet_of(candidate) {
            Some(_) => Some(ItemInfo {
                kind: Some(ItemKind::Snippet),
                ..ItemInfo::default()
            }),
            None => self.delegate()?.info(candidate),
        }
    }
}

/// Resolve indentation and variables against the same original text at every cursor.
fn expand(cx: &mut Cx<'_>, req: &CompletionRequest, snippet: &Snippet) -> Result<Acceptance, CmdError> {
    let ed = cx.editor();
    ed.flush(req.buffer);
    let matches = matching_symbols(ed, req, Some(&snippet.key));
    let mut templates = Vec::with_capacity(matches.len());
    let filters = req.filter_ranges();
    let mut remaining = ned_core::edit::MAX_REPEATED;
    let b = ed.buffers.get(req.buffer).ok_or(CmdError::Cancelled)?;
    for (index, mut range) in matches {
        let prefix = range.start..range.end.saturating_sub(req.filter_len());
        let template = super::template_at(ed, req.buffer, prefix, &snippet.body, &filters, &mut remaining)?;
        range.end = req.word_end(b.text(), &range, &template.text);
        templates.push((index, range, template));
    }
    let placed = apply_completions(
        cx,
        req,
        templates
            .iter()
            .map(|(i, range, t)| (*i, range.clone(), t.text.as_str(), 0)),
    )?;
    let cursors = cx.editor().views[req.view].sels.as_slice();
    let starts = templates
        .iter()
        .map(|(i, _, t)| {
            let index = placed[*i];
            (index, cursors[index].head - t.text.len(), t)
        })
        .collect::<Vec<_>>();
    Ok(super::expand_completions(cx, req.view, req.buffer, starts))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_provider(reg, PRIORITY, Rc::new(Snippets::default()))
}
