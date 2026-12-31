// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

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
    Acceptance, CompletionProvider, CompletionRequest, ItemInfo, ItemKind, current_range, define_provider,
    insert_candidate, providers, symbol_before,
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

/// The primary cursor completes the requested text. Other cursors complete their own matching prefix.
fn expand(cx: &mut Cx<'_>, req: &CompletionRequest, snippet: &Arc<Snippet>) -> Result<Acceptance, CmdError> {
    let core = cx.core();
    let inv = core
        .invocation()
        .filter(|i| i.view == req.view && i.buffer == req.buffer)
        .ok_or(CmdError::Cancelled)?;
    let ed = cx.editor();
    ed.flush(req.buffer);
    let range = current_range(ed, req.buffer, req.version, &req.prefix)
        .ok_or_else(|| CmdError::user("The text to complete is gone"))?;
    let primary = ed
        .views
        .get(req.view)
        .filter(|v| v.buffer == req.buffer)
        .map(|v| v.sels.primary().head)
        .filter(|head| (range.start..=range.end).contains(head))
        .ok_or(CmdError::Cancelled)?;
    super::expand_each(cx, &inv, |ed, buffer, head| {
        let key = if head == primary {
            range.clone()
        } else {
            let key = symbol_before(ed, buffer, head)?;
            let prefix = typed(ed, buffer, key.clone())?;
            if prefix.is_empty() || !snippet.key.starts_with(prefix.as_str()) {
                return None;
            }
            key
        };
        Some((Arc::clone(snippet), key))
    })?;
    Ok(super::accept_choices(core, inv))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_provider(reg, PRIORITY, Rc::new(Snippets::default()))
}
