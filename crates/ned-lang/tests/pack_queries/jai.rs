// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use ned_base::{CancelToken, Version};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::parse::InjectionSetup;
use ned_lang::query::{LangQuery, QueryFiles};
use ned_lang::syntax::{PpssCache, Syntax};
use ned_lang::{
    GrammarConfig, Grammars, Highlighter, Languages, LoadedLanguages, Pack, ParseJob, Queries, QueryKind,
    run_parse,
};
use ned_text::{Text, TxMap};
use tree_sitter::{Node, QueryCursor};

use super::{install_grammar, sample};

#[test]
#[ignore = "uses the pinned Jai grammar: `cargo xtask packs` runs it"]
fn jai_sample_in_a_markdown_fence() {
    let mut languages = Languages::builtin().expect("built-in languages");
    let builtin = ned_lang::pack::builtin()
        .iter()
        .find(|p| p.name() == "jai")
        .expect("Jai");
    let mut jai = Pack::parse(languages.id_for("jai"), &builtin.files()).expect("the Jai pack");
    install_grammar(&mut jai).expect("the Jai grammar builds");
    let grammars = Grammars::new(GrammarConfig::new(None, Arc::new(LocalRunner)));
    let queries = Arc::new(Queries::new(QueryFiles::embedded()));
    let set = queries.prepare(&jai.def, &grammars).expect("Jai queries");
    languages.define(jai.def.clone()).expect("register Jai");
    let md = languages
        .get(languages.by_name("markdown").expect("Markdown"))
        .expect("defined");
    let host = queries.prepare(&md, &grammars).expect("Markdown queries");
    let (_, sample) = sample("jai").expect("Jai sample");
    let source = format!("```jai\n{sample}```\n");
    let text = Text::from(source.as_str());
    let mut job = ParseJob::new(md.id, host.grammar().clone(), text.clone(), Version(1));
    job.injections = Some(InjectionSetup {
        queries: host.clone(),
        resolver: Arc::new(LoadedLanguages {
            languages: Arc::new(languages),
            grammars,
            queries,
        }),
    });
    let parsed = run_parse(job, &CancelToken::never())
        .expect("parsed Markdown")
        .parsed;
    let tree = parsed
        .injections
        .layers()
        .iter()
        .find(|l| l.tree().language() == jai.def.id)
        .expect("the fenced code is Jai")
        .tree();
    let root = tree.root();
    assert!(!root.has_error(), "{}", root.to_sexp());
    let mut spans = Vec::new();
    Highlighter::new().highlight_viewport(&parsed, &host, &[] as &[TxMap], 0..text.len(), &mut spans);
    let at = |needle: &str| source.find(needle).expect("text in the sample");
    for (needle, face) in [
        ("Channel limits", "syntax-comment"),
        ("to display", "syntax-comment"),
        ("/ g", "syntax-comment"),
        ("Color key", "syntax-string"),
        ("pixel\\n", "syntax-string"),
        ("intensity ::", "syntax-function-name"),
        ("read_byte ::", "syntax-function-name"),
        ("return", "syntax-keyword"),
    ] {
        let pos = at(needle);
        assert_eq!(
            spans
                .iter()
                .find(|s| s.range.contains(&pos))
                .map(|s| s.face.name()),
            Some(face),
            "{needle}"
        );
    }

    let def = &jai.def.syntax.syntax;
    let overrides = def.overrides.expect("Jai syntax overrides").compute(root, &text);
    let cache = PpssCache::default();
    let syntax = Syntax::new(&text, def, &overrides, &cache).narrowed(root.byte_range());
    assert!(syntax.ppss(at("Channel limits")).comment.is_some());
    assert!(syntax.ppss(at("to display")).comment.is_some());
    assert!(syntax.ppss(at("pixel\\n")).string.is_some());
    assert!(syntax.ppss(at("red")).string.is_some());
    assert!(syntax.ppss(at("intensity ::")).string.is_none());

    set.complete();
    check_tags(set.get(QueryKind::Tags).expect("Jai tags"), root, &text, &source);
}

fn check_tags(tags: &LangQuery, root: Node<'_>, text: &Text, source: &str) {
    let captures = tags.query().capture_names();
    let mut found = Vec::new();
    for m in tags.matches(&mut QueryCursor::new(), root, text, root.byte_range()) {
        let name = m
            .captures
            .iter()
            .find(|c| captures[c.index as usize] == "name")
            .expect("tag name");
        let kind = m
            .captures
            .iter()
            .find_map(|c| captures[c.index as usize].strip_prefix("definition."))
            .expect("tag kind");
        found.push((&source[name.range.clone()], kind));
    }
    found.sort_unstable();
    assert_eq!(
        found,
        [
            ("Channel", "enum"),
            ("Pixel", "struct"),
            ("Value", "union"),
            ("high", "constant"),
            ("intensity", "function"),
            ("label", "constant"),
            ("legend", "constant"),
            ("low", "constant"),
            ("midpoint", "constant"),
            ("read_byte", "function"),
        ]
    );
}
