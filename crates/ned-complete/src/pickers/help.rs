// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `help.search` supplies the index through [`ned_core::help::offer_search`].

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::ViewId;
use ned_core::command::CmdError;
use ned_core::help::{self, HelpKind, HelpTarget, SEARCH_KINDS, SEARCH_PICKER, SearchEntry};
use ned_core::list::index::Target;
use ned_core::prompt::Asker;
use ned_core::prompt::annotation::Field;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, Cx};

use crate::presenter::chips::{Board, Entry, Kind, KindSource, MAP, Section, attach};
use crate::preview::HelpPreview;
use crate::session::{self, Choice, PickerContext, PickerDef, SessionSpec, SortOrder};
use crate::source::Candidate;

fn key_of(kind: HelpKind) -> char {
    match kind {
        HelpKind::Command => 'c',
        HelpKind::Option => 'o',
        HelpKind::Key => 'k',
        HelpKind::Face => 'f',
        HelpKind::Mode => 'm',
        HelpKind::Function => 'l',
        HelpKind::Guide => 'g',
        HelpKind::Example => 'e',
        HelpKind::Keymap | HelpKind::MinorMode | HelpKind::Symbol | HelpKind::Package => 'x',
    }
}

fn help_candidate(entry: &SearchEntry) -> Candidate {
    let key = entry.key.as_deref().map(Field::key);
    let runs = entry.runs.as_deref().map(|name| Field::doc(format!("→ {name}")));
    let fields: Arc<[Field]> = key
        .into_iter()
        .chain(runs)
        .chain([Field::doc(Arc::clone(&entry.doc))])
        .collect();
    let mut candidate = Candidate::new(Arc::clone(&entry.target.name))
        .with_fields(fields)
        .with_target(Target::Help(entry.target.clone()));
    candidate.narrow = Some(key_of(entry.target.kind));
    candidate
}

/// A name entered without choosing a row looks up everything registered under that name.
fn choose_help(core: AsyncCx, asker: Asker) -> LocalBoxFuture<'static, Result<HelpTarget, CmdError>> {
    Box::pin(async move {
        Ok(match session::pick_named(&core, asker, SEARCH_PICKER).await? {
            Choice::Candidate(Candidate {
                target: Some(Target::Help(target)),
                ..
            }) => target,
            Choice::Candidate(candidate) => HelpTarget::new(HelpKind::Symbol, candidate.text),
            Choice::Input(text) => HelpTarget::new(HelpKind::Symbol, text),
        })
    })
}

const HELP_LABEL: &str = "Help: ";

const HELP_HISTORY: &str = "help";

fn build_help(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let ed = cx.editor();
    let (index, refresh, load) = help::take_search(ed)
        .ok_or_else(|| CmdError::user("help.search (\\[help.search]) opens the help search"))?;
    let kinds = SEARCH_KINDS
        .into_iter()
        .map(|kind| Kind {
            key: key_of(kind),
            name: Arc::from(kind.plural()),
            tag: Arc::from(kind.tag()),
        })
        .collect();
    let board = Rc::new(Board::new(kinds, index.first.map(key_of), ctx.view));
    attach(ed, Rc::clone(&board));
    let view = ctx.view;
    let first = source(index, Rc::clone(&board), view, load);
    Ok(SessionSpec {
        keyed_source: Some(Rc::new(move |core| {
            Some(Rc::new(source(refresh(core)?, Rc::clone(&board), view, load)))
        })),
        require_match: true,
        history: Some(Arc::from(HELP_HISTORY)),
        sort: SortOrder::Store,
        preview: Some(Rc::new(HelpPreview::new(ctx.view))),
        keymap: Some(Arc::from(MAP)),
        ..SessionSpec::new(HELP_LABEL, Rc::new(first))
    })
}

/// When the index covers one kind, load the others on the first chip change.
fn source(index: help::SearchIndex, board: Rc<Board>, view: ViewId, load: help::SearchLoader) -> KindSource {
    let (entries, start) = rows(&index);
    let mut source = KindSource::new(SEARCH_PICKER, board, entries, start);
    if let Some(kind) = index.first {
        source.load_other_kinds(key_of(kind), Box::new(move |cx| rows(&load(cx, view, None))));
    }
    source
}

fn rows(index: &help::SearchIndex) -> (Vec<Entry>, Vec<Section>) {
    let entries = index
        .entries
        .iter()
        .map(|e| Entry {
            candidate: help_candidate(e),
            body: Arc::clone(&e.body),
            section: e.section.clone(),
        })
        .collect();
    let start = index
        .start
        .iter()
        .map(|section| Section {
            title: Arc::clone(&section.title),
            rows: section.entries.iter().map(help_candidate).collect(),
            shown: section.shown,
        })
        .collect();
    (entries, start)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    help::define_search_chooser(reg, choose_help);
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(SEARCH_PICKER),
            build: Rc::new(build_help),
        },
    )
}
