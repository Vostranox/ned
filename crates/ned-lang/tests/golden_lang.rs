// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare against batch Emacs 32.0.50 (see `tests/vectors/lang/PROVENANCE.toml`).
//! Emacs decodes CRLF as one character, so the LF and CRLF runs share character offsets.
//! `overrides.json` accounts for Emacs bugs, different indentation rules and pinned grammars.
//! Without an override, Emacs errors in edit commands are excluded as bugs in the captured configuration.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use ned_base::{ColumnUnit, Pos};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::indent::{CompiledRules, Engine, IndentSpec, Indenter, Request, TreeRules};
use ned_lang::syntax::lang::LangSyntax;
use ned_lang::syntax::{IndentWidths, Overrides, PpssCache, Syntax};
use ned_lang::thing::{CompiledStructure, Nav, Structure, ThingIndex, Things, TreeView};
use ned_lang::{GrammarConfig, Grammars, Languages};
use ned_text::Text;
use serde_json::{Value, json};

struct Vectors {
    file: String,
    language: &'static str,
    text: Text,
    positions: Vec<Pos>,
    /// Byte offsets of Emacs characters, followed by the text length.
    char_starts: Vec<Pos>,
    newline: &'static str,
    /// Sorted byte offsets of the LF in each CRLF pair.
    inside_breaks: Vec<Pos>,
    json: Value,
}

/// No Emacs offset can match a position between CR and LF.
const INSIDE_A_LINE_BREAK: usize = usize::MAX;

impl Vectors {
    fn values(&self, kind: &str) -> &[Value] {
        self.json[kind].as_array().map_or(&[], Vec::as_slice)
    }

    fn char_of(&self, pos: Pos) -> usize {
        if self.inside_breaks.binary_search(&pos).is_ok() {
            return INSIDE_A_LINE_BREAK;
        }
        self.char_starts.partition_point(|&start| start < pos)
    }

    fn kept_breaks(&self, text: &str) -> Result<(), Value> {
        if self.newline == "\n" || text.matches('\n').count() == text.matches("\r\n").count() {
            Ok(())
        } else {
            Err(json!(format!("line breaks changed: {text:?}")))
        }
    }

    fn source(&self) -> String {
        self.text.slice(0..self.text.len()).to_string()
    }

    /// The probe records one `comment_line` entry per line counted by Emacs `count-lines`.
    fn line_count(&self) -> u32 {
        u32::try_from(self.values("comment_line").len()).expect("few lines")
    }
}

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/vectors/lang")
}

fn language_of(file: &str) -> &'static str {
    let name = file.strip_suffix(".json").unwrap_or(file);
    match name.rsplit('.').next().unwrap_or_default() {
        "c" => "c",
        "cpp" => "cpp",
        "glsl" => "glsl",
        "rs" => "rust",
        "go" => "go",
        "zig" => "zig",
        "py" => "python",
        "lua" => "lua",
        "sh" => "bash",
        "json" => "json",
        "yaml" => "yaml",
        "toml" => "toml",
        "md" => "markdown",
        "hlsl" => "hlsl",
        "slang" => "slang",
        "shader" => "shaderlab",
        "txt" if name == "CMakeLists.txt" => "cmake",
        other => panic!("no language for the probe file {file} ({other})"),
    }
}

static CORPUS: LazyLock<Vec<Vectors>> = LazyLock::new(|| {
    let dir = vectors_dir().join("golden");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("cannot list {}: {e}", dir.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    files.iter().map(load).collect()
});

fn load(path: &PathBuf) -> Vectors {
    let source = fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let json: Value = serde_json::from_str(&source).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let file = path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("a file name")
        .to_owned();
    let content = json["text"].as_str().expect("the text").to_owned();
    let mut char_starts: Vec<Pos> = content.char_indices().map(|(i, _)| i).collect();
    char_starts.push(content.len());
    let positions = json["positions"]
        .as_array()
        .expect("positions")
        .iter()
        .map(|p| char_starts[usize::try_from(p.as_u64().expect("a position")).expect("small")])
        .collect();
    Vectors {
        language: language_of(&file),
        file,
        text: Text::from(content.as_str()),
        positions,
        char_starts,
        newline: "\n",
        inside_breaks: Vec::new(),
        json,
    }
}

static CORPUS_CRLF: LazyLock<Vec<Vectors>> = LazyLock::new(|| CORPUS.iter().map(with_crlf).collect());

fn with_crlf(vectors: &Vectors) -> Vectors {
    let source = vectors.source();
    let mut char_starts = Vec::with_capacity(vectors.char_starts.len());
    let mut inside_breaks = Vec::new();
    let mut added = 0;
    for (at, c) in source.char_indices() {
        char_starts.push(at + added);
        if c == '\n' {
            added += 1;
            inside_breaks.push(at + added);
        }
    }
    char_starts.push(source.len() + added);
    let positions = vectors
        .positions
        .iter()
        .map(|&pos| char_starts[vectors.char_of(pos)])
        .collect();
    Vectors {
        file: vectors.file.clone(),
        language: vectors.language,
        text: Text::from(source.replace('\n', "\r\n").as_str()),
        positions,
        char_starts,
        newline: "\r\n",
        inside_breaks,
        json: vectors.json.clone(),
    }
}

#[derive(Clone, Copy)]
struct Lang {
    name: &'static str,
    syntax: &'static LangSyntax,
    structure: &'static Structure,
    indent: Option<&'static IndentSpec>,
}

impl Lang {
    fn of(name: &'static str) -> Self {
        Self {
            name,
            syntax: ned_lang::syntax::lang::builtin(name)
                .unwrap_or_else(|| panic!("no syntax data for {name}")),
            structure: ned_lang::thing::lang::builtin(name)
                .unwrap_or_else(|| panic!("no structure for {name}")),
            indent: ned_lang::indent::lang::builtin(name),
        }
    }

    fn tab_width(self) -> u32 {
        self.indent.map_or(4, |spec| spec.tab_width)
    }

    fn widths(self) -> IndentWidths {
        self.indent
            .map_or_else(|| IndentSpec::plain().widths(), IndentSpec::widths)
    }

    fn has_overrides(self) -> bool {
        self.syntax.syntax.overrides.is_some()
    }

    fn has_tree_structure(self) -> bool {
        self.structure.things != Things::default() || self.structure.defun.is_some()
    }

    fn engine(self) -> Option<&'static Engine> {
        self.indent
            .map(|spec| &spec.engine)
            .filter(|engine| !matches!(engine, Engine::None))
    }

    /// Python uses syntax overrides from the tree even though it has no compiled rules.
    fn tree_indentation(self) -> bool {
        matches!(self.engine(), Some(Engine::Rules(_) | Engine::Python))
    }
}

static GRAMMARS: LazyLock<Grammars> = LazyLock::new(|| {
    let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
    Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner)))
});

static LANGUAGES: LazyLock<Languages> =
    LazyLock::new(|| Languages::builtin().expect("the built-in manifests"));

fn grammar(name: &str) -> ::tree_sitter::Language {
    let id = LANGUAGES
        .by_name(name)
        .unwrap_or_else(|| panic!("no built-in language {name}"));
    let def = LANGUAGES.get(id).expect("a registered language");
    let spec = def
        .grammar
        .as_ref()
        .unwrap_or_else(|| panic!("the {name} manifest names no grammar"));
    let grammar = GRAMMARS
        .load(spec)
        .unwrap_or_else(|e| panic!("the {name} grammar: {e}"));
    grammar.language().clone()
}

struct Compiled {
    language: ::tree_sitter::Language,
    things: CompiledStructure,
    rules: Option<CompiledRules>,
}

impl Compiled {
    fn new(lang: Lang, language: ::tree_sitter::Language) -> Self {
        let things = lang
            .structure
            .compile(&language)
            .unwrap_or_else(|e| panic!("{}'s things: {e}", lang.name));
        let rules = match lang.indent.map(|spec| &spec.engine) {
            Some(Engine::Rules(set)) => Some(
                set.compile(&language)
                    .unwrap_or_else(|e| panic!("{}'s rules: {e}", lang.name)),
            ),
            _ => None,
        };
        Self {
            language,
            things,
            rules,
        }
    }

    fn parse(&self, text: &Text) -> ::tree_sitter::Tree {
        let mut parser = ::tree_sitter::Parser::new();
        parser.set_language(&self.language).expect("a compatible grammar");
        let source = text.slice(0..text.len()).to_string();
        parser.parse(&source, None).expect("a parse without a timeout")
    }
}

struct Doc {
    text: Text,
    tree: Option<::tree_sitter::Tree>,
    overrides: Overrides,
    cache: PpssCache,
}

impl Doc {
    fn new(lang: Lang, compiled: Option<&Compiled>, source: &str) -> Self {
        let text = Text::from(source);
        let tree = compiled.map(|c| c.parse(&text));
        let overrides = match (&tree, lang.syntax.syntax.overrides) {
            (Some(tree), Some(kind)) => kind.compute(tree.root_node(), &text),
            _ => Overrides::new(),
        };
        Self {
            text,
            tree,
            overrides,
            cache: PpssCache::new(),
        }
    }

    fn syntax(&self, lang: Lang) -> Syntax<'_> {
        Syntax::new(&self.text, &lang.syntax.syntax, &self.overrides, &self.cache)
    }

    fn rules<'d>(&'d self, compiled: Option<&'d Compiled>) -> Option<TreeRules<'d>> {
        let compiled = compiled?;
        Some(TreeRules {
            root: self.tree.as_ref()?.root_node(),
            rules: compiled.rules.as_ref()?,
        })
    }
}

struct Override {
    /// `None` skips this vector.
    value: Option<Value>,
}

/// The vector an override replaces: `(file, kind, index, CRLF run only)`.
type OverrideKey = (String, String, usize, bool);

/// CRLF-specific overrides take precedence over entries for both runs.
static OVERRIDES: LazyLock<HashMap<OverrideKey, Override>> = LazyLock::new(|| {
    let path = vectors_dir().join("overrides.json");
    let source = fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let entries: Vec<Value> =
        serde_json::from_str(&source).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    entries
        .into_iter()
        .map(|entry| {
            let field = |name: &str| {
                entry[name]
                    .as_str()
                    .unwrap_or_else(|| panic!("{name} in {entry}"))
                    .to_owned()
            };
            assert!(entry["reason"].is_string(), "an override needs a reason: {entry}");
            let index = usize::try_from(entry["index"].as_u64().expect("an index")).expect("small");
            let value = match entry.get("ned") {
                Some(value) => Some(value.clone()),
                None => {
                    assert!(
                        entry["skip"].as_bool() == Some(true),
                        "an override has `ned` or `skip`: {entry}"
                    );
                    None
                }
            };
            let crlf_only = match entry.get("breaks") {
                None => false,
                Some(breaks) => {
                    assert!(breaks == "crlf", "`breaks` is \"crlf\": {entry}");
                    true
                }
            };
            (
                (field("file"), field("kind"), index, crlf_only),
                Override { value },
            )
        })
        .collect()
});

/// Pending vectors fail only below `PENDING_FLOORS`, counted per kind across languages.
const PENDING: &[(&str, &[&str], &str)] = &[];

const PENDING_FLOORS: &[(&str, usize)] = &[];

fn pending(language: &str, kind: &str) -> Option<&'static str> {
    PENDING
        .iter()
        .find(|(l, kinds, _)| *l == language && kinds.contains(&kind))
        .map(|(_, _, why)| *why)
}

#[derive(Default)]
struct Tally {
    total: usize,
    matched: usize,
    emacs_errors: usize,
    skipped: usize,
    mismatches: Vec<String>,
    /// ned's answers where Emacs signalled an error, for writing overrides.
    error_answers: Vec<String>,
}

#[derive(Default)]
struct Score {
    /// Keyed by vector kind and whether it is pending.
    kinds: BTreeMap<(&'static str, bool), Tally>,
}

impl Score {
    fn check(&mut self, vectors: &Vectors, kind: &'static str, index: usize, ours: Value, edit: bool) {
        let golden = vectors.values(kind)[index].clone();
        self.compare(vectors, kind, index, &golden, ours, edit);
    }

    fn check_edit(&mut self, vectors: &Vectors, kind: &'static str, index: usize, text: &str, ours: Value) {
        let ours = vectors.kept_breaks(text).map_or_else(|note| note, |()| ours);
        self.check(vectors, kind, index, ours, true);
    }

    fn check_line(&mut self, vectors: &Vectors, kind: &'static str, index: usize, golden: &str, ours: &str) {
        self.compare(vectors, kind, index, &json!(golden), json!(ours), true);
    }

    fn compare(
        &mut self,
        vectors: &Vectors,
        kind: &'static str,
        index: usize,
        golden: &Value,
        ours: Value,
        edit: bool,
    ) {
        let tally = self
            .kinds
            .entry((kind, pending(vectors.language, kind).is_some()))
            .or_default();
        let key = |crlf_only| (vectors.file.clone(), kind.to_owned(), index, crlf_only);
        let crlf_override = (vectors.newline != "\n")
            .then(|| OVERRIDES.get(&key(true)))
            .flatten();
        let expected = match crlf_override.or_else(|| OVERRIDES.get(&key(false))) {
            Some(Override { value: Some(value) }) => value.clone(),
            Some(Override { value: None }) => {
                tally.skipped += 1;
                return;
            }
            None => {
                if edit && is_error(golden) {
                    tally.emacs_errors += 1;
                    tally.error_answers.push(format!(
                        "{} {kind}[{index}]: emacs {golden} ned {ours}",
                        vectors.file
                    ));
                    return;
                }
                golden.clone()
            }
        };
        tally.total += 1;
        if normalize(&expected) == normalize(&ours) {
            tally.matched += 1;
        } else {
            tally.mismatches.push(format!(
                "{} {kind}[{index}]: emacs {expected} ned {ours}",
                vectors.file
            ));
        }
    }

    /// `NED_LANG_MISMATCHES` saves all mismatches followed by ned's answers where Emacs errored.
    fn report(&self, suite: &str) -> usize {
        let mut report = String::new();
        let mut failed = 0;
        for ((kind, pending), tally) in &self.kinds {
            let note = if *pending { "  (pending)" } else { "" };
            writeln!(
                report,
                "{suite}: {kind:24} {:6}/{:6}  skipped {:4}  emacs errors {:3}{note}",
                tally.matched, tally.total, tally.skipped, tally.emacs_errors
            )
            .expect("a string");
            if !pending {
                failed += tally.total - tally.matched;
            }
        }
        println!("{report}");
        if let Some(path) = std::env::var_os("NED_LANG_MISMATCHES") {
            let all: String = self
                .kinds
                .values()
                .flat_map(|t| &t.mismatches)
                .chain(self.kinds.values().flat_map(|t| &t.error_answers))
                .map(|m| format!("{m}\n"))
                .collect();
            write_report(&std::path::PathBuf::from(path), suite, all);
        }
        failed
    }

    fn finish(self, suite: &str) {
        let failed = self.report(suite);
        let mismatches: String = self
            .kinds
            .iter()
            .filter(|((_, pending), _)| !pending)
            .flat_map(|(_, t)| &t.mismatches)
            .take(60)
            .map(|m| format!("  {m}\n"))
            .collect();
        assert!(failed == 0, "{failed} vectors differ:\n{mismatches}");
        for ((kind, _), tally) in self.kinds.iter().filter(|((_, pending), _)| *pending) {
            let floor = PENDING_FLOORS
                .iter()
                .find(|(k, _)| k == kind)
                .map(|&(_, floor)| floor)
                .unwrap_or_else(|| panic!("no floor for the pending vectors of {kind}"));
            assert!(
                tally.matched >= floor,
                "{suite}: {} pending {kind} vectors match, fewer than the {floor} of the floor",
                tally.matched
            );
        }
    }
}

fn is_error(value: &Value) -> bool {
    value.as_str().is_some_and(|s| s.starts_with("ERR"))
}

/// Compare only whether an error occurred. Emacs and ned use different messages.
fn normalize(value: &Value) -> Value {
    if is_error(value) {
        json!("ERR")
    } else {
        value.clone()
    }
}

/// Edits must be sorted and disjoint.
fn apply(source: &str, edits: &[(std::ops::Range<Pos>, String)]) -> String {
    let mut out = source.to_owned();
    for (range, text) in edits.iter().rev() {
        out.replace_range(range.clone(), text);
    }
    out
}

fn line_text(source: &str, line: u32) -> String {
    let line = source.split('\n').nth(line as usize).unwrap_or_default();
    line.strip_suffix('\r').unwrap_or(line).to_owned()
}

fn line_start(source: &str, line: u32) -> usize {
    source
        .split_inclusive('\n')
        .take(line as usize)
        .map(str::len)
        .sum()
}

fn line_end(source: &str, line: u32) -> usize {
    line_start(source, line) + line_text(source, line).len()
}

fn indentation(source: &str, line: u32) -> String {
    line_text(source, line)
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn with_indentation(source: &str, line: u32, whitespace: &str) -> String {
    let start = line_start(source, line);
    apply(
        source,
        &[(
            start..start + indentation(source, line).len(),
            whitespace.to_owned(),
        )],
    )
}

fn column(prefix: &str, tab: u32) -> u32 {
    Text::from(prefix)
        .to_line_col(prefix.len(), ColumnUnit::Display { tab })
        .1
}

fn position<E>(vectors: &Vectors, result: Result<Pos, E>) -> Value {
    match result {
        Ok(pos) => json!(vectors.char_of(pos)),
        Err(_) => json!("ERR"),
    }
}

/// Languages with tree overrides run these tests in `tree_sitter`.
mod syntax {
    use ned_lang::syntax::join::Join;
    use ned_lang::syntax::newcomment::CommentSpec;

    use super::*;

    #[test]
    fn words_and_syntax_sexps() {
        words_and_sexps_of(&CORPUS).finish("syntax");
        words_and_sexps_of(&CORPUS_CRLF).finish("crlf syntax");
    }

    #[test]
    fn comment_line_and_joins() {
        comments_and_joins_of(&CORPUS).finish("comments");
        comments_and_joins_of(&CORPUS_CRLF).finish("crlf comments");
    }

    fn words_and_sexps_of(corpus: &[Vectors]) -> Score {
        let mut score = Score::default();
        for vectors in corpus.iter().filter(|v| !Lang::of(v.language).has_overrides()) {
            let lang = Lang::of(vectors.language);
            motions(
                &mut score,
                vectors,
                &Doc::new(lang, None, &vectors.source()),
                lang,
            );
        }
        score
    }

    fn comments_and_joins_of(corpus: &[Vectors]) -> Score {
        let mut score = Score::default();
        for vectors in corpus.iter().filter(|v| !Lang::of(v.language).has_overrides()) {
            line_edits(&mut score, vectors, Lang::of(vectors.language), None);
        }
        score
    }

    pub(super) fn motions(score: &mut Score, vectors: &Vectors, doc: &Doc, lang: Lang) {
        let syntax = doc.syntax(lang);
        for (i, &pos) in vectors.positions.iter().enumerate() {
            score.check(
                vectors,
                "word_fwd",
                i,
                json!(vectors.char_of(syntax.forward_word(pos, 1))),
                false,
            );
            score.check(
                vectors,
                "word_bwd",
                i,
                json!(vectors.char_of(syntax.forward_word(pos, -1))),
                false,
            );
            score.check(
                vectors,
                "sexp_syn_fwd",
                i,
                position(vectors, syntax.forward_sexp(pos, 1)),
                false,
            );
            score.check(
                vectors,
                "sexp_syn_bwd",
                i,
                position(vectors, syntax.forward_sexp(pos, -1)),
                false,
            );
        }
    }

    pub(super) fn line_edits(score: &mut Score, vectors: &Vectors, lang: Lang, compiled: Option<&Compiled>) {
        let tab = lang.tab_width();
        let source = vectors.source();
        let doc = Doc::new(lang, compiled, &source);
        let syntax = doc.syntax(lang);
        let lines = vectors.line_count();
        for line in 0..lines {
            let index = line as usize;
            if let Some(spec) = &lang.syntax.comment {
                let once = comment(spec, &syntax, &source, line, line, tab);
                let target = (line + 1).min(once.split('\n').count() as u32 - 1);
                let target_text = line_text(&once, target);
                let indent: String = target_text
                    .chars()
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .collect();
                let ours = json!([line_text(&once, line), target, column(&indent, tab)]);
                score.check_edit(vectors, "comment_line", index, &once, ours);
                let again = Doc::new(lang, compiled, &once);
                let twice = comment(spec, &again.syntax(lang), &once, line, line, tab);
                let round_trip = if twice == source {
                    json!(true)
                } else {
                    json!(line_text(&twice, line))
                };
                score.check(vectors, "comment_line_roundtrip", index, round_trip, true);
                if line + 2 < lines {
                    let three = comment(spec, &syntax, &source, line, line + 2, tab);
                    let ours = json!([
                        line_text(&three, line),
                        line_text(&three, line + 1),
                        line_text(&three, line + 2)
                    ]);
                    score.check_edit(vectors, "comment_region3", index, &three, ours);
                }
            }
            if let Some(join) = syntax.join_line(line) {
                let (out, ours) = joined(&source, &join, tab);
                score.check_edit(vectors, "join_prev", index, &out, ours);
            }
            if line + 1 < lines
                && let Some(join) = syntax.join_line(line + 1)
            {
                let (out, ours) = joined(&source, &join, tab);
                score.check_edit(vectors, "join_next", index, &out, ours);
            }
        }
    }

    fn comment(
        spec: &CommentSpec,
        syntax: &Syntax<'_>,
        source: &str,
        first: u32,
        last: u32,
        tab: u32,
    ) -> String {
        let plan = spec.comment_lines(syntax, first, last, tab);
        apply(
            source,
            &plan
                .edits
                .iter()
                .map(|e| (e.range.clone(), e.text.clone()))
                .collect::<Vec<_>>(),
        )
    }

    fn joined(source: &str, join: &Join, tab: u32) -> (String, Value) {
        let out = apply(source, &[(join.edit.range.clone(), join.edit.text.clone())]);
        let line_start = out[..join.point].rfind('\n').map_or(0, |i| i + 1);
        let line_end = out[join.point..].find('\n').map_or(out.len(), |i| join.point + i);
        let line = &out[line_start..line_end];
        let ours = json!([
            line.strip_suffix('\r').unwrap_or(line),
            column(&out[line_start..join.point], tab)
        ]);
        (out, ours)
    }
}

mod paragraph {
    use super::*;

    #[test]
    fn forward_backward_and_mark() {
        paragraphs_of(&CORPUS).finish("paragraph");
        paragraphs_of(&CORPUS_CRLF).finish("crlf paragraph");
    }

    fn paragraphs_of(corpus: &[Vectors]) -> Score {
        let mut score = Score::default();
        for vectors in corpus {
            let paragraphs = &Lang::of(vectors.language).syntax.paragraphs;
            for (i, &pos) in vectors.positions.iter().enumerate() {
                let forward = paragraphs.forward(&vectors.text, pos, 1);
                score.check(vectors, "para_fwd", i, json!(vectors.char_of(forward)), false);
                let backward = paragraphs.forward(&vectors.text, pos, -1);
                score.check(vectors, "para_bwd", i, json!(vectors.char_of(backward)), false);
                let (point, mark) = paragraphs.mark(&vectors.text, pos);
                score.check(
                    vectors,
                    "mark_para",
                    i,
                    json!([vectors.char_of(point), vectors.char_of(mark)]),
                    false,
                );
            }
        }
        score
    }
}

mod motion {
    use super::*;

    #[test]
    fn sexps_lists_and_defuns() {
        structure_of(&CORPUS).finish("motion");
        structure_of(&CORPUS_CRLF).finish("crlf motion");
    }

    fn structure_of(corpus: &[Vectors]) -> Score {
        let mut score = Score::default();
        for vectors in corpus {
            let lang = Lang::of(vectors.language);
            if !lang.has_tree_structure() && !lang.has_overrides() {
                structure(&mut score, vectors, lang, None);
            }
        }
        score
    }

    pub(super) fn structure(score: &mut Score, vectors: &Vectors, lang: Lang, compiled: Option<&Compiled>) {
        let doc = Doc::new(lang, compiled, &vectors.source());
        let syntax = doc.syntax(lang);
        let tree = compiled.zip(doc.tree.as_ref());
        let index = tree.map(|(c, tree)| ThingIndex::build(tree.root_node(), &c.things, &doc.text));
        let view = tree.map(|(c, tree)| TreeView {
            root: tree.root_node(),
            things: &c.things,
            index: index.as_ref(),
        });
        let nav = Nav::new(&syntax, lang.structure, lang.widths(), view);
        if compiled.is_some() && lang.structure.defun.is_some() {
            for n in [i64::MIN, i64::MAX] {
                assert!(nav.ts_beginning_of_defun(0, n).0 <= doc.text.len());
                assert!(nav.ts_end_of_defun(0, n) <= doc.text.len());
            }
        }
        for (i, &pos) in vectors.positions.iter().enumerate() {
            score.check(
                vectors,
                "sexp_mode_fwd",
                i,
                position(vectors, nav.forward_sexp(pos, 1)),
                false,
            );
            score.check(
                vectors,
                "sexp_mode_bwd",
                i,
                position(vectors, nav.forward_sexp(pos, -1)),
                false,
            );
            score.check(
                vectors,
                "up_list",
                i,
                position(vectors, nav.backward_up_list(pos)),
                false,
            );
            score.check(
                vectors,
                "down_list",
                i,
                json!(vectors.char_of(nav.down_list_or_out(pos))),
                false,
            );
            score.check(
                vectors,
                "bod",
                i,
                json!(vectors.char_of(nav.beginning_of_defun(pos, 1))),
                false,
            );
            score.check(
                vectors,
                "eod",
                i,
                position(vectors, nav.end_of_defun(pos, 1)),
                false,
            );
        }
    }
}

mod indent {
    use super::*;

    #[test]
    fn relative_and_brace_engines() {
        lines_of(&CORPUS).finish("indent");
        lines_of(&CORPUS_CRLF).finish("crlf indent");
    }

    fn lines_of(corpus: &[Vectors]) -> Score {
        let mut score = Score::default();
        for vectors in corpus {
            let lang = Lang::of(vectors.language);
            if !lang.tree_indentation() {
                lines(&mut score, vectors, lang, None);
            }
        }
        score
    }

    pub(super) fn reindent(
        lang: Lang,
        compiled: Option<&Compiled>,
        source: &str,
        line: u32,
        request: Request,
    ) -> String {
        let spec = lang.indent.expect("an indentation engine");
        let doc = Doc::new(lang, compiled, source);
        let syntax = doc.syntax(lang);
        match Indenter::new(spec, &syntax, doc.rules(compiled)).column(line, request) {
            Some(column) => {
                let current = indentation(source, line);
                let new = ned_lang::indent::indent_line_to(&current, column, spec.tab_width, spec.use_tabs);
                with_indentation(source, line, &new)
            }
            None => source.to_owned(),
        }
    }

    fn new_line(source: &str, line: u32, tab: u32) -> Value {
        let whitespace = indentation(source, line);
        json!([whitespace, column(&whitespace, tab)])
    }

    pub(super) fn lines(score: &mut Score, vectors: &Vectors, lang: Lang, compiled: Option<&Compiled>) {
        let tab = lang.tab_width();
        let source = vectors.source();
        let tab_key = Request::Tab { repeated: false };
        for line in 0..vectors.line_count() {
            let index = line as usize;
            for (kind, whitespace) in [("tab_from0", ""), ("tab_from13", "             ")] {
                let from = with_indentation(&source, line, whitespace);
                let ours = reindent(lang, compiled, &from, line, tab_key);
                score.check(vectors, kind, index, json!(indentation(&ours, line)), true);
            }
            let once = reindent(lang, compiled, &source, line, tab_key);
            let twice = reindent(lang, compiled, &once, line, Request::Tab { repeated: true });
            score.check(
                vectors,
                "tab_twice",
                index,
                json!([indentation(&once, line), indentation(&twice, line)]),
                true,
            );
            let end = line_end(&source, line);
            let below = apply(&source, &[(end..end, vectors.newline.to_owned())]);
            let below = reindent(lang, compiled, &below, line + 1, Request::Line);
            score.check(
                vectors,
                "open_below",
                index,
                new_line(&below, line + 1, tab),
                true,
            );
            let start = line_start(&source, line);
            let above = apply(&source, &[(start..start, vectors.newline.to_owned())]);
            let above = reindent(lang, compiled, &above, line, Request::Line);
            score.check(vectors, "open_above", index, new_line(&above, line, tab), true);
            let (after_ret, ours) = ret(vectors, lang, compiled, &source, line);
            score.check_edit(vectors, "ret_eol", index, &after_ret, ours);
            // Ignore the indent function's return value, which ned does not have.
            let golden_return = vectors.values("indent_line")[index][1].clone();
            let indented = reindent(lang, compiled, &source, line, Request::Line);
            score.check(
                vectors,
                "indent_line",
                index,
                json!([indentation(&indented, line), golden_return]),
                true,
            );
        }
        for (kind, from) in [
            ("indent_region_orig", source.clone()),
            ("indent_region_stripped", stripped(&source)),
        ] {
            let ours = region(lang, compiled, &from);
            let golden = vectors.json[kind].as_str().expect("a whole text").to_owned();
            let ours = match vectors.kept_breaks(&ours) {
                Ok(()) => ours.replace("\r\n", "\n"),
                Err(note) => note.to_string(),
            };
            let ours_lines: Vec<&str> = ours.split('\n').collect();
            assert_eq!(
                ours_lines.len(),
                golden.split('\n').count(),
                "{} {kind} line count",
                vectors.file
            );
            for (index, golden_line) in golden.split('\n').enumerate() {
                score.check_line(
                    vectors,
                    kind,
                    index,
                    golden_line,
                    ours_lines.get(index).copied().unwrap_or("<none>"),
                );
            }
        }
    }

    fn ret(
        vectors: &Vectors,
        lang: Lang,
        compiled: Option<&Compiled>,
        source: &str,
        line: u32,
    ) -> (String, Value) {
        let spec = lang.indent.expect("an indentation engine");
        let end = line_end(source, line);
        let mut text = apply(source, &[(end..end, vectors.newline.to_owned())]);
        if spec.electric.reindents_old_line() {
            text = reindent(lang, compiled, &text, line, Request::Line);
        }
        let old = line_text(&text, line);
        let kept = old.trim_end_matches([' ', '\t']).len();
        let start = line_start(&text, line);
        text = apply(&text, &[(start + kept..start + old.len(), String::new())]);
        if spec.electric.indents_new_line() {
            text = reindent(lang, compiled, &text, line + 1, Request::Line);
        }
        let new = line_text(&text, line + 1);
        let ours = json!([line_text(&text, line), new, column(&new, spec.tab_width)]);
        (text, ours)
    }

    fn stripped(source: &str) -> String {
        source
            .split('\n')
            .map(|line| line.trim_start_matches([' ', '\t']))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn region(lang: Lang, compiled: Option<&Compiled>, source: &str) -> String {
        let spec = lang.indent.expect("an indentation engine");
        let doc = Doc::new(lang, compiled, source);
        let syntax = doc.syntax(lang);
        let last = doc.text.line_count().saturating_sub(1);
        let changes = Indenter::new(spec, &syntax, doc.rules(compiled)).region(0, last);
        let mut out = source.to_owned();
        for (line, whitespace) in changes.iter().rev() {
            out = with_indentation(&out, *line, whitespace);
        }
        out
    }
}

mod tree_sitter {
    use super::*;

    fn files(corpus: &[Vectors], aspect: fn(Lang) -> bool) -> Vec<(&Vectors, Lang, Compiled)> {
        corpus
            .iter()
            .map(|vectors| (vectors, Lang::of(vectors.language)))
            .filter(|&(_, lang)| aspect(lang))
            .map(|(vectors, lang)| (vectors, lang, Compiled::new(lang, grammar(lang.name))))
            .collect()
    }

    #[test]
    fn words_sexps_comments_and_joins() {
        syntax_of(&CORPUS).finish("tree_sitter syntax");
        syntax_of(&CORPUS_CRLF).finish("tree_sitter crlf syntax");
    }

    #[test]
    fn mode_sexps_lists_and_defuns() {
        structure_of(&CORPUS).finish("tree_sitter motion");
        structure_of(&CORPUS_CRLF).finish("tree_sitter crlf motion");
    }

    #[test]
    fn literal_continuations_keep_their_whitespace() {
        use ned_lang::indent::in_literal;

        for (name, source, literal) in [
            ("cpp", "auto x = R\"(one\n  two)\";\n", true),
            ("rust", "fn f() { let x = r#\"one\n  two\"#; }\n", true),
            ("go", "var x = \x60one\n  two\x60\n", true),
            ("toml", "x = \"\"\"one\n  two\"\"\"\n", true),
            ("bash", "cat <<EOF\n  two\nEOF\n", true),
            ("c", "char *x = \"one\"\n  \"two\";\n", false),
            ("zig", "const x = \\\\one\n  \\\\two\n;\n", false),
            ("rust", "fn f() { let x = \"one\";\n  foo(); }\n", false),
        ] {
            let lang = Lang::of(name);
            let compiled = Compiled::new(lang, grammar(name));
            let doc = Doc::new(lang, Some(&compiled), source);
            let root = doc.tree.as_ref().expect("fresh tree").root_node();
            let at = doc.text.line_range(1).start;
            assert_eq!(in_literal(&doc.syntax(lang), Some(root), at), literal, "{name}");
        }
    }

    #[test]
    fn rules_and_python_indentation() {
        indentation_of(&CORPUS).finish("tree_sitter indent");
        indentation_of(&CORPUS_CRLF).finish("tree_sitter crlf indent");
    }

    fn syntax_of(corpus: &[Vectors]) -> Score {
        let mut score = Score::default();
        for (vectors, lang, compiled) in files(corpus, Lang::has_overrides) {
            let doc = Doc::new(lang, Some(&compiled), &vectors.source());
            super::syntax::motions(&mut score, vectors, &doc, lang);
            super::syntax::line_edits(&mut score, vectors, lang, Some(&compiled));
        }
        score
    }

    fn structure_of(corpus: &[Vectors]) -> Score {
        let mut score = Score::default();
        for (vectors, lang, compiled) in files(corpus, |l| l.has_tree_structure() || l.has_overrides()) {
            super::motion::structure(&mut score, vectors, lang, Some(&compiled));
        }
        score
    }

    fn indentation_of(corpus: &[Vectors]) -> Score {
        let mut score = Score::default();
        for (vectors, lang, compiled) in files(corpus, Lang::tree_indentation) {
            super::indent::lines(&mut score, vectors, lang, Some(&compiled));
        }
        score
    }

    /// Batch Emacs 32.0.50, c-ts-mode, BSD style, offset 4.
    #[test]
    fn misindented_c_follows_c_ts_mode() {
        let source =
            "int f(void)\n{\n  int a = 1;\n  return a;\n}\n\nstruct s\n{\n  int x;\n      int y;\n};\n";
        let lang = Lang::of("c");
        let compiled = Compiled::new(lang, grammar("c"));
        let tab = |line: u32| {
            let from = with_indentation(source, line, "");
            let ours = super::indent::reindent(
                lang,
                Some(&compiled),
                &from,
                line,
                Request::Tab { repeated: false },
            );
            column(&indentation(&ours, line), 4)
        };
        let open_below = |line: u32| {
            let end = line_end(source, line);
            let below = apply(source, &[(end..end, "\n".to_owned())]);
            let ours = super::indent::reindent(lang, Some(&compiled), &below, line + 1, Request::Line);
            column(&indentation(&ours, line + 1), 4)
        };
        assert_eq!(tab(3), 2, "TAB aligns with the statement above");
        assert_eq!(open_below(2), 4, "a new line goes one step into the block");
        assert_eq!(tab(8), 4, "the first member of a struct");
        assert_eq!(open_below(8), 4, "a new line among members");
        assert_eq!(open_below(9), 4, "a new line after a misindented member");
        // C struct members also indent one step from the brace. Emacs aligns this one with the one above (2).
        assert_eq!(tab(9), 4, "a misindented member");
    }
}

#[derive(Default)]
struct Reports(std::collections::BTreeMap<String, String>);

impl Reports {
    fn add(&mut self, suite: &str, report: String) -> String {
        self.0.insert(suite.to_owned(), report);
        self.0.values().map(String::as_str).collect()
    }
}

fn write_report(path: &std::path::Path, suite: &str, report: String) {
    use std::sync::{LazyLock, Mutex};
    static RESULTS: LazyLock<Mutex<Reports>> = LazyLock::new(Default::default);
    let mut results = RESULTS.lock().expect("the reports");
    fs::write(path, results.add(suite, report)).expect("the mismatch file is writable");
}
