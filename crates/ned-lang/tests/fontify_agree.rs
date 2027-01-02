// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Agreement between the syntax table and the tree for comment and string faces. A language in
//! [`LANGUAGES`] must have `[fontify] syntactic` on exactly when it passes all three comparisons.
//! A tree-only node excuses a mismatch only where the tree paints a comment or string.
//! Scans must work both before the first parse and with the overrides used for correction.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

#[path = "fontify/corpus.rs"]
mod corpus;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{CancelToken, Version};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::parse::{InjectionSetup, construct_around};
use ned_lang::query::QueryFiles;
use ned_lang::syntax::{Overrides, RegionKind, ScanState, Syntax};
use ned_lang::{
    Face, GrammarConfig, Grammars, Highlighter, LanguageDef, Languages, LoadedLanguages, ParseJob, Parsed,
    Queries, run_parse,
};
use ned_text::{Text, TxMap};

const CONSTRUCT_FACES: &[&str] = &[
    "syntax-comment",
    "syntax-comment-delimiter",
    "syntax-doc",
    "syntax-string",
    "syntax-escape",
];

const THEME: &str = "runtime/themes/gruber-material-dark-intense.toml";

const CORPUS_BYTES: usize = 120_000;

const SHOWN: usize = 12;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Look up each face and palette entry in the child first, including colours
/// referenced by an inherited face.
fn theme_layers() -> Vec<toml::Table> {
    let mut path = root().join(THEME);
    let mut layers = Vec::new();
    loop {
        assert!(
            layers.len() <= 8,
            "theme inheritance too deep at {}",
            path.display()
        );
        let source = fs::read_to_string(&path).expect("the theme");
        let theme: toml::Table = toml::from_str(&source).expect("a TOML theme");
        layers.push(theme);
        let parent = layers
            .last()
            .and_then(|theme| theme["theme"].get("inherits")?.as_str());
        let Some(parent) = parent else { return layers };
        path.set_file_name(format!("{parent}.toml"));
    }
}

/// The construct colours use literals and aliases (a colour mixed with itself).
fn palette_colour<'a>(layers: &'a [toml::Table], mut key: &'a str) -> Option<&'a str> {
    for _ in 0..8 {
        if key.starts_with('#') {
            return Some(key);
        }
        let value = layers.iter().find_map(|theme| {
            theme
                .get("derived")
                .and_then(|entries| entries.get(key))
                .or_else(|| theme.get("palette")?.get(key))
        })?;
        if let Some(literal) = value.as_str() {
            return Some(literal);
        }
        let [a, b] = value.get("mix")?.as_array()?.as_slice() else {
            return None;
        };
        assert_eq!(a, b, "{key} must be a palette alias");
        key = a.as_str()?;
    }
    None
}

fn theme_colours(layers: &[toml::Table]) -> HashMap<String, String> {
    let lookup = |name: &str| layers.iter().find_map(|theme| theme.get("faces")?.get(name));
    let colour = |name: &str| -> Option<String> {
        let mut face = lookup(name)?;
        for _ in 0..8 {
            if let Some(fg) = face.get("fg").and_then(|v| v.as_str()) {
                return palette_colour(layers, fg).map(str::to_owned);
            }
            face = lookup(face.get("inherit")?.as_str()?)?;
        }
        None
    };
    CONSTRUCT_FACES
        .iter()
        .map(|&face| {
            (
                face.to_owned(),
                colour(face).unwrap_or_else(|| panic!("theme has no colour for {face}")),
            )
        })
        .collect()
}

#[test]
fn gruber_constructs_use_the_child_palette_even_for_inherited_faces() {
    let layers = theme_layers();
    let colours = theme_colours(&layers);
    for (face, key) in [
        ("syntax-comment", "orange"),
        ("syntax-comment-delimiter", "orange"),
        ("syntax-doc", "green"),
        ("syntax-string", "green"),
        ("syntax-escape", "red"),
    ] {
        assert_eq!(
            colours[face],
            layers[0]["palette"][key].as_str().expect("Gruber colour"),
            "{face}"
        );
    }
}

struct Env {
    languages: Arc<Languages>,
    grammars: Grammars,
    queries: Arc<Queries>,
    colours: HashMap<String, String>,
}

impl Env {
    fn new() -> Self {
        let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
        Self {
            languages: Arc::new(Languages::builtin().expect("built-in languages")),
            grammars: Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner))),
            queries: Arc::new(Queries::new(QueryFiles::embedded())),
            colours: theme_colours(&theme_layers()),
        }
    }

    fn def(&self, name: &str) -> Arc<LanguageDef> {
        self.languages
            .get(self.languages.by_name(name).expect("a built-in language"))
            .expect("defined")
    }

    fn colour(&self, face: Option<Face>) -> Option<&str> {
        self.colours.get(face?.name()).map(String::as_str)
    }
}

struct Disagreement {
    at: usize,
    table: Option<String>,
    tree: Option<String>,
}

/// Disagreements without overrides, with overrides, then after correction.
fn compare(env: &Env, language: &str, source: &str) -> [Vec<Disagreement>; 3] {
    let def = env.def(language);
    for injected in [language, "c", "cpp", "markdown.inline"] {
        if let Some(id) = env.languages.by_name(injected) {
            let other = env.languages.get(id).expect("defined");
            let _ = env.queries.prepare(&other, &env.grammars);
        }
    }
    let set = env
        .queries
        .prepare(&def, &env.grammars)
        .expect("the language prepares");
    let text = Text::from(source);
    let mut job = ParseJob::new(def.id, set.grammar().clone(), text.clone(), Version(1));
    job.injections = Some(InjectionSetup {
        queries: set.clone(),
        resolver: Arc::new(LoadedLanguages {
            languages: Arc::clone(&env.languages),
            grammars: env.grammars.clone(),
            queries: Arc::clone(&env.queries),
        }),
    });
    let parsed = run_parse(job, &CancelToken::never()).expect("parsed").parsed;
    let mut spans = Vec::new();
    Highlighter::new().highlight_viewport(&parsed, &set, &[] as &[TxMap], 0..text.len(), &mut spans);
    let mut tree: Vec<Option<&str>> = vec![None; text.len()];
    for span in &spans {
        let colour = env.colour(Some(span.face));
        tree[span.range.clone()].fill(colour);
    }
    let excused = tree_only(&parsed.tree, &def.fontify.tree_only, text.len());
    let root = parsed.tree.root();
    let with = def
        .syntax
        .syntax
        .overrides
        .map_or_else(Overrides::new, |kind| kind.compute(root, &text));
    let corrected = correction(env, &def, &text, &parsed, &with, &tree, &excused);
    let [without, with] = [Overrides::new(), with].map(|overrides| {
        let syntax = Syntax::fontifying(&text, &def.syntax.syntax, &overrides, None);
        let mut regions = Vec::new();
        syntax.syntactic_regions(0..text.len(), &ScanState::default(), &def.fontify, &mut regions);
        let mut table: Vec<Option<&str>> = vec![None; text.len()];
        for region in regions.iter().filter(|r| r.closed) {
            table[region.range.clone()].fill(env.colour(face_of(&def, region.kind)));
        }
        let bytes = source.as_bytes();
        (0..text.len())
            .filter(|&at| !bytes[at].is_ascii_whitespace())
            .filter(|&at| table[at] != tree[at] && !(excused[at] && tree[at].is_some()))
            .map(|at| Disagreement {
                at,
                table: table[at].map(str::to_owned),
                tree: tree[at].map(str::to_owned),
            })
            .collect()
    });
    [without, with, corrected]
}

/// Scan each line as a separate edit. If the scan and tree disagree on the state
/// at the next line's start, correction would include that line too.
fn correction(
    env: &Env,
    def: &LanguageDef,
    text: &Text,
    parsed: &Parsed,
    overrides: &Overrides,
    tree: &[Option<&str>],
    excused: &[bool],
) -> Vec<Disagreement> {
    let syntax = Syntax::fontifying(text, &def.syntax.syntax, overrides, None);
    let (root, fontify) = (parsed.tree.root(), &def.fontify);
    let source = text.rope().to_string();
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut regions = Vec::new();
    for line in 0..text.line_count() {
        let start = text.line_range(line).start;
        let end = if line + 1 < text.line_count() {
            text.line_range(line + 1).start
        } else {
            text.len()
        };
        let state = construct_around(root, start, fontify)
            .and_then(|node| syntax.opened(node.start_byte()))
            .unwrap_or_default();
        regions.clear();
        let after = syntax.syntactic_regions(start..end, &state, fontify, &mut regions);
        // The tree supplies colours for constructs still open at line end.
        let mut table: Vec<Option<&str>> = vec![None; end - start];
        let mut open = vec![false; end - start];
        for region in &regions {
            let inner = region.range.start.max(start)..region.range.end.min(end);
            if inner.is_empty() {
                continue;
            }
            let slots = inner.start - start..inner.end - start;
            if region.closed {
                table[slots].fill(env.colour(face_of(def, region.kind)));
            } else {
                open[slots].fill(true);
            }
        }
        out.extend(
            (start..end)
                .filter(|&at| !bytes[at].is_ascii_whitespace() && !open[at - start])
                .filter(|&at| table[at - start] != tree[at] && !(excused[at] && tree[at].is_some()))
                .map(|at| Disagreement {
                    at,
                    table: table[at - start].map(str::to_owned),
                    tree: tree[at].map(str::to_owned),
                }),
        );
        let inside = construct_around(root, end, fontify).is_some();
        if end < text.len() && after.in_construct() != inside {
            out.push(Disagreement {
                at: end,
                table: Some(format!("inside a construct: {}", after.in_construct())),
                tree: Some(format!("inside a construct: {inside}")),
            });
        }
    }
    out
}

fn face_of(def: &LanguageDef, kind: RegionKind) -> Option<Face> {
    let faces = &def.fontify.faces;
    match kind {
        RegionKind::Comment => faces.comment,
        RegionKind::DocComment => faces.doc,
        RegionKind::String => faces.string,
        RegionKind::Char => faces.char,
        RegionKind::Escape => faces.escape,
    }
}

fn tree_only(tree: &ned_lang::SyntaxTree, kinds: &[Arc<str>], len: usize) -> Vec<bool> {
    let mut mask = vec![false; len];
    if kinds.is_empty() {
        return mask;
    }
    let mut cursor = tree.root().walk();
    loop {
        let node = cursor.node();
        if kinds.iter().any(|k| **k == *node.kind()) {
            mask[node.byte_range()].fill(true);
        } else if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return mask;
            }
        }
    }
}

fn samples(language: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fontify")
        .join(language_dir(language));
    if dir.try_exists().expect("check fixture directory") {
        let entries = fs::read_dir(&dir).expect("read fixture directory");
        let mut paths: Vec<PathBuf> = entries.map(|e| e.expect("fixture entry").path()).collect();
        paths.sort();
        for path in paths {
            let source = fs::read_to_string(&path).expect("a fixture");
            out.push((path.display().to_string(), source));
        }
    }
    let golden = root().join("tests/vectors/lang/golden");
    if golden.try_exists().expect("check golden directory") {
        let entries = fs::read_dir(&golden).expect("read golden directory");
        let mut paths: Vec<PathBuf> = entries.map(|e| e.expect("fixture entry").path()).collect();
        paths.sort();
        for path in paths {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            let ext = match name.strip_suffix(".json") {
                Some("CMakeLists.txt") => Some("cmake"),
                other => other.and_then(|n| n.strip_prefix("sample.")),
            };
            if ext.is_some_and(|ext| sample_language(ext) == Some(language)) {
                let json: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(&path).expect("a sample")).expect("JSON");
                let text = json["text"].as_str().expect("a text field").to_owned();
                out.push((path.display().to_string(), text));
            }
        }
    }
    if language == "cpp" {
        out.push(("cpp_corpus".into(), corpus::cpp_corpus(CORPUS_BYTES)));
        out.push(("cpp_unity".into(), corpus::cpp_unity(CORPUS_BYTES)));
        out.push(("cpp_tables".into(), corpus::cpp_tables(CORPUS_BYTES)));
    }
    out
}

fn language_dir(language: &str) -> &str {
    match language {
        "markdown.inline" => "markdown",
        other => other,
    }
}

fn sample_language(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "c" => "c",
        "cmake" => "cmake",
        "cpp" => "cpp",
        "glsl" => "glsl",
        "go" => "go",
        "json" => "json",
        "lua" => "lua",
        "md" => "markdown",
        "py" => "python",
        "rs" => "rust",
        "sh" => "bash",
        "toml" => "toml",
        "yaml" => "yaml",
        "zig" => "zig",
        _ => return None,
    })
}

const LANGUAGES: &[&str] = &[
    "c", "cpp", "go", "rust", "python", "lua", "bash", "json", "yaml", "toml", "zig", "glsl", "markdown",
    "cmake",
];

fn place(source: &str, at: usize) -> String {
    let line = source[..at].matches('\n').count() + 1;
    let start = source[..at].rfind('\n').map_or(0, |i| i + 1);
    let end = source[at..].find('\n').map_or(source.len(), |i| at + i);
    format!("{line}:{}: {}", at - start + 1, &source[start..end])
}

#[test]
fn the_syntax_table_agrees_with_the_tree_where_it_fontifies() {
    let env = Env::new();
    let mut failures = String::new();
    let mut report = String::new();
    for &language in LANGUAGES {
        let syntactic = env.def(language).fontify.syntactic;
        let mut total = [0usize; 3];
        let mut shown = Vec::new();
        let samples = samples(language);
        assert!(!samples.is_empty(), "no samples for {language}");
        for (name, source) in samples {
            let found = compare(&env, language, &source);
            for (mode, disagreements) in found.iter().enumerate() {
                total[mode] += disagreements.len();
                for d in disagreements.iter().take(SHOWN.saturating_sub(shown.len())) {
                    let mode = ["without overrides", "with overrides", "correction"][mode];
                    shown.push(format!(
                        "  {name} ({mode}) {}: table {:?}, tree {:?}",
                        place(&source, d.at),
                        d.table,
                        d.tree
                    ));
                }
            }
        }
        let _ = writeln!(
            report,
            "{language:<10} syntactic={syntactic:<5} disagreeing bytes: {} without overrides, {} with, \
             {} in the correction's scans",
            total[0], total[1], total[2]
        );
        let passes = total == [0, 0, 0];
        if syntactic && !passes {
            let _ = writeln!(
                failures,
                "{language} is marked syntactic but disagrees:\n{}",
                shown.join("\n")
            );
        }
        if !syntactic && passes {
            let _ = writeln!(
                failures,
                "{language} passes the gate: mark it `[fontify] syntactic = true`"
            );
        }
    }
    println!("{report}");
    assert!(failures.is_empty(), "{failures}\n{report}");
}
