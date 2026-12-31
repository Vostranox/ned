// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{CancelToken, Version};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::parse::InjectionSetup;
use ned_lang::query::QueryFiles;
use ned_lang::{
    GrammarConfig, Grammars, HighlightSpan, Highlighter, Languages, LoadedLanguages, ParseJob, Parsed,
    Queries, QuerySet, run_parse,
};
use ned_text::{ChangeSet, Text, TxMap};

struct Engine {
    languages: Arc<Languages>,
    grammars: Grammars,
    queries: Arc<Queries>,
}

impl Engine {
    fn new(prepared: &[&str]) -> Self {
        let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
        let engine = Self {
            languages: Arc::new(Languages::builtin().expect("built-in languages")),
            grammars: Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner))),
            queries: Arc::new(Queries::new(QueryFiles::embedded())),
        };
        for name in prepared {
            engine.set(name);
        }
        engine
    }

    fn set(&self, name: &str) -> Arc<QuerySet> {
        let def = self
            .languages
            .get(self.languages.by_name(name).expect("a built-in language"))
            .expect("defined");
        self.queries
            .prepare(&def, &self.grammars)
            .expect("the language's queries compile")
    }

    fn parse(&self, name: &str, text: &Text) -> (Parsed, Arc<QuerySet>) {
        let set = self.set(name);
        let mut job = ParseJob::new(set.language(), set.grammar().clone(), text.clone(), Version(1));
        job.injections = Some(InjectionSetup {
            queries: set.clone(),
            resolver: Arc::new(LoadedLanguages {
                languages: self.languages.clone(),
                grammars: self.grammars.clone(),
                queries: self.queries.clone(),
            }),
        });
        let parsed = run_parse(job, &CancelToken::never())
            .expect("the parse ends")
            .parsed;
        (parsed, set)
    }
}

fn highlight(
    parsed: &Parsed,
    set: &QuerySet,
    pending: &[TxMap],
    range: std::ops::Range<usize>,
) -> Vec<HighlightSpan> {
    let mut out = Vec::new();
    Highlighter::new().highlight_viewport(parsed, set, pending, range, &mut out);
    out
}

fn face_at(spans: &[HighlightSpan], text: &str, needle: &str, n: usize) -> Option<&'static str> {
    let at = text.match_indices(needle).nth(n).expect("the needle occurs").0;
    spans
        .iter()
        .find(|s| s.range.contains(&at))
        .map(|s| s.face.name())
}

const RUST: &str = "// a comment\n/// Docs.\nfn main() {\n    let s = \"str\\n\";\n    let MAX_N = 3;\n    \
                    self.f(42, MAX_N, s);\n}\nimpl Foo { fn f(&self) -> u32 { 42 } }\n";

#[test]
fn spans_are_sorted_disjoint_and_inside_the_viewport() {
    let engine = Engine::new(&["rust", "markdown-rustdoc", "markdown.inline"]);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let source: String = [
        "highlight.rs",
        "inject.rs",
        "parse.rs",
        "registry.rs",
        "query/mod.rs",
        "grammar/mod.rs",
    ]
    .iter()
    .map(|f| fs::read_to_string(dir.join(f)).expect("a source of this crate"))
    .collect();
    let text = Text::from(source.as_str());
    let (parsed, set) = engine.parse("rust", &text);
    let mut highlighter = Highlighter::new();
    let mut out = Vec::new();
    for top in (0..text.line_count()).step_by(97) {
        let end_line = (top + 80).min(text.line_count() - 1);
        let range = text.line_range(top).start..text.line_range(end_line).end;
        highlighter.highlight_viewport(&parsed, &set, &[] as &[TxMap], range.clone(), &mut out);
        assert!(!out.is_empty(), "lines {top}..");
        assert!(out.iter().all(|s| s.range.start < s.range.end));
        assert!(
            out.iter()
                .all(|s| range.start <= s.range.start && s.range.end <= range.end)
        );
        assert!(
            out.windows(2).all(|w| w[0].range.end <= w[1].range.start),
            "sorted and disjoint"
        );
        assert!(
            out.windows(2)
                .all(|w| w[0].range.end < w[1].range.start || w[0].face != w[1].face),
            "runs of one face are joined"
        );
    }
    let whole = highlight(&parsed, &set, &[], 0..source.len());
    let mid = source.len() / 2;
    let (mut halves, second) = (
        highlight(&parsed, &set, &[], 0..mid),
        highlight(&parsed, &set, &[], mid..source.len()),
    );
    for span in second {
        match halves.last_mut() {
            Some(last) if last.range.end == span.range.start && last.face == span.face => {
                last.range.end = span.range.end
            }
            _ => halves.push(span),
        }
    }
    assert!(source.len() > 64 * 1024, "the corpus spans several windows");
    assert_eq!(whole, halves);
}

#[test]
fn colours_stay_aligned_through_many_pending_transactions() {
    let engine = Engine::new(&["rust"]);
    let before = Text::from(RUST);
    let (parsed, set) = engine.parse("rust", &before);
    let mut text = before.clone();
    let mut maps = Vec::new();
    let mut at = RUST.find("str\\n").expect("the string") + 3;
    for key in "inserted while the parse ran, char by char".chars().take(40) {
        let mut b = ChangeSet::builder(text.len());
        b.insert(at, &key.to_string());
        let changes = b.build();
        maps.push(TxMap::new(&text, &changes));
        changes.apply(&mut text);
        at += key.len_utf8();
    }
    let mut b = ChangeSet::builder(text.len());
    b.insert(0, "use std::io;\n");
    let changes = b.build();
    maps.push(TxMap::new(&text, &changes));
    changes.apply(&mut text);
    let now = text.rope().to_string();
    let stale = highlight(&parsed, &set, &maps, 0..now.len());
    let face = |needle: &str| face_at(&stale, &now, needle, 0);
    assert_eq!(face("fn main"), Some("syntax-keyword"));
    assert_eq!(face("main"), Some("syntax-function-name"));
    assert_eq!(face("inserted"), Some("syntax-string"), "typed inside the string");
    assert_eq!(
        face("\\n\";"),
        Some("syntax-escape"),
        "the escape after the typed text"
    );
    assert_eq!(face("use std"), None, "not parsed yet");
    assert_eq!(face("42"), Some("syntax-number"));
    // Start inside the edited string to catch captures that cross the viewport edge.
    let middle = now.find("let MAX_N").expect("a later line");
    let window = highlight(&parsed, &set, &maps, middle - 20..now.len() - 10);
    let whole: Vec<HighlightSpan> = stale
        .iter()
        .filter_map(|s| {
            let range = s.range.start.max(middle - 20)..s.range.end.min(now.len() - 10);
            (range.start < range.end).then_some(HighlightSpan { range, face: s.face })
        })
        .collect();
    assert_eq!(window, whole);
}
