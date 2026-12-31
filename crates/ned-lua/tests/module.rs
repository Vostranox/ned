// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use ned_app::headless::{Harness, HarnessOpts};
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::value::Value;
use ned_lua::mlua::{Lua, Table};
use ned_lua::{LuaModule, Vm, module};

struct Probe(&'static str);

impl LuaModule for Probe {
    fn name(&self) -> &'static str {
        self.0
    }

    fn build(&self, lua: &Lua, table: &Table) -> ned_lua::mlua::Result<()> {
        table.set("answer", 21)?;
        table.set("double", lua.create_function(|_, n: i64| Ok(n * 2))?)
    }

    fn stubs(&self) -> &'static str {
        "---@class ned.probe"
    }
}

fn register(h: &Harness, probe: Probe) -> Result<(), RegisterError> {
    h.core()
        .update(|cx| {
            let unit = cx.editor().units.open("probe");
            module::register(&mut Registrar::new(cx.editor(), unit, OwnerClass::Base), probe)
        })
        .expect("the core is not borrowed")
}

#[test]
fn a_registered_module_is_a_namespace_and_listed() {
    let h = Harness::new(HarnessOpts::default()).expect("the harness starts");
    register(&h, Probe("probe")).expect("the module registers");
    let core = h.core();
    let vm = Vm::of(core).expect("the editor has a VM");
    let value = vm
        .eval(core, "probe.lua", "return ned.probe.double(ned.probe.answer)")
        .expect("the namespace runs");
    assert_eq!(value, Value::Int(42));
    let listed = core
        .read(|r| {
            module::modules(r.editor())
                .filter(|m| m.name() == "probe")
                .map(|m| (m.name(), m.stubs()))
                .collect::<Vec<_>>()
        })
        .expect("the core is not borrowed");
    assert_eq!(listed, [("probe", "---@class ned.probe")]);
    for taken in ["probe", "buffer"] {
        match register(&h, Probe(taken)) {
            Err(RegisterError::Duplicate { name, .. }) => assert_eq!(&*name, format!("ned.{taken}")),
            other => panic!("ned.{taken} was not refused: {other:?}"),
        }
    }
}

#[test]
fn rolling_back_a_module_releases_only_its_own_table() {
    let h = Harness::new(HarnessOpts::default()).expect("the harness starts");
    for replaced in [false, true] {
        let unit = h
            .core()
            .update(|cx| {
                let unit = cx.editor().units.open("probe");
                module::register(
                    &mut Registrar::new(cx.editor(), unit, OwnerClass::Base),
                    Probe("probe"),
                )
                .expect("register");
                unit
            })
            .expect("editor");
        let vm = Vm::of(h.core()).expect("VM");
        if replaced {
            vm.eval(h.core(), "test", "ned.probe = { answer = 9 }")
                .expect("replace");
        }
        h.core()
            .update(|cx| ned_core::unit::rollback(cx, unit))
            .expect("rollback");
        assert_eq!(
            vm.eval(h.core(), "test", "return ned.probe and ned.probe.answer")
                .expect("read"),
            if replaced { Value::Int(9) } else { Value::Nil }
        );
    }
}
