// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compile on the CPU pool in two stages so highlighting can start before
//! other queries are ready. A failure affects only that kind of query.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use futures_util::future::join_all;
use ned_base::{CancelToken, CpuPool, ErrorKind, Kinded, LanguageId, Prio};
use parking_lot::Mutex;
use xxhash_rust::xxh3::Xxh3;

use super::{LangQuery, QueryError, QueryFiles, QueryKind};
use crate::def::{ErrorFaces, LanguageDef, PatternRef, QueryPaths};
use crate::grammar::{Grammar, GrammarError, Grammars};
use crate::registry::Languages;

const FIRST: [QueryKind; 2] = [QueryKind::Highlights, QueryKind::Injections];

pub struct QuerySet {
    language: LanguageId,
    grammar: Grammar,
    paths: QueryPaths,
    skip: Vec<PatternRef>,
    errors: ErrorFaces,
    files: QueryFiles,
    queries: [OnceLock<Compiled>; QueryKind::COUNT],
}

enum Compiled {
    Absent,
    Ready(LangQuery, u64),
    Failed(QueryError),
}

impl QuerySet {
    /// Run on the CPU pool. Compiling just highlights and injections can take 150 ms.
    pub fn compile(def: &LanguageDef, grammar: &Grammar, files: &QueryFiles) -> Self {
        let set = Self {
            language: def.id,
            grammar: grammar.clone(),
            paths: def.queries.clone(),
            skip: def.skip.clone(),
            errors: def.errors,
            files: files.clone(),
            queries: Default::default(),
        };
        for kind in FIRST {
            set.compiled(kind);
        }
        set
    }

    /// Run on the CPU pool after the first highlight. Repeated calls do nothing.
    pub fn complete(&self) {
        for kind in QueryKind::ALL {
            self.compiled(kind);
        }
    }

    /// Whether each kind has a result (compiled, absent or failed).
    pub fn is_complete(&self) -> bool {
        self.queries.iter().all(|q| q.get().is_some())
    }

    pub fn language(&self) -> LanguageId {
        self.language
    }

    pub fn grammar(&self) -> &Grammar {
        &self.grammar
    }

    /// For persistent caches, include the grammar, resolved query and skipped patterns.
    /// Reading inherited files blocks, so run this on the CPU pool.
    pub fn fingerprint(&self, kind: QueryKind) -> Option<u64> {
        match self.queries[kind.index()].get() {
            Some(Compiled::Ready(_, fingerprint)) => Some(*fingerprint),
            Some(_) => None,
            None => Some(self.source_fingerprint(&self.files.resolve(self.paths.get(kind)?).ok()?.text)),
        }
    }

    fn source_fingerprint(&self, source: &str) -> u64 {
        let language = self.grammar.language();
        let mut hasher = Xxh3::new();
        hasher.write(self.grammar.name().as_bytes());
        for count in [
            language.abi_version(),
            language.parse_state_count(),
            language.node_kind_count(),
            language.field_count(),
        ] {
            hasher.write_usize(count);
        }
        let ids = |count: usize| (0..=count).filter_map(|id| u16::try_from(id).ok());
        let kinds = ids(language.node_kind_count()).filter_map(|id| language.node_kind_for_id(id));
        let fields = ids(language.field_count()).filter_map(|id| language.field_name_for_id(id));
        for name in kinds.chain(fields) {
            hasher.write(name.as_bytes());
            hasher.write_u8(0);
        }
        hasher.write(source.as_bytes());
        self.skip.hash(&mut hasher);
        hasher.finish()
    }

    /// Never blocks. `None` can also mean compilation is still pending.
    pub fn get(&self, kind: QueryKind) -> Option<&LangQuery> {
        match self.queries[kind.index()].get() {
            Some(Compiled::Ready(query, _)) => Some(query),
            _ => None,
        }
    }

    pub fn failures(&self) -> impl Iterator<Item = (QueryKind, &QueryError)> {
        QueryKind::ALL
            .into_iter()
            .filter_map(|kind| match self.queries[kind.index()].get() {
                Some(Compiled::Failed(error)) => Some((kind, error)),
                _ => None,
            })
    }

    pub fn error_faces(&self) -> ErrorFaces {
        self.errors
    }

    /// Whether the grammar and query settings still match. This does not reread the query files.
    pub(crate) fn is_current(&self, def: &LanguageDef, grammar: &Grammar) -> bool {
        self.grammar.serial() == grammar.serial()
            && self.paths == def.queries
            && self.skip == def.skip
            && self.errors == def.errors
    }

    fn compiled(&self, kind: QueryKind) -> &Compiled {
        self.queries[kind.index()].get_or_init(|| match self.paths.get(kind) {
            None => Compiled::Absent,
            Some(path) => {
                let source = match self.files.resolve(path) {
                    Ok(source) => source,
                    Err(error) => return Compiled::Failed(error),
                };
                let fingerprint = self.source_fingerprint(&source.text);
                match LangQuery::compile_source(self.grammar.language(), kind, path, source, &self.skip) {
                    Ok(query) => Compiled::Ready(query, fingerprint),
                    Err(error) => Compiled::Failed(error),
                }
            }
        })
    }
}

impl fmt::Debug for QuerySet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let compiled: Vec<&LangQuery> = QueryKind::ALL.into_iter().filter_map(|k| self.get(k)).collect();
        f.debug_struct("QuerySet")
            .field("language", &self.language)
            .field("grammar", &self.grammar)
            .field("queries", &compiled)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PrepareError {
    #[error("no language with id {}", .0.0)]
    UnknownLanguage(LanguageId),
    #[error("language {0} has no grammar")]
    NoGrammar(Arc<str>),
    #[error(transparent)]
    Grammar(#[from] GrammarError),
    #[error("the query compilation was cancelled")]
    Cancelled,
}

impl Kinded for PrepareError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::UnknownLanguage(_) | Self::NoGrammar(_) => ErrorKind::NotFound,
            Self::Grammar(e) => e.kind(),
            Self::Cancelled => ErrorKind::Cancelled,
        }
    }
}

/// Lookups never compile. Call [`Queries::invalidate`] to pick up edits to
/// query files at unchanged paths.
/// Recheck the cache after taking the language lock. Another worker may have filled it.
pub struct Queries {
    files: QueryFiles,
    sets: Mutex<HashMap<LanguageId, Arc<QuerySet>>>,
    compiling: Mutex<HashMap<LanguageId, Arc<Mutex<()>>>>,
}

impl Queries {
    pub fn new(files: QueryFiles) -> Self {
        Self {
            files,
            sets: Mutex::default(),
            compiling: Mutex::default(),
        }
    }

    pub fn files(&self) -> &QueryFiles {
        &self.files
    }

    pub fn get(&self, language: LanguageId) -> Option<Arc<QuerySet>> {
        self.sets.lock().get(&language).cloned()
    }

    /// `None` invalidates all languages. Existing callers keep their sets.
    pub fn invalidate(&self, language: Option<LanguageId>) {
        let mut compiling = self.compiling.lock();
        let mut sets = self.sets.lock();
        match language {
            Some(id) => {
                compiling.remove(&id);
                sets.remove(&id);
            }
            None => {
                compiling.clear();
                sets.clear();
            }
        }
    }

    pub fn compile(&self, def: &LanguageDef, grammar: &Grammar) -> Arc<QuerySet> {
        let current = |queries: &Self| queries.get(def.id).filter(|s| s.is_current(def, grammar));
        if let Some(set) = current(self) {
            return set;
        }
        let lock = self.compiling.lock().entry(def.id).or_default().clone();
        let _compiling = lock.lock();
        if let Some(set) = current(self) {
            return set;
        }
        let set = Arc::new(QuerySet::compile(def, grammar, &self.files));
        // Invalidation retires the lock along with the cached set.
        let compiling = self.compiling.lock();
        if compiling
            .get(&def.id)
            .is_some_and(|current| Arc::ptr_eq(current, &lock))
        {
            self.sets.lock().insert(def.id, set.clone());
        }
        set
    }

    pub fn prepare(&self, def: &LanguageDef, grammars: &Grammars) -> Result<Arc<QuerySet>, PrepareError> {
        let spec = def
            .grammar
            .as_ref()
            .ok_or_else(|| PrepareError::NoGrammar(def.name.clone()))?;
        let grammar = grammars.load(spec)?;
        Ok(self.compile(def, &grammar))
    }

    /// Results are in input order, regardless of which job finishes first.
    pub fn prewarm(
        self: &Arc<Self>,
        pool: &CpuPool,
        prio: Prio,
        languages: Arc<Languages>,
        grammars: Grammars,
        ids: Vec<LanguageId>,
        tok: CancelToken,
    ) -> impl Future<Output = Vec<Result<Arc<QuerySet>, PrepareError>>> + Send + 'static {
        let jobs: Vec<_> = ids
            .into_iter()
            .map(|id| {
                let (queries, languages, grammars) = (self.clone(), languages.clone(), grammars.clone());
                pool.run(prio, tok.clone(), move |tok| {
                    tok.check().map_err(|_| PrepareError::Cancelled)?;
                    let def = languages.get(id).ok_or(PrepareError::UnknownLanguage(id))?;
                    let set = queries.prepare(&def, &grammars)?;
                    tok.check().map_err(|_| PrepareError::Cancelled)?;
                    set.complete();
                    Ok(set)
                })
            })
            .collect();
        async move {
            join_all(jobs)
                .await
                .into_iter()
                .map(|outcome| outcome.unwrap_or(Err(PrepareError::Cancelled)))
                .collect()
        }
    }
}

impl fmt::Debug for Queries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Queries")
            .field("files", &self.files)
            .field("sets", &self.sets.lock().len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalidation_retires_an_in_flight_compilation() {
        let cache = Queries::new(QueryFiles::embedded());
        let id = LanguageId(1);
        for language in [Some(id), None] {
            let ticket = cache.compiling.lock().entry(id).or_default().clone();
            cache.invalidate(language);
            assert!(
                !cache
                    .compiling
                    .lock()
                    .get(&id)
                    .is_some_and(|current| Arc::ptr_eq(current, &ticket))
            );
        }
    }
}
