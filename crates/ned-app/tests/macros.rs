// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread prepares files and waits for the editor"
)]

mod common;

use std::fs;
use std::path::PathBuf;

use common::harness;
use ned_app::headless::Harness;
use ned_core::CmdFlags;
use ned_core::keymap::Binding;
use ned_core::keymap::resolve::{LookupOpts, Outcome, lookup_in};
use ned_core::registry::{OwnerClass, Registrar};
use ned_display::parse_keys;

const HEADER: &str = "\
-- Keyboard macros saved by `macro.save`, which writes this file again each time: record and save a
-- macro again to change it, or move its line into init.lua to keep it as your own code. ned runs this
-- file after init.lua.

";

fn macros_file(h: &Harness) -> PathBuf {
    h.isolation().dirs().config().join("macros.lua")
}

fn run(h: &mut Harness, name: &str) {
    h.keys("M-x").type_text(name).keys("RET");
}

fn record_named(h: &mut Harness, keys: &str, name: &str) {
    h.keys(&format!("<f3> {keys} <f4>"));
    h.keys("C-x C-k n").type_text(name).keys("RET");
}

fn delete(h: &mut Harness, name: &str) {
    h.keys("C-x C-k k").type_text(name).keys("RET");
}

fn on_key(h: &mut Harness, keys: &str) -> String {
    let seq = parse_keys(keys).expect("keys");
    h.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("a frame");
        let view = ed.focused_view(frame).expect("a window");
        match lookup_in(ed, view, seq.keys(), LookupOpts::default()).outcome {
            Outcome::Command(id) => ed
                .reg
                .commands
                .name_of(id)
                .map_or_else(String::new, ToString::to_string),
            Outcome::Prefix => "prefix".to_owned(),
            Outcome::Undefined | Outcome::Aborted => "undefined".to_owned(),
            Outcome::Unknown(name) => format!("unknown {name}"),
        }
    })
}

fn defined(h: &mut Harness, name: &str) -> bool {
    h.update(|cx| {
        let commands = &cx.editor().reg.commands;
        commands
            .id(name)
            .and_then(|id| commands.get(id))
            .is_some_and(|def| !def.flags.contains(CmdFlags::PLACEHOLDER))
    })
}

fn bind_as_user(h: &mut Harness, keys: &str, command: &str) {
    h.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open("test keys");
        Registrar::new(ed, unit, OwnerClass::User)
            .bind("global", keys, Binding::command(command))
            .expect("a binding");
    });
}

#[test]
fn a_key_two_macros_were_bound_to_in_turn_gets_its_first_binding_back() {
    let mut h = harness();
    bind_as_user(&mut h, "<f6>", "buffer.revert");
    bind_as_user(&mut h, "<f7>", "buffer.revert");
    for (name, keys) in [("aa", "a"), ("bb", "b")] {
        record_named(&mut h, keys, name);
        h.keys("C-x C-k b <f6> y");
        h.keys("C-x C-k b <f7> y");
    }

    delete(&mut h, "aa");
    assert_eq!(on_key(&mut h, "<f6>"), "macro.bb");
    delete(&mut h, "bb");
    assert_eq!(
        on_key(&mut h, "<f6>"),
        "buffer.revert",
        "not the deleted macro.aa"
    );
    assert_eq!(on_key(&mut h, "<f7>"), "buffer.revert");

    for (name, keys) in [("cc", "c"), ("dd", "d")] {
        record_named(&mut h, keys, name);
        h.keys("C-x C-k b <f6> y");
    }
    delete(&mut h, "dd");
    assert_eq!(on_key(&mut h, "<f6>"), "macro.cc");
    delete(&mut h, "cc");
    assert_eq!(on_key(&mut h, "<f6>"), "buffer.revert");
}

#[test]
fn a_save_leaves_out_a_saved_macro_another_instance_deleted() {
    let mut h = harness();
    let file = macros_file(&h);
    fs::create_dir_all(file.parent().expect("the configuration directory")).expect("the directory");
    let lines = "ned.macro.define(\"shout\", \"C-e !\")\nned.macro.define(\"other\", \"C-e .\")\n";
    fs::write(&file, format!("{HEADER}{lines}")).expect("macros.lua");
    run(&mut h, "settings.reload");
    assert!(defined(&mut h, "macro.shout"), "macros.lua ran");

    let other = "ned.macro.define(\"other\", \"C-e .\")\n";
    fs::write(&file, format!("{HEADER}{other}")).expect("macros.lua");
    record_named(&mut h, "c", "later");
    run(&mut h, "macro.save");
    assert_eq!(
        fs::read_to_string(&file).expect("macros.lua"),
        format!("{HEADER}{other}ned.macro.define(\"later\", \"c\")\n"),
        "the deleted macro is not written back"
    );
}

#[test]
fn deleting_a_macro_saved_at_a_previous_start() {
    let mut h = harness();
    bind_as_user(&mut h, "<f7>", "buffer.revert");
    let file = macros_file(&h);
    fs::create_dir_all(file.parent().expect("the configuration directory")).expect("the directory");
    let lines = "ned.macro.define(\"shout\", \"C-e !\", { key = \"<f7>\" })\n\
                 ned.macro.define(\"other\", \"C-e .\")\n";
    fs::write(&file, format!("{HEADER}{lines}")).expect("macros.lua");
    run(&mut h, "settings.reload");
    assert!(defined(&mut h, "macro.shout"), "macros.lua ran");
    assert_eq!(on_key(&mut h, "<f7>"), "macro.shout");

    delete(&mut h, "shout");
    assert_eq!(h.echo().as_deref(), Some("Deleted macro shout (<f7>)"));
    assert!(!defined(&mut h, "macro.shout"));
    assert!(defined(&mut h, "macro.other"), "the other saved macro stays");
    assert_eq!(on_key(&mut h, "<f7>"), "buffer.revert");
    assert_eq!(
        fs::read_to_string(&file).expect("macros.lua"),
        format!("{HEADER}ned.macro.define(\"other\", \"C-e .\")\n")
    );

    run(&mut h, "settings.reload");
    assert!(!defined(&mut h, "macro.shout"));
    assert!(defined(&mut h, "macro.other"));
}
