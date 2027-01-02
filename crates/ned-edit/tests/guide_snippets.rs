// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::borrow::Cow;

use ned_base::LanguageId;
use ned_core::editor::Editor;
use ned_core::option::OptScope;
use ned_core::registry::{Feature, OwnerClass, Registrar};
use ned_display::RouteEpoch;
use ned_edit::help::examples::{Index, Snippet};
use ned_lang::pack::{Pack, PackFiles, PackOrigin};

/// This example is the template for `cargo xtask new-feature`.
#[path = "../../../examples/feature-rust/src/lib.rs"]
mod wordcount;

fn place(s: &Snippet) -> String {
    format!("docs/guides/{}.md:{}", s.page, s.line)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Project,
    Settings,
    Language,
    Theme,
}

fn kind(snippet: &Snippet) -> Option<Kind> {
    let first = snippet.code.lines().next().unwrap_or_default().trim();
    for (comment, kind) in [
        ("# .ned/project.toml", Kind::Project),
        ("# settings.toml", Kind::Settings),
        ("# language.toml", Kind::Language),
        ("# themes/", Kind::Theme),
    ] {
        if first.starts_with(comment) {
            return Some(kind);
        }
    }
    None
}

fn editor() -> Editor {
    let mut ed = Editor::new(RouteEpoch::new());
    let unit = ed.units.open("manual snippets");
    ned_core::install(&mut Registrar::new(&mut ed, unit, OwnerClass::Base)).expect("the core registers");
    ned_edit::install(&mut Registrar::new(&mut ed, unit, OwnerClass::Base)).expect("ned-edit registers");
    ed
}

fn settings_problems(ed: &Editor, code: &str) -> Vec<String> {
    let table = match toml::from_str::<toml::Table>(code) {
        Ok(table) => table,
        Err(error) => return vec![error.to_string()],
    };
    let mut problems = Vec::new();
    for (section, values) in table {
        let Some(values) = values.as_table() else {
            problems.push(format!("Expected a section at {section}"));
            continue;
        };
        for (key, value) in values {
            let name = format!("{section}.{key}");
            let raw = value.to_string();
            let text = value.as_str().unwrap_or(&raw);
            if let Err(err) = ned_core::option::store::from_text(ed, &name, text, &OptScope::Global) {
                problems.push(format!("{name} = {value}: {err}"));
            }
        }
    }
    problems
}

#[test]
fn every_toml_block_is_read_as_the_file_it_shows() {
    let index = Index::bundled();
    let ed = editor();
    let mut bad = Vec::new();
    for snippet in index.all().iter().filter(|s| &*s.lang == "toml") {
        let problems = match kind(snippet) {
            Some(Kind::Project) => match ned_core::project::config::parse(&snippet.code) {
                Ok(config) => config.warnings,
                Err(err) => vec![err],
            },
            Some(Kind::Theme) => {
                let report = ned_core::face::check::check(&ed, &snippet.code, &place(snippet));
                if report.passes() {
                    Vec::new()
                } else {
                    report.lines()
                }
            }
            Some(Kind::Settings) => settings_problems(&ed, &snippet.code),
            Some(Kind::Language) => {
                let files = PackFiles {
                    name: "snippet".into(),
                    manifest: Cow::Owned(snippet.code.to_string()),
                    indent: None,
                    queries: Vec::new(),
                    origin: PackOrigin::Builtin,
                };
                Pack::parse(LanguageId(1), &files)
                    .err()
                    .map(|err| err.to_string())
                    .into_iter()
                    .collect()
            }
            None => vec![
                "Start the example with a file comment such as `# .ned/project.toml`, `# settings.toml`, \
                 `# language.toml` or `# themes/example.toml`."
                    .to_owned(),
            ],
        };
        bad.extend(problems.into_iter().map(|p| format!("{}: {p}", place(snippet))));
    }
    assert!(
        bad.is_empty(),
        "TOML snippets their files refuse:\n{}",
        bad.join("\n")
    );
}

#[test]
fn the_feature_example_registers_its_command_and_option() {
    let mut ed = editor();
    let unit = ed.units.open("wordcount");
    let feature = wordcount::feature::WordcountFeature;
    assert_eq!(feature.name(), "wordcount");
    feature
        .register(&mut Registrar::new(&mut ed, unit, OwnerClass::Base))
        .expect("the example registers");
    assert!(ed.reg.commands.id("wordcount.count").is_some());
    assert!(ed.reg.options.id("wordcount.words_only").is_some());
}
