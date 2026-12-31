// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::time::Duration;

use mlua::{Lua, Table};
use ned_base::budget;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::barrier;

use crate::{require, sampler};

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn spans(lua: &Lua) -> mlua::Result<Table> {
    let spans = lua.create_table()?;
    for span in budget::report().spans {
        let entry = lua.create_table_with_capacity(0, 5)?;
        entry.set("count", span.count)?;
        entry.set("over_budget", span.over_budget)?;
        entry.set("p50_ms", ms(span.p50))?;
        entry.set("p99_ms", ms(span.p99))?;
        entry.set("max_ms", ms(span.max))?;
        spans.set(span.id.name(), entry)?;
    }
    Ok(spans)
}

fn core(lua: &Lua) -> mlua::Result<Table> {
    let door = super::core(lua)?;
    let (stats, stalls) = (door.stats(), door.stalls());
    let core = lua.create_table()?;
    core.set("turns", stats.turns())?;
    core.set("wakeups", stats.wakeups())?;
    core.set("inputs", stats.inputs())?;
    core.set("worst_batch_ms", ms(stalls.worst_batch()))?;
    core.set("worst_apply_ms", ms(stalls.worst_apply()))?;
    core.set("worst_poll_ms", ms(stalls.worst_poll()))?;
    core.set("stall_count", stalls.stall_count())?;
    let list = lua.create_table()?;
    for stall in stalls.stalls() {
        let entry = lua.create_table_with_capacity(0, 3)?;
        entry.set("what", &*stall.what)?;
        entry.set("took_ms", ms(stall.took))?;
        entry.set("limit_ms", ms(stall.limit))?;
        list.push(entry)?;
    }
    core.set("stalls", list)?;
    Ok(core)
}

fn barrier_waits(lua: &Lua) -> mlua::Result<Table> {
    let counters = super::update(lua, |cx, _| barrier::stats(cx.editor()))?;
    super::syntax::barrier_table(lua, &counters)
}

fn vm(lua: &Lua) -> mlua::Result<Table> {
    let vm = lua.create_table()?;
    vm.set("heap_kib", lua.used_memory() as f64 / 1024.0)?;
    vm.set("modules_cached", require::cached(lua))?;
    vm.set("module_fills", require::fills(lua))?;
    vm.set("slow", sampler::slow_table(lua)?)?;
    Ok(vm)
}

fn report(lua: &Lua, (): ()) -> mlua::Result<Table> {
    let report = lua.create_table()?;
    report.set("spans", spans(lua)?)?;
    report.set("core", core(lua)?)?;
    report.set("barrier", barrier_waits(lua)?)?;
    report.set("lua", vm(lua)?)?;
    Ok(report)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "perf", |vm| {
        vm.namespace("perf")?
            .set("report", vm.lua().create_function(report)?)
    })
}
