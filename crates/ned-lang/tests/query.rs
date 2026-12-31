// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use ned_base::{CancelToken, CpuPool, LanguageId, PoolConfig, Prio, Version};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::query::{LangQuery, QueryFiles};
use ned_lang::{GrammarConfig, Grammars, Languages, ParseJob, Queries, QueryKind, SyntaxTree, run_parse};
use ned_text::Text;
use tree_sitter::QueryCursor;

fn grammars() -> Grammars {
    let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
    Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner)))
}

fn languages() -> Languages {
    Languages::builtin().expect("the built-in manifests define languages")
}

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("ned-lang-query-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("the scratch directory is created");
    dir
}

fn parse(languages: &Languages, grammars: &Grammars, name: &str, source: &str) -> SyntaxTree {
    let def = languages
        .get(languages.by_name(name).expect("a built-in language"))
        .expect("defined");
    let grammar = grammars
        .load(def.grammar.as_ref().expect("a grammar"))
        .expect("the grammar loads");
    let job = ParseJob::new(def.id, grammar, Text::from(source), Version(1));
    run_parse(job, &CancelToken::never())
        .expect("the parse ends")
        .parsed
        .tree
}

#[test]
fn every_query_compiles_on_its_grammar() {
    let languages = languages();
    let grammars = grammars();
    let queries = Queries::new(QueryFiles::embedded());
    let mut failures = Vec::new();
    let mut compiled = 0;
    for def in languages.iter().filter(|d| d.grammar.is_some()) {
        match queries.prepare(def, &grammars) {
            Ok(set) => {
                set.complete();
                assert!(set.is_complete());
                failures.extend(
                    set.failures()
                        .map(|(kind, e)| format!("{} {kind:?}: {e}", def.name)),
                );
                for (kind, path) in def.queries.iter() {
                    if let Some(query) = set.get(kind) {
                        assert_eq!(query.path(), path);
                        compiled += 1;
                    }
                }
            }
            Err(e) => failures.push(format!("{}: {e}", def.name)),
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    assert!(compiled >= 100, "{compiled} queries");
}

/// The names `query` captures in `tree` as (text, capture name), in match order.
fn captured(query: &LangQuery, tree: &SyntaxTree) -> Vec<(String, String)> {
    let mut cursor = QueryCursor::new();
    let names = query.query().capture_names();
    let mut out = Vec::new();
    for m in query.matches(&mut cursor, tree.root(), tree.text(), 0..usize::MAX) {
        for c in &m.captures {
            let text = tree.text().slice(c.range.clone()).to_cow().into_owned();
            out.push((text, names[c.index as usize].to_owned()));
        }
    }
    out
}

#[test]
fn slang_tags_include_functions_and_interface_members() {
    let languages = languages();
    let grammars = grammars();
    let tree = parse(
        &languages,
        &grammars,
        "slang",
        "interface IShape { property int count { get; set; } }\nfloat packNormal() { return 1.0; }",
    );
    let def = languages
        .get(languages.by_name("slang").expect("Slang"))
        .expect("defined");
    let queries = Queries::new(QueryFiles::embedded());
    let set = queries.prepare(&def, &grammars).expect("Slang grammar");
    set.complete();
    let tags = captured(set.get(QueryKind::Tags).expect("Slang tags"), &tree);
    for (text, capture) in [
        ("packNormal", "definition.function"),
        ("IShape", "name"),
        ("count", "name"),
    ] {
        assert!(tags.iter().any(|(t, c)| t == text && c == capture), "{tags:?}");
    }
}

#[test]
fn compat_predicates_hold_as_nvim_evaluates_them() {
    let dir = scratch("compat");
    fs::create_dir_all(dir.join("ned/c")).expect("mkdir");
    fs::write(
        dir.join("ned/c/highlights.scm"),
        concat!(
            "((identifier) @constant (#lua-match? @constant \"^[A-Z][A-Z0-9_]+$\"))\n",
            "((identifier) @lower (#not-lua-match? @lower \"^%u\"))\n",
            "((identifier) @in_call (#has-ancestor? @in_call call_expression))\n",
            "((identifier) @not_in_call (#not-has-ancestor? @not_in_call call_expression))\n",
            "((identifier) @arg (#has-parent? @arg argument_list))\n",
            "((string_literal) @hello (#contains? @hello \"hello\" \"bye\"))\n",
            "((_) @kind (#kind-eq? @kind \"number_literal\"))\n",
            "((ERROR) @broken (#kind-eq? @broken \"ERROR\"))\n",
        ),
    )
    .expect("write");
    let languages = languages();
    let grammars = grammars();
    let tree = parse(
        &languages,
        &grammars,
        "c",
        "int MAX_N = 16;\nint main(void) { return f(MAX_N, \"hello\", lower); }\n",
    );
    let c = grammars.load(&ned_lang::GrammarSpec::new("c")).expect("static");
    let query = LangQuery::compile(
        c.language(),
        QueryKind::Highlights,
        "ned/c/highlights.scm",
        &QueryFiles::with_dirs(vec![dir]),
    )
    .expect("the compat predicates compile");
    let got = captured(&query, &tree);
    let has = |text: &str, name: &str| got.iter().any(|(t, n)| t == text && n == name);
    assert!(has("MAX_N", "constant"));
    assert!(!has("main", "constant") && !has("f", "constant"));
    assert!(has("main", "lower") && has("lower", "lower") && !has("MAX_N", "lower"));
    assert!(has("f", "in_call") && has("lower", "in_call") && !has("main", "in_call"));
    assert!(has("main", "not_in_call") && !has("f", "not_in_call"));
    assert!(has("lower", "arg") && !has("f", "arg"));
    assert!(has("\"hello\"", "hello"));
    let broken = parse(&languages, &grammars, "c", "int x = @@@;");
    assert!(captured(&query, &broken).iter().any(|(_, n)| n == "broken"));
    assert!(has("16", "kind") && !has("MAX_N", "kind"));
}

#[test]
fn a_query_that_fails_leaves_the_others_of_its_language_working() {
    let dir = scratch("broken-kind");
    fs::create_dir_all(dir.join("helix/c")).expect("mkdir");
    fs::write(
        dir.join("helix/c/textobjects.scm"),
        "(no_such_node) @function.around\n",
    )
    .expect("write");
    let languages = languages();
    let grammars = grammars();
    let queries = Queries::new(QueryFiles::with_dirs(vec![dir]));
    let c = languages
        .get(languages.by_name("c").expect("c"))
        .expect("defined");
    let set = queries.prepare(&c, &grammars).expect("the grammar loads");
    assert!(
        set.get(QueryKind::Highlights).is_some(),
        "highlights compile first"
    );
    set.complete();
    let failed: Vec<QueryKind> = set.failures().map(|(kind, _)| kind).collect();
    assert_eq!(failed, [QueryKind::Textobjects]);
    assert!(set.get(QueryKind::Highlights).is_some() && set.get(QueryKind::Folds).is_some());
    assert!(set.get(QueryKind::Textobjects).is_none());
}

#[test]
fn query_sets_compile_on_the_cpu_pool_and_are_cached() {
    let pool = CpuPool::new(PoolConfig::small());
    let languages = Arc::new(languages());
    let grammars = grammars();
    let queries = Arc::new(Queries::new(QueryFiles::embedded()));
    let ids: Vec<LanguageId> = ["c", "rust", "markdown", "nothing-here"]
        .iter()
        .map(|n| languages.by_name(n).unwrap_or(LanguageId(9_999)))
        .collect();
    let results = pollster::block_on(queries.prewarm(
        &pool,
        Prio::Background,
        languages.clone(),
        grammars.clone(),
        ids.clone(),
        CancelToken::never(),
    ));
    assert_eq!(results.len(), 4);
    for (id, result) in ids.iter().zip(&results).take(3) {
        let set = result.as_ref().expect("prewarmed");
        assert_eq!(set.language(), *id);
        assert!(Arc::ptr_eq(set, &queries.get(*id).expect("cached")));
    }
    assert!(
        results[3].is_err(),
        "an unknown language is reported, not skipped"
    );
    let rust = languages.get(ids[1]).expect("rust");
    let again = queries.prepare(&rust, &grammars).expect("cached");
    assert!(Arc::ptr_eq(&again, results[1].as_ref().expect("prewarmed")));

    let uncached = languages.by_name("go").expect("go");
    let cancelled = CancelToken::detached();
    cancelled.cancel();
    let none = pollster::block_on(queries.prewarm(
        &pool,
        Prio::Background,
        languages,
        grammars,
        vec![uncached],
        cancelled,
    ));
    assert!(matches!(none[0], Err(ned_lang::query::PrepareError::Cancelled)));
    assert!(queries.get(uncached).is_none());
}
