// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Sample slow Lua calls once per busy period. The sampler thread requests a traceback
//! through the interrupt hook so only the core thread touches Lua.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::thread::Thread;
use std::time::Duration;

use mlua::{Lua, Table};
use ned_base::{BufferId, InterruptState, Role, ViewId, spawn_named};
use ned_core::command::def::CmdError;
use ned_core::cx::Cx;
use ned_core::option::{OptValue, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;

use crate::interrupt;
use crate::vm::Vm;

ned_core::declare_options! {
    /// Log a Lua traceback if Lua is running after the core has been busy for this many milliseconds.
    /// Set to 0 to turn the sampler off. Negative values become 0.
    pub TRACE_MS: u64 = "perf.trace_ms", default 50, scopes GLOBAL, flags SAFE | PERSIST | CLAMP_MIN,
        apply apply_trace_ms;
    /// In debug builds, warn when an outermost Lua callback runs longer than this many milliseconds.
    /// This covers hooks, commands and task steps. Set to 0 to turn the warning off. Negative values become 0.
    pub WARN_MS: u64 = "perf.warn_ms", default 4, scopes GLOBAL, flags SAFE | PERSIST | CLAMP_MIN,
        apply apply_warn_ms;
}

pub const KEEP_SLOW: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slow {
    pub what: Arc<str>,
    pub traceback: Arc<str>,
}

#[derive(Debug, Default)]
struct Caught {
    slow: RefCell<VecDeque<Slow>>,
}

/// Dropping the watch stops sampling this editor.
#[derive(Debug)]
pub(crate) struct Watching {
    trace_us: Arc<AtomicU64>,
}

impl Watching {
    pub(crate) fn set(&self, after: Duration) {
        let us = u64::try_from(after.as_micros()).unwrap_or(u64::MAX);
        if self.trace_us.swap(us, Ordering::SeqCst) != us
            && let Some(sampler) = sampler()
        {
            sampler.thread.unpark();
        }
    }
}

struct Watched {
    interrupt: Weak<InterruptState>,
    trace_us: Weak<AtomicU64>,
    /// The busy period last sampled: one traceback per period.
    sampled: u64,
}

impl Watched {
    fn enabled(&self) -> Option<(Arc<InterruptState>, Duration)> {
        let after = Duration::from_micros(self.trace_us.upgrade()?.load(Ordering::SeqCst));
        if after.is_zero() {
            return None;
        }
        Some((self.interrupt.upgrade()?, after))
    }
}

struct Sampler {
    watched: Mutex<Vec<Watched>>,
    thread: Thread,
}

fn sampler() -> Option<&'static Sampler> {
    static SAMPLER: OnceLock<Option<Sampler>> = OnceLock::new();
    SAMPLER
        .get_or_init(|| {
            match spawn_named("ned-sample".to_owned(), Role::Watch, serve) {
                Ok(handle) => Some(Sampler {
                    watched: Mutex::new(Vec::new()),
                    thread: handle.thread().clone(),
                }),
                Err(err) => {
                    tracing::warn!(target: "ned_lua", "cannot start ned-sample: {err}; no slow-Lua tracebacks");
                    None
                }
            }
        })
        .as_ref()
}

/// Returns `None` if the sampler could not start or the interrupt state already has a watcher.
pub(crate) fn watch(interrupt: &Arc<InterruptState>, after: Duration) -> Option<Watching> {
    let sampler = sampler()?;
    if !interrupt.watch_busy(sampler.thread.clone()) {
        return None;
    }
    let watching = Watching {
        trace_us: Arc::new(AtomicU64::new(0)),
    };
    watching.set(after);
    sampler
        .watched
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Watched {
            interrupt: Arc::downgrade(interrupt),
            trace_us: Arc::downgrade(&watching.trace_us),
            sampled: 0,
        });
    // The parked sampler hasn't registered its wait with this state yet.
    sampler.thread.unpark();
    Some(watching)
}

pub(crate) fn trace_after(ed: &ned_core::Editor) -> Duration {
    Duration::from_millis(opt(ed, TRACE_MS, BufferId::default(), ViewId::default()))
}

pub(crate) fn warn_after(ed: &ned_core::Editor) -> Duration {
    Duration::from_millis(opt(ed, WARN_MS, BufferId::default(), ViewId::default()))
}

fn millis(args: &[Value]) -> Duration {
    Duration::from_millis(args.first().and_then(u64::from_value).unwrap_or(0))
}

fn apply_trace_ms(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(vm) = cx.editor().ext.get::<Vm>() {
        vm.shared().running.set_trace_after(millis(args));
    }
    Ok(Value::Nil)
}

fn apply_warn_ms(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(vm) = cx.editor().ext.get::<Vm>() {
        vm.shared().running.set_warn_after(millis(args));
    }
    Ok(Value::Nil)
}

#[expect(
    clippy::disallowed_methods,
    reason = "ned-sample is a dedicated thread whose job is to wait for busy periods"
)]
fn serve() {
    loop {
        let Some(sampler) = sampler() else {
            return;
        };
        match sample(sampler) {
            Some(nap) => std::thread::park_timeout(nap),
            None => wait_for_busy(sampler),
        }
    }
}

/// Use the shortest interval among busy cores. With none busy, the sampler needs no timer.
fn sample(sampler: &Sampler) -> Option<Duration> {
    let mut nap: Option<Duration> = None;
    let mut watched = sampler.watched.lock().unwrap_or_else(PoisonError::into_inner);
    watched.retain(|w| w.interrupt.strong_count() > 0 && w.trace_us.strong_count() > 0);
    for w in watched.iter_mut() {
        let Some((interrupt, after)) = w.enabled() else {
            continue;
        };
        let epoch = interrupt.busy_epoch();
        let Some(busy_for) = interrupt.busy_for() else {
            continue;
        };
        if busy_for >= after && w.sampled != epoch && interrupt.busy_epoch() == epoch {
            interrupt.request_traceback_for(epoch);
            w.sampled = epoch;
        }
        let quarter = (after / 4).max(Duration::from_millis(1));
        nap = Some(nap.map_or(quarter, |n| n.min(quarter)));
    }
    nap
}

/// Set the wait flags before checking for idle cores to avoid losing a wake-up.
#[expect(
    clippy::disallowed_methods,
    reason = "ned-sample is a dedicated thread whose job is to wait for busy periods"
)]
fn wait_for_busy(sampler: &Sampler) {
    let states: Vec<Arc<InterruptState>> = sampler
        .watched
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(|w| w.enabled().map(|(state, _)| state))
        .collect();
    for state in &states {
        state.set_watcher_waits(true);
    }
    if states.iter().all(|state| !state.is_busy()) {
        std::thread::park();
    }
    for state in &states {
        state.set_watcher_waits(false);
    }
}

fn caught(lua: &Lua) -> mlua::Result<Rc<Caught>> {
    lua.app_data_ref::<Rc<Caught>>()
        .map(|c| Rc::clone(&c))
        .ok_or_else(|| mlua::Error::runtime("the sampler is not installed"))
}

pub(crate) fn slow_table(lua: &Lua) -> mlua::Result<Table> {
    let list = lua.create_table()?;
    if let Ok(caught) = caught(lua) {
        for slow in caught.slow.borrow().iter() {
            let entry = lua.create_table_with_capacity(0, 2)?;
            entry.set("what", &*slow.what)?;
            entry.set("traceback", &*slow.traceback)?;
            list.push(entry)?;
        }
    }
    Ok(list)
}

// The hook must capture the attribution before a later entry can change it.
thread_local! {
    static UNIT: RefCell<Option<Arc<str>>> = const { RefCell::new(None) };
    static LIMIT: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

pub(crate) fn set_limit(after: Duration) {
    LIMIT.set(after);
}

pub(crate) struct Sample {
    unit: Option<Arc<str>>,
    limit: Duration,
    pub(crate) traceback: String,
}

pub(crate) fn capture(traceback: String) -> Sample {
    Sample {
        unit: UNIT.with_borrow(Clone::clone),
        limit: LIMIT.get(),
        traceback,
    }
}

pub(crate) fn running_unit(name: &str) -> UnitGuard {
    UnitGuard(UNIT.replace(Some(Arc::from(name))))
}

pub(crate) struct UnitGuard(Option<Arc<str>>);

impl Drop for UnitGuard {
    fn drop(&mut self) {
        UNIT.set(self.0.take());
    }
}

/// Skip the prelude's task runner and prefer the function's definition over its call site.
fn outermost_function(traceback: &str) -> Option<&str> {
    traceback
        .lines()
        .rev()
        .map(str::trim)
        .filter_map(frame_function)
        .find(|location| {
            let file = location.rsplit_once(':').map_or(*location, |(file, _)| file);
            crate::embed::source(file).is_none()
        })
}

fn frame_function(line: &str) -> Option<&str> {
    if line.is_empty() || line.starts_with("[C]") || line.starts_with('(') || line == "stack traceback:" {
        return None;
    }
    match line.rsplit_once("in function <") {
        Some((_, rest)) => rest.strip_suffix('>'),
        None => line.split(": ").next(),
    }
}

fn collect(cx: &mut Cx<'_>) {
    let Some(caught) = cx.editor().ext.get::<Vm>().and_then(|vm| caught(vm.lua()).ok()) else {
        return;
    };
    let Some(Sample {
        unit,
        limit,
        traceback,
    }) = interrupt::take_sample()
    else {
        return;
    };
    let what =
        unit.unwrap_or_else(|| outermost_function(&traceback).map_or_else(|| Arc::from("Lua"), Arc::from));
    let limit = limit.as_millis();
    tracing::warn!(target: "ned_lua", "{what} ran Lua for more than {limit} ms:\n{traceback}");
    let mut slow = caught.slow.borrow_mut();
    if slow.len() == KEEP_SLOW {
        slow.pop_front();
    }
    slow.push_back(Slow {
        what,
        traceback: Arc::from(traceback),
    });
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    crate::api::install_with(reg, "perf", |vm| {
        vm.lua().set_app_data(Rc::new(Caught::default()));
        Ok(())
    })?;
    reg.background("lua.sampler", collect);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabling_a_busy_watch_allows_parking_and_enabling_it_wakes_sampling() {
        let interrupt = Arc::new(InterruptState::default());
        let _busy = interrupt.busy();
        let trace_us = Arc::new(AtomicU64::new(0));
        let watch = Watched {
            interrupt: Arc::downgrade(&interrupt),
            trace_us: Arc::downgrade(&trace_us),
            sampled: 0,
        };
        let sampler = Sampler {
            watched: Mutex::new(vec![watch]),
            thread: std::thread::current(),
        };
        assert_eq!(sample(&sampler), None);
        assert!(sampler.watched.lock().expect("watch")[0].enabled().is_none());
        let watching = Watching { trace_us };
        watching.set(Duration::from_millis(4));
        assert_eq!(sample(&sampler), Some(Duration::from_millis(1)));
    }
}
