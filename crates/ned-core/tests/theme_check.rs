// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use common::TestCore;
use ned_core::face as faces;
use ned_core::face::check;

#[test]
fn each_bundled_theme_binds_with_every_role_and_its_terminal_colours() {
    let t = TestCore::new();
    t.core
        .update(|cx| {
            let ed = cx.editor();
            for name in faces::builtin_names() {
                let source = faces::builtin_source(name).expect("bundled theme");
                let report = check::check(ed, source, &faces::builtin_file(name));
                assert!(report.passes(), "{}", report.lines().join("\n"));
                faces::switch_theme(ed, name).expect("binds");
                for role in check::roles() {
                    assert!(faces::palette_color(ed, role).is_some(), "{name}: {role}");
                }
            }
        })
        .expect("the core");
}
