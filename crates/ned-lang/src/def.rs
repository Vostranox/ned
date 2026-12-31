// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Language definitions shared by TOML manifests and `ned.language.define`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use ned_base::{ErrorKind, Kinded, LanguageId};
use regex_cursor::engines::meta::Regex;
use serde::Deserialize;

use crate::grammar::builtin;
use crate::indent::IndentSpec;
use crate::query::{Face, QueryKind};
use crate::syntax::lang::LangSyntax;
use crate::thing::Structure;

/// Round up the largest measured ratio (CMake, 64.5) to keep the default tree budget conservative.
pub const TREE_BYTES_PER_BYTE: f64 = 65.0;

/// Reject implausible ratios so tree size estimates stay finite.
const TREE_BYTES_BOUNDS: std::ops::RangeInclusive<f64> = 1.0..=1000.0;

/// A millisecond per byte is 1,000 times the slowest measured parse.
const MAX_NS_PER_BYTE: f64 = 1e6;

/// Redefining a language replaces the registry entry. Existing snapshots keep the old definition.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct LanguageDef {
    /// Stable across redefinitions so modes and caches can key on it.
    pub id: LanguageId,
    pub name: Arc<str>,
    pub display_name: Arc<str>,
    pub detect: Detect,
    /// Matches whole injection names case-insensitively. The language's own name always matches.
    pub injection: Option<Arc<str>>,
    pub grammar: Option<GrammarSpec>,
    pub queries: QueryPaths,
    /// Skip patterns without editing upstream query files.
    pub skip: Vec<PatternRef>,
    pub errors: ErrorFaces,
    /// Disable for `comment` to keep a single face unless tag or link highlighting is requested.
    pub injectable: bool,
    pub syntax: Arc<LangSyntax>,
    pub structure: Arc<Structure>,
    pub indent: Arc<IndentSpec>,
    pub fontify: Arc<Fontify>,
    pub formatter: Option<Arc<str>>,
}

impl LanguageDef {
    /// The registry replaces the supplied id when defining the language.
    pub fn new(id: LanguageId, name: impl Into<Arc<str>>) -> Self {
        let name = name.into();
        Self {
            id,
            display_name: name.clone(),
            name,
            detect: Detect::default(),
            injection: None,
            grammar: None,
            queries: QueryPaths::default(),
            skip: Vec::new(),
            errors: ErrorFaces::Off,
            injectable: true,
            syntax: Arc::new(LangSyntax::plain().clone()),
            structure: Arc::new(Structure::syntax_only()),
            indent: Arc::new(IndentSpec::plain()),
            fontify: Arc::new(Fontify::default()),
            formatter: None,
        }
    }

    pub fn from_manifest(id: LanguageId, name: &str, manifest: &str) -> Result<Self, DefineError> {
        let bad = |message: String| DefineError::Manifest {
            name: name.into(),
            message,
        };
        let m: Manifest = toml::from_str(manifest).map_err(|e| bad(e.to_string()))?;
        let mut def = Self::new(id, name);
        if let Some(display) = m.display_name {
            def.display_name = display.into();
        }
        def.detect = Detect {
            files: shared_strings(m.files),
            interpreters: shared_strings(m.interpreters),
            first_line: m.first_line.map(Arc::from),
            sniff: m.sniff.map(|s| Sniff {
                files: shared_strings(s.files),
                head: s.head.into(),
            }),
        };
        def.injection = m.injection.map(Arc::from);
        def.injectable = m.injectable;
        def.formatter = m.formatter.map(Arc::from);
        def.errors = m.errors;
        def.skip = m
            .skip
            .iter()
            .map(|s| PatternRef::parse(s).ok_or_else(|| bad(format!("skip {s:?} is not file:line"))))
            .collect::<Result<_, _>>()?;
        def.grammar = m.grammar.map(|g| g.into_spec(name)).transpose().map_err(bad)?;
        for (kind, path) in m.queries {
            let kind =
                QueryKind::from_name(&kind).ok_or_else(|| bad(format!("unknown query kind {kind}")))?;
            def.queries.set(kind, path);
        }
        if let Some(fontify) = m.fontify {
            def.fontify = Arc::new(fontify.into_fontify().map_err(bad)?);
        }
        if let Some(syntax) = crate::syntax::lang::builtin(name) {
            def.syntax = Arc::new(syntax.clone());
        }
        if let Some(structure) = crate::thing::lang::builtin(name) {
            def.structure = Arc::new(structure.clone());
        }
        if let Some(indent) = crate::indent::lang::builtin(name) {
            def.indent = Arc::new(indent.clone());
        }
        Ok(def)
    }
}

/// Comment and string nodes seed corrections after edits and keep chunk starts outside constructs.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Fontify {
    /// Enable only when the table and tree agree on the `fontify_agree` fixtures.
    pub syntactic: bool,
    /// Without a tree, fontification checkpoints can place chunk windows even when `syntactic` is off.
    /// Disable where the table misses multiline constructs such as Markdown fences.
    pub boundaries: bool,
    /// Used until the buffer measures its first parse.
    pub parse_ns_per_byte: Option<f64>,
    /// Converts the tree memory budget to a text limit for `syntax.whole_tree_max_bytes`.
    pub tree_bytes_per_byte: f64,
    pub comment_nodes: Vec<Arc<str>>,
    /// Includes string-like constructs such as chars, heredocs and code fences.
    pub string_nodes: Vec<Arc<str>>,
    pub faces: RegionFaces,
    /// Empty when the query identifies doc comments by position.
    pub doc_prefixes: Vec<Arc<str>>,
    pub char_quote: Option<char>,
    pub escape: Option<Regex>,
    /// Node kinds the tree paints as comments or strings that the syntax table cannot see.
    /// `fontify_agree` ignores colour differences where the tree paints these nodes.
    pub tree_only: Vec<Arc<str>>,
}

impl Default for Fontify {
    fn default() -> Self {
        Self {
            syntactic: false,
            boundaries: true,
            parse_ns_per_byte: None,
            tree_bytes_per_byte: TREE_BYTES_PER_BYTE,
            comment_nodes: vec!["comment".into(), "line_comment".into(), "block_comment".into()],
            string_nodes: Vec::new(),
            faces: RegionFaces::of(&Captures::default()),
            doc_prefixes: Vec::new(),
            char_quote: None,
            escape: None,
            tree_only: Vec::new(),
        }
    }
}

impl Fontify {
    pub fn is_comment(&self, kind: &str) -> bool {
        self.comment_nodes.iter().any(|k| **k == *kind)
    }

    pub fn is_string(&self, kind: &str) -> bool {
        self.string_nodes.iter().any(|k| **k == *kind)
    }

    pub fn is_construct(&self, kind: &str) -> bool {
        self.is_comment(kind) || self.is_string(kind)
    }

    pub fn uses_checkpoints(&self) -> bool {
        self.syntactic || self.boundaries
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionFaces {
    pub comment: Option<Face>,
    pub doc: Option<Face>,
    pub string: Option<Face>,
    pub char: Option<Face>,
    pub escape: Option<Face>,
}

impl RegionFaces {
    fn of(captures: &Captures) -> Self {
        Self {
            comment: Face::for_capture(&captures.comment),
            doc: Face::for_capture(&captures.doc),
            string: Face::for_capture(&captures.string),
            char: Face::for_capture(&captures.char),
            escape: Face::for_capture(&captures.escape),
        }
    }

    /// Compare fallback faces so typing after `comment.line` continues a `comment`.
    pub fn continues(&self, painted: Face) -> bool {
        [self.comment, self.doc, self.string, self.char]
            .into_iter()
            .flatten()
            .any(|face| face.emacs() == painted.emacs())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Captures {
    comment: String,
    doc: String,
    string: String,
    char: String,
    escape: String,
}

impl Default for Captures {
    fn default() -> Self {
        Self {
            comment: "comment".into(),
            doc: "comment.documentation".into(),
            string: "string".into(),
            char: "constant.character".into(),
            escape: "constant.character.escape".into(),
        }
    }
}

/// The registry compiles and validates these patterns when the language is defined.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Detect {
    /// Globs with `/` match path suffixes. Others match only the file name.
    pub files: Vec<Arc<str>>,
    /// Interpreters of a `#!` line, regexes matched against the interpreter's whole file name
    /// (`python[0-9.]*` matches `#!/usr/bin/env python3`).
    pub interpreters: Vec<Arc<str>>,
    /// This regex is consulted only after file globs.
    pub first_line: Option<Arc<str>>,
    /// Can override another language's file globs, e.g. for C++ in a `.h` file.
    pub sniff: Option<Sniff>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Sniff {
    /// Matched without backup or version suffixes.
    pub files: Vec<Arc<str>>,
    /// A regex searched in the file's first [`SNIFF_BYTES`](crate::registry::SNIFF_BYTES) bytes, `^` and
    /// `$` at line boundaries.
    pub head: Arc<str>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorFaces {
    /// Incomplete code can produce ERROR nodes during editing.
    #[default]
    Off,
    /// Paint only if the entire visible part of the node is unstyled.
    Fill,
    Override,
}

/// `file:line` uses the 1-based line where the pattern starts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PatternRef {
    /// Relative to `runtime/queries/`.
    pub file: Arc<str>,
    pub line: usize,
}

impl PatternRef {
    pub fn parse(s: &str) -> Option<Self> {
        let (file, line) = s.rsplit_once(':')?;
        Some(Self {
            file: file.into(),
            line: line.parse().ok().filter(|&l| l > 0)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GrammarSpec {
    /// Also names the library and, by default, the source directory.
    pub name: Arc<str>,
    /// The C function the grammar exports, `tree_sitter_<name>` unless a fork renamed it.
    pub symbol: Arc<str>,
    pub link: Link,
    pub source: GrammarSource,
}

impl GrammarSpec {
    pub fn new(name: impl Into<Arc<str>>) -> Self {
        let name = name.into();
        Self {
            symbol: format!("tree_sitter_{}", name.replace(['-', '.'], "_")).into(),
            link: if builtin::contains(&name) {
                Link::Static
            } else {
                Link::Dynamic
            },
            source: GrammarSource::Vendored(name.clone()),
            name,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Link {
    Static,
    Dynamic,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GrammarSource {
    Vendored(Arc<str>),
    Dir(PathBuf),
    Library(PathBuf),
}

/// Paths are relative to `runtime/queries/`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryPaths([Option<Arc<str>>; QueryKind::COUNT]);

impl QueryPaths {
    pub fn get(&self, kind: QueryKind) -> Option<&str> {
        self.0[kind.index()].as_deref()
    }

    pub fn set(&mut self, kind: QueryKind, path: impl Into<Arc<str>>) {
        self.0[kind.index()] = Some(path.into());
    }

    /// Follows [`QueryKind::ALL`] order.
    pub fn iter(&self) -> impl Iterator<Item = (QueryKind, &str)> {
        QueryKind::ALL
            .into_iter()
            .filter_map(|kind| Some((kind, self.get(kind)?)))
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DefineError {
    #[error("language {name}: {message}")]
    Manifest { name: Arc<str>, message: String },
    #[error("language {name}: bad {field} pattern {pattern:?}: {message}")]
    Pattern {
        name: Arc<str>,
        field: &'static str,
        pattern: Arc<str>,
        message: String,
    },
}

impl Kinded for DefineError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    display_name: Option<String>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    interpreters: Vec<String>,
    first_line: Option<String>,
    sniff: Option<ManifestSniff>,
    injection: Option<String>,
    #[serde(default = "default_true")]
    injectable: bool,
    formatter: Option<String>,
    #[serde(default)]
    errors: ErrorFaces,
    #[serde(default)]
    skip: Vec<String>,
    grammar: Option<ManifestGrammar>,
    #[serde(default)]
    queries: BTreeMap<String, String>,
    fontify: Option<ManifestFontify>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFontify {
    #[serde(default)]
    syntactic: bool,
    boundaries: Option<bool>,
    parse_ns_per_byte: Option<f64>,
    tree_bytes_per_byte: Option<f64>,
    comment_nodes: Option<Vec<String>>,
    #[serde(default)]
    string_nodes: Vec<String>,
    #[serde(default)]
    captures: Captures,
    #[serde(default)]
    doc_prefixes: Vec<String>,
    char_quote: Option<char>,
    escape: Option<String>,
    #[serde(default)]
    tree_only: Vec<String>,
}

impl ManifestFontify {
    fn into_fontify(self) -> Result<Fontify, String> {
        let escape = self
            .escape
            .map(|pattern| Regex::new(&pattern).map_err(|e| format!("fontify escape {pattern:?}: {e}")))
            .transpose()?;
        let defaults = Fontify::default();
        let parse_ns_per_byte = self
            .parse_ns_per_byte
            .map(|ns| {
                (ns.is_finite() && ns > 0.0 && ns <= MAX_NS_PER_BYTE)
                    .then_some(ns)
                    .ok_or_else(|| format!("fontify parse_ns_per_byte {ns}: not in (0, {MAX_NS_PER_BYTE}]"))
            })
            .transpose()?;
        let tree_bytes_per_byte = match self.tree_bytes_per_byte {
            None => defaults.tree_bytes_per_byte,
            Some(ratio) if TREE_BYTES_BOUNDS.contains(&ratio) => ratio,
            Some(ratio) => {
                let (least, most) = (TREE_BYTES_BOUNDS.start(), TREE_BYTES_BOUNDS.end());
                return Err(format!(
                    "fontify tree_bytes_per_byte {ratio}: not in [{least}, {most}]"
                ));
            }
        };
        Ok(Fontify {
            syntactic: self.syntactic,
            boundaries: self.boundaries.unwrap_or(defaults.boundaries),
            parse_ns_per_byte,
            tree_bytes_per_byte,
            comment_nodes: self.comment_nodes.map_or(defaults.comment_nodes, shared_strings),
            string_nodes: shared_strings(self.string_nodes),
            faces: RegionFaces::of(&self.captures),
            doc_prefixes: shared_strings(self.doc_prefixes),
            char_quote: self.char_quote,
            escape,
            tree_only: shared_strings(self.tree_only),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestSniff {
    files: Vec<String>,
    head: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestGrammar {
    name: Option<String>,
    symbol: Option<String>,
    link: Option<String>,
    dir: Option<String>,
    path: Option<PathBuf>,
    library: Option<PathBuf>,
}

impl ManifestGrammar {
    fn into_spec(self, language: &str) -> Result<GrammarSpec, String> {
        let mut spec = GrammarSpec::new(self.name.as_deref().unwrap_or(language));
        if let Some(symbol) = self.symbol {
            spec.symbol = symbol.into();
        }
        match self.link.as_deref() {
            None if self.path.is_some() || self.library.is_some() => spec.link = Link::Dynamic,
            None => {}
            Some("static") => spec.link = Link::Static,
            Some("dynamic") => spec.link = Link::Dynamic,
            Some(other) => return Err(format!("unknown grammar link {other} (static or dynamic)")),
        }
        spec.source = match (self.dir, self.path, self.library) {
            (None, None, None) => spec.source,
            (Some(dir), None, None) => GrammarSource::Vendored(dir.into()),
            (None, Some(path), None) => GrammarSource::Dir(path),
            (None, None, Some(library)) => GrammarSource::Library(library),
            _ => return Err("a grammar has one of dir, path and library".to_owned()),
        };
        if spec.link == Link::Static && !matches!(spec.source, GrammarSource::Vendored(_)) {
            return Err("a static grammar comes from its vendored tree".to_owned());
        }
        Ok(spec)
    }
}

pub(crate) fn shared_strings(strings: Vec<String>) -> Vec<Arc<str>> {
    strings.into_iter().map(Arc::from).collect()
}

pub(crate) fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manifest_with_unknown_keys_or_values_is_refused() {
        for manifest in [
            "colour = 1",
            "[queries]\nindents_and_more = \"x\"",
            "[grammar]\nlink = \"sideways\"",
            "[grammar]\ndir = \"a\"\nlibrary = \"/b.so\"",
            "[grammar]\nname = \"c\"\nlink = \"static\"\npath = \"/fork\"",
            "errors = \"sometimes\"",
            "skip = [\"no-line.scm\"]",
            "skip = [\"a.scm:0\"]",
            "[fontify]\nsyntactical = true",
            "[fontify]\nescape = \"(\"",
            "[fontify.captures]\nheredoc = \"string\"",
            // An out-of-range parse estimate would give `Duration::MAX`.
            "[fontify]\nparse_ns_per_byte = inf",
            "[fontify]\nparse_ns_per_byte = nan",
            "[fontify]\nparse_ns_per_byte = 1e300",
            "[fontify]\nparse_ns_per_byte = 0.0",
            "[fontify]\ntree_bytes_per_byte = inf",
            "[fontify]\ntree_bytes_per_byte = 0.5",
            "[fontify]\ntree_bytes_per_byte = 1e9",
            "[grammar]\nmax_bytes = 1000",
        ] {
            let refused = LanguageDef::from_manifest(LanguageId(0), "x", manifest);
            assert!(matches!(refused, Err(DefineError::Manifest { .. })), "{manifest}");
        }
    }
}
