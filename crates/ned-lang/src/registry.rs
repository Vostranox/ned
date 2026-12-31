// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Language detection shares precedence rules with the core's major-mode detection.
//! Check the interpreter first, then content, file globs and first-line patterns.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use globset::{GlobSet, GlobSetBuilder};
use ned_base::LanguageId;
use regex::{Regex, RegexBuilder};

use crate::LanguageDef;
use crate::def::DefineError;
use crate::detect::{self, Specificity};

/// `build.rs` embeds packs separately so the editor can define them with their modes.
static MANIFESTS: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/languages.rs"));

/// Limit content rules to the prefix already read when visiting a file.
pub const SNIFF_BYTES: usize = 50_000;

/// Lookups return snapshots. Redefining a language leaves existing readers on the old definition.
#[derive(Clone, Debug, Default)]
pub struct Languages {
    entries: Vec<Option<Entry>>,
    // A surviving mode can still refer to the id while its language is withdrawn.
    names: HashMap<Arc<str>, LanguageId>,
    active: usize,
    detector: OnceLock<Detector>,
    detection_fingerprint: OnceLock<u64>,
}

#[derive(Clone, Debug)]
struct Entry {
    def: Arc<LanguageDef>,
    injection: OnceLock<Option<NamePattern>>,
    interpreters: OnceLock<Vec<NamePattern>>,
    first_line: OnceLock<Option<Regex>>,
    sniff: OnceLock<Option<Regex>>,
}

impl Languages {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn builtin() -> Result<Self, DefineError> {
        let mut languages = Self::new();
        for (file, manifest) in MANIFESTS {
            let name = file.strip_suffix(".toml").unwrap_or(file);
            let def = LanguageDef::from_manifest(languages.id_for(name), name, manifest)?;
            languages.define(def)?;
        }
        Ok(languages)
    }

    /// The id the language `name` has, or gets when it is defined.
    pub fn id_for(&self, name: &str) -> LanguageId {
        self.names
            .get(name)
            .copied()
            .unwrap_or_else(|| LanguageId(u32::try_from(self.entries.len()).unwrap_or(u32::MAX)))
    }

    /// Whether this registry has assigned `id`, even if its definition is withdrawn.
    pub fn assigned(&self, id: LanguageId) -> bool {
        id.index() < self.entries.len()
    }

    /// Reuse the name's id and leave the registry unchanged if a pattern fails to compile.
    pub fn define(&mut self, mut def: LanguageDef) -> Result<LanguageId, DefineError> {
        def.id = self.id_for(&def.name);
        Ok(self.insert(Entry::compile(def)?))
    }

    /// Use for prevalidated packs. Invalid patterns silently fail to match.
    pub fn define_lazily(&mut self, mut def: LanguageDef) -> LanguageId {
        def.id = self.id_for(&def.name);
        self.insert(Entry::lazy(Arc::new(def)))
    }

    fn insert(&mut self, entry: Entry) -> LanguageId {
        let id = entry.def.id;
        if !self.assigned(id) {
            self.names.insert(entry.def.name.clone(), id);
            self.entries.push(None);
        }
        if self.entries[id.index()].replace(entry).is_none() {
            self.active += 1;
        }
        self.detector = OnceLock::new();
        self.detection_fingerprint = OnceLock::new();
        id
    }

    /// Undo one definition without changing languages added later by other units.
    pub fn restore(&mut self, id: LanguageId, previous: Option<Arc<LanguageDef>>) {
        let Some(slot) = self.entries.get_mut(id.index()).filter(|slot| slot.is_some()) else {
            return;
        };
        *slot = previous.map(Entry::lazy);
        if slot.is_none() {
            self.active -= 1;
        }
        self.detector = OnceLock::new();
        self.detection_fingerprint = OnceLock::new();
    }

    fn entry(&self, id: LanguageId) -> Option<&Entry> {
        self.entries.get(id.index())?.as_ref()
    }

    /// The rules used by [`Self::for_file_head`], in precedence order. A new
    /// language can claim a file even if its old language has not changed.
    pub fn detection_fingerprint(&self) -> u64 {
        *self.detection_fingerprint.get_or_init(|| {
            let mut hash = xxhash_rust::xxh3::Xxh3::new();
            SNIFF_BYTES.hash(&mut hash);
            for def in self.iter() {
                def.name.hash(&mut hash);
                def.detect.hash(&mut hash);
            }
            hash.finish()
        })
    }

    pub fn get(&self, id: LanguageId) -> Option<Arc<LanguageDef>> {
        self.entry(id).map(|e| e.def.clone())
    }

    pub fn by_name(&self, name: &str) -> Option<LanguageId> {
        self.names
            .get(name)
            .copied()
            .filter(|&id| self.entry(id).is_some())
    }

    /// Whether a mode cookie names this language by its name, display name or injection pattern.
    /// A language can serve a whole buffer even when injections are disabled for it.
    pub fn matches_name(&self, id: LanguageId, name: &str) -> bool {
        self.entry(id).is_some_and(|entry| {
            entry.def.name.eq_ignore_ascii_case(name)
                || entry.def.display_name.eq_ignore_ascii_case(name)
                || entry.matches_injection(name)
        })
    }

    /// Skips content rules. Use [`Self::for_file_head`] to distinguish C++ headers from C.
    pub fn for_file(&self, path: &Path, first_line: &str) -> Option<LanguageId> {
        let first_line = first_line.trim_end_matches(['\n', '\r']);
        let detector = self.detector.get_or_init(|| Detector::new(&self.entries));
        detect::interpreter(first_line)
            .and_then(|name| detector.interpreter(name))
            .or_else(|| detector.file(path))
            .or_else(|| detector.first_line(first_line))
    }

    pub fn for_file_head(&self, path: &Path, head: &str) -> Option<LanguageId> {
        let first_line = head.lines().next().unwrap_or_default();
        let detector = self.detector.get_or_init(|| Detector::new(&self.entries));
        detect::interpreter(first_line)
            .and_then(|name| detector.interpreter(name))
            .or_else(|| detector.sniff(path, prefix(head, SNIFF_BYTES)))
            .or_else(|| detector.file(path))
            .or_else(|| detector.first_line(first_line))
    }

    /// Compile only the interpreter patterns reached, newest first.
    pub fn for_interpreter(&self, name: &str) -> Option<LanguageId> {
        self.entries
            .iter()
            .rev()
            .flatten()
            .find(|e| e.interpreters().iter().any(|p| p.is_match(name)))
            .map(|e| e.def.id)
    }

    /// An exact name outranks injection patterns, even if the named language disallows injections.
    pub fn for_injection(&self, name: &str) -> Option<LanguageId> {
        let id = self.by_name(name).or_else(|| {
            self.entries
                .iter()
                .flatten()
                .find(|e| e.matches_injection(name))
                .map(|e| e.def.id)
        })?;
        self.entry(id).is_some_and(|e| e.def.injectable).then_some(id)
    }

    /// Every definition, in id order.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<LanguageDef>> {
        self.entries.iter().flatten().map(|e| &e.def)
    }

    pub fn len(&self) -> usize {
        self.active
    }

    pub fn is_empty(&self) -> bool {
        self.active == 0
    }
}

impl Entry {
    fn compile(def: LanguageDef) -> Result<Self, DefineError> {
        let name = &def.name;
        let injection = def
            .injection
            .as_ref()
            .map(|p| injection_pattern(p).map_err(|e| pattern_error(name, "injection", p, e.to_string())))
            .transpose()?;
        let interpreters: Vec<NamePattern> = def
            .detect
            .interpreters
            .iter()
            .map(|p| {
                interpreter_pattern(p).map_err(|e| pattern_error(name, "interpreters", p, e.to_string()))
            })
            .collect::<Result<_, _>>()?;
        let first_line = def
            .detect
            .first_line
            .as_ref()
            .map(|p| Regex::new(p).map_err(|e| pattern_error(name, "first_line", p, e.to_string())))
            .transpose()?;
        for glob in &def.detect.files {
            detect::file_glob(glob, false).map_err(|e| pattern_error(name, "files", glob, e.to_string()))?;
        }
        let sniff = match &def.detect.sniff {
            None => None,
            Some(sniff) => {
                for glob in &sniff.files {
                    detect::file_glob(glob, false)
                        .map_err(|e| pattern_error(name, "sniff.files", glob, e.to_string()))?;
                }
                let head = sniff_pattern(&sniff.head)
                    .map_err(|e| pattern_error(name, "sniff.head", &sniff.head, e.to_string()))?;
                Some(head)
            }
        };
        Ok(Self {
            def: Arc::new(def),
            injection: OnceLock::from(injection),
            interpreters: OnceLock::from(interpreters),
            first_line: OnceLock::from(first_line),
            sniff: OnceLock::from(sniff),
        })
    }

    fn lazy(def: Arc<LanguageDef>) -> Self {
        Self {
            def,
            injection: OnceLock::new(),
            interpreters: OnceLock::new(),
            first_line: OnceLock::new(),
            sniff: OnceLock::new(),
        }
    }

    fn matches_injection(&self, name: &str) -> bool {
        self.injection
            .get_or_init(|| {
                let pattern = self.def.injection.as_deref()?;
                injection_pattern(pattern).ok()
            })
            .as_ref()
            .is_some_and(|re| re.is_match(name))
    }

    fn interpreters(&self) -> &[NamePattern] {
        self.interpreters.get_or_init(|| {
            let patterns = &self.def.detect.interpreters;
            patterns
                .iter()
                .filter_map(|p| interpreter_pattern(p).ok())
                .collect()
        })
    }

    fn first_line(&self) -> Option<&Regex> {
        self.first_line
            .get_or_init(|| Regex::new(self.def.detect.first_line.as_deref()?).ok())
            .as_ref()
    }

    fn sniff(&self) -> Option<&Regex> {
        self.sniff
            .get_or_init(|| sniff_pattern(&self.def.detect.sniff.as_ref()?.head).ok())
            .as_ref()
    }
}

fn injection_pattern(pattern: &str) -> Result<NamePattern, regex::Error> {
    NamePattern::new(pattern, true, || {
        RegexBuilder::new(&format!("^(?:{pattern})$"))
            .case_insensitive(true)
            .build()
    })
}

fn interpreter_pattern(pattern: &str) -> Result<NamePattern, regex::Error> {
    NamePattern::new(pattern, false, || detect::interpreter_pattern(pattern))
}

fn sniff_pattern(head: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(head).multi_line(true).build()
}

#[derive(Clone, Debug)]
struct Detector {
    names: Globs,
    name_rules: Vec<(LanguageId, Specificity)>,
    paths: Globs,
    path_rules: Vec<(LanguageId, Specificity)>,
    interpreters: Vec<(NamePattern, LanguageId)>,
    first_lines: Vec<(Regex, LanguageId)>,
    sniffs: Vec<Sniffs>,
}

#[derive(Clone, Debug)]
struct Sniffs {
    names: [GlobRules; 2],
    paths: [GlobRules; 2],
    head: Regex,
    id: LanguageId,
}

impl Detector {
    fn new(entries: &[Option<Entry>]) -> Self {
        let (mut names, mut paths) = (Globs::builder(), Globs::builder());
        let (mut name_rules, mut path_rules) = (Vec::new(), Vec::new());
        let mut interpreters = Vec::new();
        let mut first_lines = Vec::new();
        let mut sniffs = Vec::new();
        for entry in entries.iter().flatten() {
            let id = entry.def.id;
            if let (Some(sniff), Some(head)) = (&entry.def.detect.sniff, entry.sniff()) {
                let (mut names, mut paths) = ([Vec::new(), Vec::new()], [Vec::new(), Vec::new()]);
                for pattern in &sniff.files {
                    let sets = if pattern.contains('/') {
                        &mut paths
                    } else {
                        &mut names
                    };
                    for (fold, set) in sets.iter_mut().enumerate() {
                        if let Ok(glob) = detect::file_glob(pattern, fold == 1) {
                            set.push((set.len(), glob));
                        }
                    }
                }
                sniffs.push(Sniffs {
                    names: names.map(GlobRules::new),
                    paths: paths.map(GlobRules::new),
                    head: head.clone(),
                    id,
                });
            }
            for pattern in &entry.def.detect.files {
                // Skipping an invalid glob and its rule together keeps their indices aligned.
                let Ok(glob) = detect::file_glob(pattern, false) else {
                    continue;
                };
                let (globs, rules) = if pattern.contains('/') {
                    (&mut paths, &mut path_rules)
                } else {
                    (&mut names, &mut name_rules)
                };
                globs.add(pattern, glob);
                rules.push((id, detect::specificity(pattern)));
            }
            interpreters.extend(entry.interpreters().iter().map(|re| (re.clone(), id)));
            first_lines.extend(entry.first_line().map(|re| (re.clone(), id)));
        }
        Self {
            names: names.build(),
            name_rules,
            paths: paths.build(),
            path_rules,
            interpreters,
            first_lines,
            sniffs,
        }
    }

    fn sniff(&self, path: &Path, head: &str) -> Option<LanguageId> {
        let name = path.file_name()?.to_string_lossy();
        let name = detect::sans_versions(&name);
        let full = path.with_file_name(name);
        let full = ned_platform::path::shown(&full);
        let any = |[sensitive, folded]: &[GlobRules; 2], text: &str| {
            sensitive.is_match(text) || folded.is_match(text)
        };
        self.sniffs
            .iter()
            .rev()
            .find(|rule| (any(&rule.names, name) || any(&rule.paths, &full)) && rule.head.is_match(head))
            .map(|rule| rule.id)
    }

    fn interpreter(&self, name: &str) -> Option<LanguageId> {
        self.interpreters
            .iter()
            .rev()
            .find(|(re, _)| re.is_match(name))
            .map(|(_, id)| *id)
    }

    fn first_line(&self, line: &str) -> Option<LanguageId> {
        self.first_lines
            .iter()
            .rev()
            .find(|(re, _)| re.is_match(line))
            .map(|(_, id)| *id)
    }

    fn file(&self, path: &Path) -> Option<LanguageId> {
        let name = path.file_name()?.to_string_lossy();
        detect::names(&name).find_map(|candidate| {
            let full = path.with_file_name(candidate);
            let full = ned_platform::path::shown(&full);
            [false, true]
                .into_iter()
                .find_map(|fold| self.file_name(candidate, &full, fold))
        })
    }

    fn file_name(&self, name: &str, full: &str, fold: bool) -> Option<LanguageId> {
        let (name, full) = if fold {
            (Cow::Owned(name.to_lowercase()), Cow::Owned(full.to_lowercase()))
        } else {
            (Cow::Borrowed(name), Cow::Borrowed(full))
        };
        let by_name = self
            .names
            .get(fold)
            .matches(&name)
            .into_iter()
            .map(|g| self.name_rules[g]);
        let by_path = self
            .paths
            .get(fold)
            .matches(&full)
            .into_iter()
            .map(|g| self.path_rules[g]);
        // IDs follow first definition order and break ties only after glob specificity.
        by_name
            .chain(by_path)
            .max_by(|(a_id, a), (b_id, b)| a.cmp(b).then(a_id.cmp(b_id)))
            .map(|(id, _)| id)
    }
}

/// Plain alternatives such as `clojure|clj|edn` need no regex compilation.
#[derive(Clone, Debug)]
enum NamePattern {
    Names { names: Box<[Box<str>]>, fold: bool },
    Regex(Regex),
}

impl NamePattern {
    fn new(
        pattern: &str,
        fold: bool,
        compile: impl FnOnce() -> Result<Regex, regex::Error>,
    ) -> Result<Self, regex::Error> {
        let plain = |name: &str| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        };
        if pattern.split('|').all(plain) {
            let names = pattern.split('|').map(Box::from).collect();
            return Ok(Self::Names { names, fold });
        }
        compile().map(Self::Regex)
    }

    fn is_match(&self, name: &str) -> bool {
        match self {
            Self::Names { names, fold: true } => names.iter().any(|n| n.eq_ignore_ascii_case(name)),
            Self::Names { names, fold: false } => names.iter().any(|n| **n == *name),
            Self::Regex(re) => re.is_match(name),
        }
    }
}

/// Lowercase both globs and names to preserve globset's extension and literal lookups.
/// Its case-insensitive mode would compile those globs into a single regex.
#[derive(Clone, Debug)]
struct Globs {
    patterns: Vec<Arc<str>>,
    sensitive: GlobRules,
    folded: OnceLock<GlobRules>,
}

struct GlobsBuilder {
    patterns: Vec<Arc<str>>,
    sensitive: Vec<(usize, globset::Glob)>,
}

impl Globs {
    fn builder() -> GlobsBuilder {
        GlobsBuilder {
            patterns: Vec::new(),
            sensitive: Vec::new(),
        }
    }

    fn get(&self, fold: bool) -> &GlobRules {
        if fold {
            self.folded.get_or_init(|| {
                GlobRules::new(
                    self.patterns
                        .iter()
                        .enumerate()
                        .filter_map(|(i, pattern)| {
                            detect::file_glob(&pattern.to_lowercase(), false)
                                .ok()
                                .map(|glob| (i, glob))
                        })
                        .collect(),
                )
            })
        } else {
            &self.sensitive
        }
    }
}

impl GlobsBuilder {
    fn add(&mut self, pattern: &Arc<str>, glob: globset::Glob) {
        self.patterns.push(Arc::clone(pattern));
        self.sensitive.push((self.sensitive.len(), glob));
    }

    fn build(self) -> Globs {
        Globs {
            patterns: self.patterns,
            sensitive: GlobRules::new(self.sensitive),
            folded: OnceLock::new(),
        }
    }
}

/// Lowercasing a range such as [Z-a] may make it invalid. Keep the original
/// rule numbers even when a folded pattern has to be omitted.
#[derive(Clone, Debug)]
enum GlobRules {
    Set(GlobSet, Vec<usize>),
    Individual(Vec<(usize, globset::GlobMatcher)>),
}

impl GlobRules {
    fn new(globs: Vec<(usize, globset::Glob)>) -> Self {
        let mut builder = GlobSetBuilder::new();
        for (_, glob) in &globs {
            builder.add(glob.clone());
        }
        match builder.build() {
            Ok(set) => Self::Set(set, globs.into_iter().map(|(i, _)| i).collect()),
            // A combined regex can exceed the size limit even if the rules fit individually.
            Err(_) => Self::Individual(globs.into_iter().map(|(i, g)| (i, g.compile_matcher())).collect()),
        }
    }

    fn matches(&self, path: &str) -> Vec<usize> {
        match self {
            Self::Set(set, ids) => {
                let mut matches = set.matches(path);
                for i in &mut matches {
                    *i = ids[*i];
                }
                matches
            }
            Self::Individual(all) => all
                .iter()
                .filter_map(|(i, m)| m.is_match(path).then_some(*i))
                .collect(),
        }
    }

    fn is_match(&self, path: &str) -> bool {
        match self {
            Self::Set(set, _) => set.is_match(path),
            Self::Individual(all) => all.iter().any(|(_, m)| m.is_match(path)),
        }
    }
}

fn prefix(s: &str, n: usize) -> &str {
    let mut end = n.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn pattern_error(name: &Arc<str>, field: &'static str, pattern: &Arc<str>, message: String) -> DefineError {
    DefineError::Pattern {
        name: name.clone(),
        field,
        pattern: pattern.clone(),
        message,
    }
}
