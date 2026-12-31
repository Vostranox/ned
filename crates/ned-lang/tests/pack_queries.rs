// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask packs` needs the network to fetch pinned grammars into `NED_PACKS_DIR`.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{CancelToken, LanguageId, Version};
use ned_lang::grammar::dynamic::{LocalRunner, Toolchain};
use ned_lang::grammar::install::{self, GrammarDir, Mode};
use ned_lang::parse::construct_around;
use ned_lang::query::{QueryFiles, QueryKind};
use ned_lang::{
    Face, GrammarConfig, Grammars, HighlightSpan, Highlighter, Pack, ParseJob, Parsed, Queries, QuerySet,
    run_parse,
};
use ned_text::{Text, TxMap};
use tree_sitter::QueryCursor;

/// Predicate helpers and captures for spelling, concealment and injections need no face.
/// In Make, another capture paints the node matched by `@clean`.
const FACELESS: &[&str] = &[
    "spell", "nospell", "none", "embedded", "conceal", "hint", "info", "clean",
];

/// Repeated parses give glibc's heap checks (`MALLOC_CHECK_` in `cargo xtask packs`)
/// a chance to catch corruption before the next pack runs.
/// Strict aliasing can trigger this in tree-sitter-haskell's external scanner.
const PARSES: usize = 4;

#[derive(Default)]
struct Report {
    problems: Vec<String>,
    spans: usize,
}

fn sample(name: &str) -> Option<(PathBuf, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data/languages")
        .join(name);
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
        .map(|e| e.unwrap_or_else(|err| panic!("{}: {err}", dir.display())).path())
        .collect();
    files.sort();
    let file = files.into_iter().next()?;
    let text = fs::read_to_string(&file).unwrap_or_else(|err| panic!("{}: {err}", file.display()));
    Some((file, text))
}

/// Count Erlang clauses as one definition and omit Nim's export star.
fn expected_definitions(pack: &str) -> &[(&str, &str)] {
    match pack {
        "odin" | "c3" | "d" => &[("struct", "Greeting"), ("function", "greet")],
        "hare" => &[("type", "greeting"), ("function", "greet")],
        "ocaml" => &[
            ("type", "greeting"),
            ("variable", "salutation"),
            ("function", "greet"),
        ],
        "nim" | "gleam" => &[("type", "Greeting"), ("function", "greet")],
        "gdscript" => &[("class", "Greeter"), ("event", "greeted"), ("function", "greet")],
        "nasm" | "gas" => &[("label", "greet")],
        "llvm" => &[("function", "@greet")],
        "erlang" => &[("module", "sample"), ("function", "greet")],
        "nu" => &[("function", "greet"), ("function", "greet everyone")],
        "starlark" => &[("target", "greeting")],
        "kconfig" => &[("constant", "GREETING")],
        "devicetree" => &[("label", "serial0")],
        _ => &[],
    }
}

fn check_definitions(expected: &[(&str, &str)], parsed: &Parsed, set: &QuerySet, report: &mut Report) {
    let Some(tags) = set.get(QueryKind::Tags) else {
        report.problems.push("sample needs a tags query".to_owned());
        return;
    };
    let tree = &parsed.tree;
    let captures = tags.query().capture_names();
    let mut found = Vec::new();
    for m in tags.matches(
        &mut QueryCursor::new(),
        tree.root(),
        tree.text(),
        0..tree.text().len(),
    ) {
        let mut kind = None;
        let mut name = None;
        for c in &m.captures {
            let capture = captures[c.index as usize];
            if capture == "name" {
                name = Some(tags.capture_text(&m, c, tree.text()));
            } else if let Some(suffix) = capture.strip_prefix("definition.") {
                kind = Some(suffix);
            }
        }
        if let (Some(kind), Some(name)) = (kind, name) {
            found.push((kind, name));
        }
    }
    for &(kind, name) in expected {
        let count = found.iter().filter(|(k, n)| *k == kind && n == name).count();
        if count != 1 {
            report
                .problems
                .push(format!("expected one {kind} {name}, found {count}: {found:?}"));
        }
    }
}

/// Chunk boundaries depend on recognising the same comments and strings the query paints.
fn check_constructs(pack: &Pack, parsed: &Parsed, spans: &[HighlightSpan], report: &mut Report) {
    let fontify = &pack.def.fontify;
    let mut comment = false;
    let mut string = false;
    for span in spans {
        let at = span.range.start + span.range.len() / 2;
        if let Some(node) = construct_around(parsed.tree.root(), at, fontify) {
            comment |= fontify.is_comment(node.kind())
                && matches!(span.face.name(), "syntax-comment" | "syntax-doc");
            string |= fontify.is_string(node.kind()) && span.face.name() == "syntax-string";
        }
    }
    if !comment || !string {
        report.problems.push(format!(
            "fontify nodes match painted comment: {comment}, string: {string}"
        ));
    }
}

fn check_sample(
    pack: &Pack,
    set: &QuerySet,
    parsed: &Parsed,
    source: &str,
    spans: &[HighlightSpan],
    report: &mut Report,
) {
    let (comment, string, expected): (&str, Option<&str>, &[&str]) = match pack.name.as_ref() {
        "php" => ("Greeter for", Some("Hello,"), &["Greeter", "greet"]),
        "svelte" => ("Render the greeting", None, &["greeting"]),
        "vue" => ("Let the caller", Some("heading"), &["heading"]),
        "scss" => ("Keep spacing", Some("card"), &["padded", "twice"]),
        "graphql" => (
            "Look up a book",
            Some("Dune"),
            &["Book", "FindBook", "Query", "book", "title"],
        ),
        "hcl" => ("Name the bucket", Some("project-assets"), &["assets", "bucket"]),
        "just" => ("Print the configured", Some("hello"), &["greeting", "welcome"]),
        "meson" => ("Build the command", Some("tools"), &["viewer"]),
        "kdl" => ("Default window", Some("editor"), &["layout", "pane"]),
        "ini" => (
            "Local development",
            Some("localhost"),
            &["host", "network", "port"],
        ),
        "git-config" => ("Project mirror", None, &["mirror", "url"]),
        "git-ignore" => ("Build output", None, &[]),
        "git-attributes" => ("Use a common", None, &["generated"]),
        "git-rebase" => ("Reorder the changes", None, &["parsed"]),
        "env" => (
            "Development endpoint",
            Some("localhost"),
            &["API_HOST", "API_PORT"],
        ),
        _ => return,
    };
    let fontify = &pack.def.fontify;
    for (needle, face, kinds) in [
        (Some(comment), "syntax-comment", &fontify.comment_nodes),
        (string, "syntax-string", &fontify.string_nodes),
    ] {
        let Some(needle) = needle else { continue };
        let start = source.find(needle).expect("text in the pack sample");
        let at = start + needle.len() / 2;
        if spans
            .iter()
            .find(|s| s.range.contains(&at))
            .map(|s| s.face.name())
            != Some(face)
        {
            report
                .problems
                .push(format!("{needle:?} should have face {face}"));
        }
        let node = construct_around(parsed.tree.root(), at, fontify);
        if !node.is_some_and(|n| kinds.iter().any(|kind| kind.as_ref() == n.kind())) {
            report
                .problems
                .push(format!("{needle:?} should lie inside one of {kinds:?}"));
        }
    }

    let mut names = Vec::new();
    if let Some(query) = set.get(QueryKind::Tags) {
        let tree = &parsed.tree;
        let mut cursor = QueryCursor::new();
        let captures = query.query().capture_names();
        let name_index = query.query().capture_index_for_name("name");
        for m in query.matches(&mut cursor, tree.root(), tree.text(), 0..source.len()) {
            let Some(definition) = m
                .captures
                .iter()
                .find(|c| captures[c.index as usize].starts_with("definition."))
            else {
                continue;
            };
            let name = m
                .captures
                .iter()
                .rfind(|c| Some(c.index) == name_index)
                .unwrap_or(definition);
            names.push(query.capture_text(&m, name, tree.text()));
        }
    }
    names.sort();
    if names.as_slice() != expected {
        report
            .problems
            .push(format!("expected symbols {expected:?}, found {names:?}"));
    }
}

fn install_grammar(pack: &mut Pack) -> Result<(), String> {
    let dir = GrammarDir::new(std::env::var_os("NED_PACKS_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("packs"),
        PathBuf::from,
    ));
    let grammar = pack.grammar.as_ref().ok_or("no grammar to fetch")?;
    let library = install::install(
        &dir,
        grammar,
        &Toolchain::default(),
        &LocalRunner,
        &CancelToken::never(),
        Mode::Ensure,
    )
    .map_err(|e| format!("build: {e}"))?;
    pack.def.grammar = Some(grammar.spec(library));
    Ok(())
}

fn check(pack: &mut Pack, grammars: &Grammars, queries: &Queries) -> Report {
    let mut report = Report::default();
    if let Err(e) = install_grammar(pack) {
        report.problems.push(e);
        return report;
    }
    let set = match queries.prepare(&pack.def, grammars) {
        Ok(set) => set,
        Err(e) => {
            report.problems.push(format!("queries: {e}"));
            return report;
        }
    };
    set.complete();
    report
        .problems
        .extend(set.failures().map(|(kind, e)| format!("{kind:?}: {e}")));
    if let Some(highlights) = set.get(QueryKind::Highlights) {
        for name in highlights.query().capture_names() {
            let faceless =
                name.starts_with('_') || FACELESS.contains(&name.split('.').next().unwrap_or(name));
            if !faceless && Face::for_capture(name).is_none() {
                report.problems.push(format!("capture @{name} maps to no face"));
            }
        }
    }
    let Some((file, source)) = sample(&pack.name) else {
        report
            .problems
            .push("no sample in tests/data/languages".to_owned());
        return report;
    };
    let text = Text::from(source.as_str());
    let mut parsed = None;
    for _ in 0..PARSES {
        let job = ParseJob::new(set.language(), set.grammar().clone(), text.clone(), Version(1));
        match run_parse(job, &CancelToken::never()) {
            Ok(output) => parsed = Some(output.parsed),
            Err(e) => {
                report.problems.push(format!("parse of {}: {e}", file.display()));
                return report;
            }
        }
    }
    let parsed = parsed.expect("the sample was parsed");
    let mut spans: Vec<HighlightSpan> = Vec::new();
    let pending: &[TxMap] = &[];
    Highlighter::new().highlight_viewport(&parsed, &set, pending, 0..source.len(), &mut spans);
    let expected = expected_definitions(&pack.name);
    if !expected.is_empty() {
        if parsed.tree.root().has_error() {
            report
                .problems
                .push(format!("{} contains a syntax error", file.display()));
        }
        check_definitions(expected, &parsed, &set, &mut report);
        check_constructs(pack, &parsed, &spans, &mut report);
    }
    check_sample(pack, &set, &parsed, &source, &spans, &mut report);
    report.spans = spans.len();
    if spans.is_empty() {
        report
            .problems
            .push(format!("{} highlights nothing", file.display()));
    }
    report
}

#[test]
#[ignore = "needs the network: `cargo xtask packs` runs it"]
fn every_pack_builds_compiles_its_queries_and_highlights_its_sample() {
    let grammars = Grammars::new(GrammarConfig::new(None, Arc::new(LocalRunner)));
    let queries = Queries::new(QueryFiles::embedded());
    let mut failed = Vec::new();
    for (i, builtin) in ned_lang::pack::builtin().iter().enumerate() {
        let id = LanguageId(u32::try_from(i).expect("few packs"));
        let mut pack = Pack::parse(id, &builtin.files()).expect("a built-in pack parses");
        let report = check(&mut pack, &grammars, &queries);
        let verdict = if report.problems.is_empty() { "ok" } else { "FAIL" };
        println!(
            "pack {:<12} {verdict} ({} highlight spans)",
            pack.name, report.spans
        );
        for problem in &report.problems {
            println!("  {problem}");
        }
        if !report.problems.is_empty() {
            failed.push(pack.name.to_string());
        }
    }
    assert!(failed.is_empty(), "packs that fail: {}", failed.join(", "));
}

#[path = "pack_queries/jai.rs"]
mod jai;
