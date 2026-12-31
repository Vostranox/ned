// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::ops::Range;
use std::path::PathBuf;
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
    fn new() -> Self {
        let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
        Self {
            languages: Arc::new(Languages::builtin().expect("built-in languages")),
            grammars: Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner))),
            queries: Arc::new(Queries::new(QueryFiles::embedded())),
        }
    }

    fn parse(&self, name: &str, text: &Text) -> (Parsed, Arc<QuerySet>) {
        let def = self
            .languages
            .get(self.languages.by_name(name).expect("a built-in language"))
            .expect("defined");
        let set = self
            .queries
            .prepare(&def, &self.grammars)
            .expect("the language's queries compile");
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

struct Typed {
    from: Text,
    now: Text,
    composed: ChangeSet,
}

impl Typed {
    fn new(text: &Text) -> Self {
        Self {
            from: text.clone(),
            now: text.clone(),
            composed: ChangeSet::empty(text.len()),
        }
    }

    fn edit(&mut self, at: Range<usize>, insert: &str) {
        let mut b = ChangeSet::builder(self.now.len());
        b.replace(at, insert);
        let step = b.build();
        step.apply(&mut self.now);
        self.composed = self.composed.compose(&step);
    }

    fn pending(&self) -> Vec<TxMap> {
        if self.composed.is_empty() {
            Vec::new()
        } else {
            vec![TxMap::new(&self.from, &self.composed)]
        }
    }
}

fn fresh(parsed: &Parsed, set: &QuerySet, pending: &[TxMap], range: Range<usize>) -> Vec<HighlightSpan> {
    let mut out = Vec::new();
    Highlighter::new().highlight_viewport(parsed, set, pending, range, &mut out);
    out
}

fn frame(
    recording: &mut Highlighter,
    parsed: &Parsed,
    set: &Arc<QuerySet>,
    typed: &Typed,
    range: Range<usize>,
    what: &str,
) {
    let pending = typed.pending();
    let mut out = Vec::new();
    recording.highlight_recorded(parsed, set, &pending, range.clone(), &mut out);
    assert_eq!(
        out,
        fresh(parsed, set, &pending, range.clone()),
        "{what}: the recorded frame over {range:?} differs from a fresh query"
    );
}

fn lines(text: &Text, first: u32, last: u32) -> Range<usize> {
    text.line_range(first).start..text.line_range(last.min(text.line_count() - 1)).end
}

/// In C++, ERROR nodes fill gaps left by other captures.
fn cpp_text() -> String {
    let mut out = String::from("#include <vector>\n#define LIMIT 42 // a limit\n\n");
    for i in 0..120 {
        out.push_str(&format!(
            "/* block {i} */\nstatic const char* name_{i} = \"value \\n {i}\";\nint compute_{i}(int x) {{\n    \
             // add {i}\n    return x + {i} * LIMIT;\n}}\n"
        ));
        if i == 60 {
            out.push_str("int broken( {\n auto r = R\"(raw // not a comment)\";\n");
        }
    }
    out
}

fn markdown_text() -> String {
    let mut out = String::new();
    for i in 0..120 {
        out.push_str(&format!(
            "# Part {i}\n\nSome *prose* with `code` and a [link](x{i}).\n\n```rust\nfn f_{i}() -> u32 {{ {i} }} // c\n```\n\n"
        ));
    }
    out
}

#[test]
fn recorded_frames_paint_what_a_query_paints_while_typing_deleting_and_scrolling() {
    let engine = Engine::new();
    // Prepare Rust before Markdown for its fences. Go paints ERROR nodes over everything.
    for (language, source) in [
        ("cpp", cpp_text()),
        ("rust", cpp_text()),
        ("go", cpp_text()),
        ("markdown", markdown_text()),
    ] {
        let text = Text::from(source.as_str());
        let (parsed, set) = engine.parse(language, &text);
        let mut recording = Highlighter::new();
        let mut typed = Typed::new(&text);
        let mut top = 300;
        let view = |typed: &Typed, top: u32| lines(&typed.now, top, top + 40);
        frame(&mut recording, &parsed, &set, &typed, view(&typed, top), language);
        let at = typed.now.line_range(top + 10).start + 4;
        for (i, key) in "// x \"s\\n\" ".chars().enumerate() {
            typed.edit(at + i..at + i, &key.to_string());
            frame(&mut recording, &parsed, &set, &typed, view(&typed, top), language);
        }
        typed.edit(at..at, "\n");
        frame(&mut recording, &parsed, &set, &typed, view(&typed, top), language);
        for _ in 0..6 {
            let end = typed.now.line_range(top + 12).start;
            typed.edit(end - 1..end, "");
            frame(&mut recording, &parsed, &set, &typed, view(&typed, top), language);
        }
        let line = typed.now.line_range(top + 20);
        typed.edit(line.start..(line.end + 1).min(typed.now.len()), "");
        frame(&mut recording, &parsed, &set, &typed, view(&typed, top), language);
        // Scrolling a line at a time past the recording's margin, then jumping back.
        for _ in 0..30 {
            top += 1;
            frame(&mut recording, &parsed, &set, &typed, view(&typed, top), language);
        }
        frame(&mut recording, &parsed, &set, &typed, view(&typed, 300), language);
        let part = view(&typed, top);
        frame(
            &mut recording,
            &parsed,
            &set,
            &typed,
            part.start + 100..part.start + 900,
            language,
        );
    }
}

#[test]
fn a_new_parse_is_never_painted_from_an_old_trees_recording() {
    let engine = Engine::new();
    let source = cpp_text();
    let text = Text::from(source.as_str());
    let (parsed, set) = engine.parse("cpp", &text);
    let mut recording = Highlighter::new();
    let view = lines(&text, 200, 240);
    frame(
        &mut recording,
        &parsed,
        &set,
        &Typed::new(&text),
        view.clone(),
        "the first tree",
    );
    // Keep the same viewport so a stale recording would paint old captures over new code.
    let at = view.start + 10;
    let mut edited = Typed::new(&text);
    edited.edit(
        at..at + 400,
        "\"a string that runs over the old tokens\" /* and a comment */ ",
    );
    let (reparsed, reset) = engine.parse("cpp", &edited.now);
    let mut out = Vec::new();
    recording.highlight_recorded(&reparsed, &reset, &[] as &[TxMap], view.clone(), &mut out);
    assert_eq!(
        out,
        fresh(&reparsed, &reset, &[], view.clone()),
        "the new tree is painted from its own captures"
    );
    frame(
        &mut recording,
        &parsed,
        &set,
        &Typed::new(&text),
        view,
        "the first tree again",
    );
}
