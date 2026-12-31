// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::rc::Rc;

use common::TestCore;
use ned_base::{SubId, UnitId};
use ned_core::cx::Cx;
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::value::{Callback, Value};

fn subscription() -> Subscription {
    Subscription {
        id: SubId::default(),
        kind: EventKind::BufferSaved,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(|_: &mut Cx<'_>, _: &[Value]| Ok(Value::Nil))),
        owner: UnitId::default(),
    }
}

/// Runs the inverses of `unit`, newest first, as a failing load unit does.
fn roll_back(cx: &mut Cx<'_>, unit: UnitId) {
    for inverse in cx.editor().units.take_inverses(unit) {
        inverse(cx);
    }
}

#[test]
fn unloading_a_replaced_kind_or_extension_in_either_order() {
    use ned_core::buffer::kind::BufferKindDef;
    for oldest_first in [false, true] {
        common::update(&TestCore::new(), |cx| {
            let [a, b] = ["one", "two"].map(|s| cx.editor().units.open(s));
            cx.editor().ext.insert(0_i32);
            for (unit, number) in [(a, 1), (b, 2)] {
                let mut reg = Registrar::new(cx.editor(), unit, OwnerClass::User);
                reg.buffer_kind(BufferKindDef {
                    name: "test".into(),
                    kill_query: (unit == b).then(|| subscription().callback),
                });
                reg.extension(number);
            }
            let kind = |cx: &mut Cx<'_>| {
                cx.editor()
                    .reg
                    .buffer_kinds
                    .iter()
                    .find(|k| &*k.name == "test")
                    .map(|k| k.kill_query.is_some())
            };
            roll_back(cx, if oldest_first { a } else { b });
            assert_eq!(kind(cx), Some(oldest_first));
            assert_eq!(
                cx.editor().ext.get::<i32>().copied(),
                Some(if oldest_first { 2 } else { 1 })
            );
            roll_back(cx, if oldest_first { b } else { a });
            assert_eq!(kind(cx), None);
            assert_eq!(cx.editor().ext.get::<i32>(), Some(&0));
        });
    }
}

#[test]
fn unloading_the_middle_definition_restores_the_first_live_command() {
    common::update(&TestCore::new(), |cx| {
        let [a, b, c] = ["first", "middle", "last"].map(|s| cx.editor().units.open(s));
        let name = "test.redefined";
        for unit in [a, b, c] {
            Registrar::new(cx.editor(), unit, OwnerClass::User)
                .command_replacing(command(name), |_| true)
                .expect("install");
        }
        roll_back(cx, b);
        roll_back(cx, c);
        let commands = &cx.editor().reg.commands;
        let id = commands.id(name).expect("id");
        assert_eq!(commands.get(id).expect("command").owner, a);
    });
}

#[test]
fn unloading_language_redefinitions_in_either_order_keeps_modes_with_the_live_definition() {
    use ned_core::syntax::languages::{self, DefineExtras};
    fn width(cx: &mut Cx<'_>) -> Option<Value> {
        let ed = cx.editor();
        let option = ed.reg.options.id("indent.width").expect("indent.width");
        let mode = ed
            .reg
            .modes
            .id("c")
            .and_then(|id| ed.reg.modes.get(id))
            .expect("C's mode");
        mode.options
            .iter()
            .find(|(o, _)| *o == option)
            .map(|(_, v)| v.clone())
    }
    for first_out in [0, 1] {
        common::update(&TestCore::new(), |cx| {
            let original = width(cx);
            let units = ["two", "eight"].map(|s| cx.editor().units.open(s));
            for (unit, offset) in units.into_iter().zip([2, 8]) {
                let ed = cx.editor();
                let extras = DefineExtras {
                    inherit: Some("c".into()),
                    offset: Some(offset),
                    ..DefineExtras::default()
                };
                let (registry, id) =
                    languages::define(languages::languages(ed), "c", "", &extras).expect("C");
                languages::install_definition(&mut Registrar::new(ed, unit, OwnerClass::User), registry, id);
            }
            assert_eq!(width(cx), Some(Value::Int(8)));
            roll_back(cx, units[first_out]);
            let left = [8, 2][first_out];
            assert_eq!(
                width(cx),
                Some(Value::Int(left)),
                "unloading unit {first_out} first"
            );
            roll_back(cx, units[1 - first_out]);
            assert_eq!(width(cx), original);
        });
    }
}

fn command(name: &str) -> ned_core::command::CommandDef {
    ned_core::command::CommandDef::anywhere(
        name,
        "A test command.",
        ned_core::command::Handler::Sync(|_, _, _| Ok(())),
    )
}

#[test]
fn a_replacing_definition_takes_the_users_commands_only_and_gives_them_back() {
    let t = TestCore::new();
    t.core
        .update(|cx| {
            let user = |owner: UnitId| move |unit: UnitId| unit == owner;
            let first = cx.editor().units.open("init.lua");
            let id = Registrar::new(cx.editor(), first, OwnerClass::User)
                .command(command("user.hello"))
                .expect("defined");
            let again = cx.editor().units.open("[M-:] again");
            let mut reg = Registrar::new(cx.editor(), again, OwnerClass::User);
            assert!(
                matches!(
                    reg.command(command("user.hello")),
                    Err(RegisterError::Duplicate { .. })
                ),
                "a plain definition is refused"
            );
            assert_eq!(
                reg.command_replacing(command("user.hello"), user(first)),
                Ok(id),
                "an evaluation takes the user's command over, its id kept"
            );
            assert!(
                matches!(
                    reg.command_replacing(command("user.hello"), user(again)),
                    Err(RegisterError::Duplicate { .. })
                ),
                "a unit does not define a command twice"
            );
            assert!(
                matches!(
                    reg.command_replacing(command("jobs.list"), |_| false),
                    Err(RegisterError::Duplicate { .. })
                ),
                "a command of a unit that is not the user's stays refused"
            );
            let owner = |cx: &mut Cx<'_>| cx.editor().reg.commands.get(id).map(|c| c.owner);
            assert_eq!(owner(cx), Some(again));
            roll_back(cx, again);
            assert_eq!(
                owner(cx),
                Some(first),
                "rolled back: the replaced definition is back"
            );
            let third = cx.editor().units.open("[M-:] third");
            Registrar::new(cx.editor(), third, OwnerClass::User)
                .command_replacing(command("user.hello"), user(first))
                .expect("replaced");
            roll_back(cx, first);
            assert_eq!(
                owner(cx),
                Some(third),
                "the replaced unit's rollback leaves the replacement"
            );
            roll_back(cx, third);
            let gone = cx.editor().reg.commands.get(id).expect("the id stays");
            assert!(
                gone.flags.contains(ned_core::command::CmdFlags::PLACEHOLDER),
                "with both units gone the command is gone"
            );
        })
        .expect("the editor is free");
}
