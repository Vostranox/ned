// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use common::TestCore;
use ned_base::CommandId;
use ned_core::command::args::Args;
use ned_core::command::{CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::Cx;
use ned_core::keymap::describe::where_is;
use ned_core::keymap::{Binding, map};
use ned_core::registry::{OwnerClass, Registrar};

fn noop(_cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    Ok(())
}

fn id(t: &TestCore, name: &str) -> CommandId {
    t.core
        .read(|r| r.editor().reg.commands.id(name))
        .expect("free")
        .expect("defined")
}

fn placed(t: &TestCore, command: &str) -> Vec<String> {
    let (view, command) = (t.window(), id(t, command));
    t.core
        .read(|r| {
            where_is(r, &t.core, view, command)
                .placements
                .into_iter()
                .map(|p| p.keys.to_string())
                .collect()
        })
        .expect("free")
}

#[test]
fn where_is_lists_every_path_to_a_command_that_runs_it_now() {
    let t = TestCore::new();
    let map = common::update(&t, |cx| {
        let ed = cx.editor();
        let unit = ed.units.open("describe");
        let mut reg = Registrar::new(ed, unit, OwnerClass::Base);
        for name in ["t.find", "t.shadowed", "t.next", "t.vundo_next"] {
            reg.command(CommandDef::anywhere(name, "A test command.", Handler::Sync(noop)))
                .expect("a command");
        }
        reg.keymap("leader")
    });
    let rows = [
        ("leader", "f", Binding::command("t.find")),
        ("global", "C-x C-o", Binding::Prefix(map)),
        ("plain", "<f8>", Binding::Prefix(map)),
        ("global", "C-c f", Binding::command("t.find")),
        ("plain", "C-c f", Binding::command("t.shadowed")),
        ("global", "C-n", Binding::command("t.next")),
        ("plain", "<remap> <t.next>", Binding::command("t.vundo_next")),
    ];
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("rows");
            for (map_name, keys, binding) in rows {
                map::bind(
                    &mut Registrar::new(&mut *ed, unit, OwnerClass::Base),
                    map_name,
                    keys,
                    binding,
                )
                .expect("a binding");
            }
        })
        .expect("free");
    assert_eq!(
        placed(&t, "t.find"),
        ["<f8> f", "C-x C-o f"],
        "both paths to the leader; C-c f runs t.shadowed"
    );
    assert_eq!(placed(&t, "t.vundo_next"), ["C-n"], "through the remap");
    assert!(placed(&t, "t.next").is_empty(), "C-n is remapped away from it");
}
