// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, FaceId, NamespaceId, Version};
use ned_display::metrics::ProseMetrics;
use ned_edit::markdown_preview::delta::{LineMarks, batches};
use ned_edit::markdown_preview::render::{Look, Prose, Source, render};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::parse::InjectionSetup;
use ned_lang::query::QueryFiles;
use ned_lang::{GrammarConfig, Grammars, Languages, LoadedLanguages, ParseJob, Parsed, Queries, run_parse};
use ned_layout::{Doc, LayoutParams, Paint, SizeTable, StoreDecor, TopWins, ViewLayout};
use ned_text::{DecorStore, ProseStyle, SelectionSet, Text};

fn parse(markdown: &str) -> Parsed {
    let languages = Arc::new(Languages::builtin().expect("the built-in languages"));
    let grammars = Grammars::new(GrammarConfig::new(None, Arc::new(LocalRunner)));
    let queries = Arc::new(Queries::new(QueryFiles::embedded()));
    for name in ["markdown", "markdown.inline"] {
        let id = languages.for_injection(name).expect("a built-in language");
        let def = languages.get(id).expect("defined");
        queries.prepare(&def, &grammars).expect("its queries compile");
    }
    let host = languages.for_injection("markdown").expect("Markdown");
    let host_queries = queries.get(host).expect("prepared");
    let resolver = LoadedLanguages {
        languages: Arc::clone(&languages),
        grammars: grammars.clone(),
        queries: Arc::clone(&queries),
    };
    let job = ParseJob {
        injections: Some(InjectionSetup {
            queries: Arc::clone(&host_queries),
            resolver: Arc::new(resolver),
        }),
        ..ParseJob::new(
            host,
            host_queries.grammar().clone(),
            Text::from(markdown),
            Version(1),
        )
    };
    run_parse(job, &CancelToken::never()).expect("it parses").parsed
}

#[test]
fn inline_code_starts_at_the_prose_advance_and_fits_the_last_word() {
    let markdown = "add `42` on the 12345678901234567890\n";
    let source = Source {
        text: markdown,
        parsed: &parse(markdown),
        code: &|_| Vec::new(),
        cancel: &CancelToken::never(),
    };
    let sizes = Arc::new(SizeTable {
        prose: Some(Arc::new(ProseMetrics::measure(|_, _| Some(4.5), []))),
        ..SizeTable::default()
    });
    let look = Look {
        text: Some(FaceId(1)),
        code: Some(FaceId(2)),
        text_prose: Some(ProseStyle::Regular),
        prose: Some(Prose {
            sizes: Arc::clone(&sizes),
            cell: 8.0,
        }),
        ..Look::default()
    };
    // 32 prose advances and two fixed cells fill exactly 20 columns between the margins.
    let out = render(&source, &look, 24, 24);
    assert!(out.text.contains("add 42 on the 12345678901234567890"));
    let marks = LineMarks::new(&out.text, out.marks);
    let mut store = DecorStore::new();
    for (_, decorations) in batches(&marks, std::slice::from_ref(&(0..marks.lines())))
        .into_iter()
        .flatten()
    {
        store.extend(NamespaceId(1), decorations);
    }
    let text = Text::from(out.text.as_str());
    let decor = StoreDecor::doc(&store, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&decor);
    let mut view = ViewLayout::new(LayoutParams {
        sizes,
        ..LayoutParams::default()
    });
    view.set_rows(3);
    let point = SelectionSet::new(out.text.find("42").expect("inline code"));
    let rows = view.build(&doc, &mut Paint::new(&point, &mut TopWins));
    let cursor = rows.cursors[0];
    assert_eq!((cursor.x, cursor.w), (16 + 18, 8));
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "the rendering runs on a thread of a small stack, as on the CPU pool, not the core"
)]
fn markup_nested_past_any_document_renders_on_a_small_stack() {
    let depth = 20_000;
    let emphasis = format!("{}{}\n", "*a ".repeat(depth), " b*".repeat(depth));
    let strike = format!("{}{}\n", "~~a ".repeat(depth), " b~~".repeat(depth));
    let markdown = format!("{emphasis}\n{strike}\nafter\n\n{} deep\n", ">".repeat(depth));
    let parsed = parse(&markdown);
    let cancel = CancelToken::never();
    let draw = || {
        let code = |_: Range<usize>| Vec::new();
        let source = Source {
            text: &markdown,
            parsed: &parsed,
            code: &code,
            cancel: &cancel,
        };
        let look = Look {
            italic: Some(FaceId(11)),
            strike: Some(FaceId(12)),
            tab_width: 4,
            ..Look::default()
        };
        render(&source, &look, 80, 80)
    };
    // A stack overflow on a pool thread would abort the whole editor.
    let r = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn_scoped(scope, draw)
            .expect("a thread")
            .join()
            .expect("the rendering ends")
    });
    assert!(
        r.text.contains("\n  after\n"),
        "the paragraph after the nested markup"
    );
    assert!(
        r.text.contains("> deep"),
        "the quotes past the deepest drawn show as written"
    );
}
