// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! EditorConfig overrides mode and project settings but yields to the buffer's own values.
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the tests write their fixture files; the code under test reads them on the CPU pool"
)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::TestCore;
use ned_base::{OptionId, UnitId};
use ned_core::option::editorconfig::{self, EditorConfigValues, Setting};
use ned_core::option::store;
use ned_core::option::{
    DefaultValue, IntUnit, OptFlags, OptScope, OptType, OptionDef, Provenance, ScopeMask, Source, TAB_WIDTH,
};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::Value;

fn fixture(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("editorconfig-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (path, contents) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        fs::write(path, contents).expect("a file");
    }
    dir
}

fn setting(values: &EditorConfigValues, option: &str) -> Option<Setting> {
    values
        .values
        .iter()
        .find(|(name, _)| &**name == option)
        .map(|(_, s)| s.clone())
}

fn read(path: &Path) -> EditorConfigValues {
    editorconfig::properties(path).expect("readable files")
}

mod option {
    use super::*;

    #[test]
    fn properties_come_from_the_files_up_to_the_root() {
        let dir = fixture(
            "root",
            &[
                (".editorconfig", "[*]\nindent_size = 7\ncharset = latin1\n"),
                (
                    "proj/.editorconfig",
                    "root = true\n\n[*]\nindent_style = space\nindent_size = 4\ntrim_trailing_whitespace = true\n\
                     insert_final_newline = true\nend_of_line = lf\n\n[*.go]\nindent_style = tab\n\n\
                     [Makefile]\nindent_style = tab\ntab_width = 8\n",
                ),
                (
                    "proj/doc/.editorconfig",
                    "[*.md]\ntrim_trailing_whitespace = false\nmax_line_length = off\nspelling_language = de\n",
                ),
            ],
        );
        let rust = read(&dir.join("proj/src/main.rs"));
        assert_eq!(setting(&rust, "indent.tabs"), Some(Setting::Flag(false)));
        assert_eq!(setting(&rust, "indent.width"), Some(Setting::Count(4)));
        assert_eq!(
            setting(&rust, "editing.tab_width"),
            Some(Setting::Count(4)),
            "the tab width falls back to the indent size"
        );
        assert_eq!(
            setting(&rust, "whitespace.trim_on_save"),
            Some(Setting::Flag(true))
        );
        assert_eq!(
            setting(&rust, "whitespace.final_newline"),
            Some(Setting::Flag(true))
        );
        assert_eq!(setting(&rust, "files.eol"), Some(Setting::Text(Arc::from("LF"))));
        assert_eq!(
            setting(&rust, "files.encoding"),
            None,
            "the file above `root = true` does not count"
        );

        let make = read(&dir.join("proj/Makefile"));
        assert_eq!(setting(&make, "indent.tabs"), Some(Setting::Flag(true)));
        assert_eq!(setting(&make, "editing.tab_width"), Some(Setting::Count(8)));

        let markdown = read(&dir.join("proj/doc/notes.md"));
        assert_eq!(
            setting(&markdown, "whitespace.trim_on_save"),
            Some(Setting::Flag(false))
        );
        assert_eq!(setting(&markdown, "ui.fill_column"), Some(Setting::Off));
        assert_eq!(
            setting(&markdown, "spell.language"),
            Some(Setting::Text(Arc::from("de")))
        );
        assert_eq!(
            setting(&markdown, "indent.width"),
            Some(Setting::Count(4)),
            "sections of every file that covers it apply"
        );
    }

    fn buffer_option(name: &str, ty: OptType, default: Value) -> OptionDef {
        OptionDef {
            id: OptionId(0),
            name: Arc::from(name),
            ty,
            unit: IntUnit::Plain,
            default: DefaultValue::Value(default),
            doc: Arc::from("An editing option."),
            group: Arc::from("editing"),
            scopes: ScopeMask::GLOBAL | ScopeMask::MODE | ScopeMask::BUFFER,
            apply: None,
            flags: OptFlags::SAFE,
            owner: UnitId::default(),
        }
    }

    #[test]
    fn values_apply_below_the_buffers_own() {
        let t = TestCore::new();
        let buffer = t.scratch();
        t.core
            .update(|cx| {
                let width = cx
                    .editor()
                    .reg
                    .options
                    .id(TAB_WIDTH.name)
                    .expect("the core declares the TAB width");
                let unit = cx.editor().units.open("editing");
                let mut reg = Registrar::new(cx.editor(), unit, OwnerClass::Base);
                let trim = reg
                    .option(buffer_option(
                        "whitespace.trim_on_save",
                        OptType::Bool,
                        Value::Bool(true),
                    ))
                    .expect("registers");
                let found = EditorConfigValues {
                    values: vec![
                        (Arc::from("editing.tab_width"), Setting::Count(2)),
                        (Arc::from("whitespace.trim_on_save"), Setting::Flag(false)),
                        (Arc::from("spell.language"), Setting::Text(Arc::from("de"))),
                    ],
                    ignored: Vec::new(),
                };
                editorconfig::apply(cx, buffer, &found);
                let ed = cx.editor();
                assert_eq!(
                    store::origin(ed, width, Some(buffer), None),
                    (
                        Value::Int(2),
                        "editorconfig",
                        store::held(ed, width, &OptScope::EditorConfig(buffer)).map(|(_, p)| p)
                    )
                );
                let source = store::held(ed, trim, &OptScope::EditorConfig(buffer)).map(|(_, p)| p.source);
                assert_eq!(source, Some(Source::EditorConfig));
                assert!(
                    ed.reg.options.id("spell.language").is_none(),
                    "an option nobody defined is skipped"
                );

                ed.buffers.get_mut(buffer).expect("scratch").opts.set(
                    width,
                    Value::Int(8),
                    Provenance::now(Source::Session),
                );
                assert_eq!(
                    store::value(ed, width, Some(buffer), None),
                    Value::Int(8),
                    "the buffer's own wins"
                );

                let again = EditorConfigValues {
                    values: vec![(Arc::from("editing.tab_width"), Setting::Count(3))],
                    ignored: Vec::new(),
                };
                editorconfig::apply(cx, buffer, &again);
                let ed = cx.editor();
                assert_eq!(
                    store::value(ed, trim, Some(buffer), None),
                    Value::Bool(true),
                    "a property gone from the files is gone from the buffer"
                );
                assert_eq!(
                    store::held(ed, width, &OptScope::EditorConfig(buffer)).map(|(v, _)| v),
                    Some(Value::Int(3))
                );
            })
            .expect("free");
    }
}
