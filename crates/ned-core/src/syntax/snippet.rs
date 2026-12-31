// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Highlight code outside buffers on any thread. Cache repeated completion labels as the user types.

use std::cell::RefCell;
use std::ops::Range;
use std::sync::{Arc, Weak};

use ned_base::{BufferId, FaceId, LanguageId};
use ned_lang::{Face, Highlighter, QuerySet};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;

use super::decorator::{self, FaceTable};
use super::languages::{LanguageService, language_def, languages};
use crate::editor::Editor;

const CACHE_SNIPPETS: usize = 4096;

thread_local! {
    static HIGHLIGHTER: RefCell<Highlighter> = RefCell::new(Highlighter::new());
}

type Captures = Arc<[(Range<usize>, Face)]>;

/// Cache captures before theme resolution so theme changes can reuse them.
#[derive(Default)]
struct Cache {
    snippets: FxHashMap<Box<str>, Vec<(Range<usize>, Captures)>>,
    len: usize,
}

impl Cache {
    fn get(&self, source: &str, range: &Range<usize>) -> Option<Captures> {
        self.snippets
            .get(source)?
            .iter()
            .find(|(r, _)| r == range)
            .map(|(_, hits)| Arc::clone(hits))
    }

    fn store(&mut self, source: &str, range: Range<usize>, captures: Captures) -> Captures {
        if let Some(kept) = self.get(source, &range) {
            return kept;
        }
        if self.len >= CACHE_SNIPPETS {
            *self = Self::default();
        }
        self.len += 1;
        self.snippets
            .entry(Box::from(source))
            .or_default()
            .push((range, Arc::clone(&captures)));
        captures
    }
}

/// Recompiling queries invalidates the language’s cache.
#[derive(Default)]
struct Caches(FxHashMap<LanguageId, (Weak<QuerySet>, Arc<Mutex<Cache>>)>);

#[derive(Clone)]
pub struct SnippetFaces {
    queries: Arc<QuerySet>,
    faces: FaceTable,
    cache: Arc<Mutex<Cache>>,
}

impl std::fmt::Debug for SnippetFaces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnippetFaces")
            .field("language", &self.queries.language())
            .finish_non_exhaustive()
    }
}

impl SnippetFaces {
    /// Available after language preparation, even before the first parse.
    pub fn of_buffer(ed: &mut Editor, b: BufferId) -> Option<SnippetFaces> {
        let id = language_def(ed, b)?.id;
        Self::of_language(ed, id)
    }

    /// Accepts language names and injection aliases.
    pub fn named(ed: &mut Editor, name: &str) -> Option<SnippetFaces> {
        let id = languages(ed).for_injection(name)?;
        Self::of_language(ed, id)
    }

    pub fn of_language(ed: &mut Editor, id: LanguageId) -> Option<SnippetFaces> {
        let queries = Arc::clone(&ed.ext.get::<LanguageService>()?.prepared(id)?.queries);
        let faces = decorator::faces(ed);
        let caches = &mut ed.ext.get_or_default::<Caches>().0;
        let entry = caches.entry(id).or_default();
        if !Weak::ptr_eq(&entry.0, &Arc::downgrade(&queries)) {
            *entry = (Arc::downgrade(&queries), Arc::default());
        }
        let cache = Arc::clone(&entry.1);
        Some(SnippetFaces {
            queries,
            faces,
            cache,
        })
    }

    /// The faces in `range` of `source`, parsed on its own. The sorted, disjoint byte ranges are
    /// relative to `range.start` and omit uncaptured bytes and faces the theme leaves out.
    pub fn highlight(&self, source: &str, range: Range<usize>) -> Vec<(Range<usize>, FaceId)> {
        self.highlight_where(source, range, |_| true)
    }

    /// [`SnippetFaces::highlight`] keeping only the captures `keep` accepts by name (`variable.parameter`),
    /// or by face name (`syntax-variable-name`) when there is no capture name.
    pub fn highlight_where(
        &self,
        source: &str,
        range: Range<usize>,
        keep: impl Fn(&str) -> bool,
    ) -> Vec<(Range<usize>, FaceId)> {
        self.captures(source, range)
            .iter()
            .filter(|(_, face)| keep(face.capture().unwrap_or_else(|| face.name())))
            .filter_map(|(range, face)| Some((range.clone(), self.faces.get(*face)?)))
            .collect()
    }

    fn captures(&self, source: &str, range: Range<usize>) -> Captures {
        if let Some(captures) = self.cache.lock().get(source, &range) {
            return captures;
        }
        let captures: Captures = HIGHLIGHTER.with_borrow_mut(|highlighter| {
            highlighter
                .highlight_snippet(&self.queries, source, range.clone())
                .into_iter()
                .map(|span| (span.range, span.face))
                .collect()
        });
        self.cache.lock().store(source, range, captures)
    }

    pub fn capture(ed: &mut Editor, name: &str) -> Option<FaceId> {
        decorator::faces(ed).get(Face::for_capture(name)?)
    }
}
