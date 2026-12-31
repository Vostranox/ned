// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Arm the interrupt hook on demand. A permanent count hook more than doubles loop time.
//! PUC Lua keeps hooks per coroutine, so every resume, wrap and close must publish the
//! running state. Keep the hook armed until the outermost return so `pcall` cannot
//! swallow the interrupt.

#![allow(
    unsafe_code,
    reason = "the stop hook uses Lua's C API and the signal routine reads a raw context pointer"
)]

use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::c_void;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use mlua::{Function, Lua, MultiValue, Table, Thread, ffi};
use ned_base::budget::monotonic_us;
use ned_base::{CancelToken, InterruptState, Role, spawn_named};
use ned_core::AsyncCx;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{ScriptError, SourceLoc};
use ned_platform::thread_signal::ThreadSignal;

use crate::sampler;
use crate::task::PendingCommand;
use crate::vm::Shared;

/// Its address is the registry key of a VM's table of stopped coroutines.
static STOPPED_KEY: u8 = 0;

fn stopped_key() -> *const c_void {
    std::ptr::from_ref(&STOPPED_KEY).cast()
}

/// Never freed because a signal handler or a thread suspending the core may read it at any time.
pub(crate) struct CoreArm {
    top: AtomicPtr<ffi::lua_State>,
    /// The interrupt state of the running Lua's editor; set before `top` and cleared after it.
    interrupt: AtomicPtr<InterruptState>,
    /// A hook may still be installed, even on a state other than `top`.
    armed: AtomicBool,
    trace: AtomicBool,
}

thread_local! {
    static CORE_ARM: Cell<Option<&'static CoreArm>> = const { Cell::new(None) };

    static TRACEBACK: RefCell<Option<sampler::Sample>> = const { RefCell::new(None) };
}

/// Returns the last traceback captured on this thread since the previous call.
pub fn take_traceback() -> Option<String> {
    take_sample().map(|s| s.traceback)
}

pub(crate) fn take_sample() -> Option<sampler::Sample> {
    TRACEBACK.with(|slot| slot.borrow_mut().take())
}

impl CoreArm {
    fn current() -> &'static CoreArm {
        CORE_ARM.with(|slot| {
            slot.get().unwrap_or_else(|| {
                let arm: &'static CoreArm = Box::leak(Box::new(CoreArm {
                    top: AtomicPtr::new(std::ptr::null_mut()),
                    interrupt: AtomicPtr::new(std::ptr::null_mut()),
                    armed: AtomicBool::new(false),
                    trace: AtomicBool::new(false),
                }));
                slot.set(Some(arm));
                arm
            })
        })
    }

    /// Signal handlers call this, so use only atomics.
    fn fired(&self) -> bool {
        self.interrupt_state().is_some_and(InterruptState::fired)
    }

    fn take_trace_request(&self) -> bool {
        self.interrupt_state()
            .is_some_and(InterruptState::take_trace_request)
    }

    fn hook_wanted(&self) -> bool {
        self.trace.load(Ordering::Relaxed) || self.fired()
    }

    fn interrupt_state(&self) -> Option<&InterruptState> {
        let interrupt = self.interrupt.load(Ordering::SeqCst);
        // SAFETY: the pointer is set from the `Arc` a VM keeps while its Lua runs, before `top`, and
        // cleared after `top` when that Lua stops, by the thread that is now either running this or
        // stopped while another thread runs it; so a non-null pointer refers to a live interrupt state.
        unsafe { interrupt.as_ref() }
    }

    fn arm(&self, state: *mut ffi::lua_State) {
        self.armed.store(true, Ordering::SeqCst);
        // SAFETY: `state` is a state of the VM running on this thread (the top of its running-state stack
        // or the parent being returned to), alive while it is on the stack: an entry is pushed and popped
        // by the Rust frame that runs the state and holds a reference to it. This runs on that thread or
        // while it is stopped; setting a hook is what Lua's own interpreter does from a signal handler.
        unsafe { ffi::lua_sethook(state, Some(stop_hook), ffi::LUA_MASKCOUNT, 1) };
    }

    fn disarm(&self, state: *mut ffi::lua_State) {
        if self.armed.load(Ordering::Relaxed) && self.armed.swap(false, Ordering::SeqCst) {
            // SAFETY: `state` is being popped from the running-state stack on this thread by the frame
            // that pushed it, which still holds a reference to it.
            unsafe { ffi::lua_sethook(state, None, 0, 0) };
        }
    }

    /// Must be async-signal-safe. Consume traceback requests even if no Lua is running,
    /// or the sample could capture unrelated work.
    fn arm_if_wanted(&self) {
        let traced = self.take_trace_request();
        let top = self.top.load(Ordering::SeqCst);
        if top.is_null() {
            return;
        }
        if traced {
            self.trace.store(true, Ordering::SeqCst);
        }
        if self.hook_wanted() {
            self.arm(top);
        }
    }
}

/// Runs on the core thread or while that thread is suspended.
fn arm_routine(context: usize) {
    // SAFETY: `Running::attach` registers the address of a leaked `CoreArm` as the context.
    let arm = unsafe { &*(context as *const CoreArm) };
    arm.arm_if_wanted();
}

unsafe extern "C-unwind" fn stop_hook(state: *mut ffi::lua_State, _debug: *mut ffi::lua_Debug) {
    let arm = CORE_ARM.with(Cell::get);
    if arm.is_some_and(CoreArm::fired) {
        // SAFETY: the interpreter calls this hook on `state`, between instructions.
        unsafe { record_stopped(state) };
        // SAFETY: as above; raising unwinds to the innermost protected call, past this frame, which holds
        // nothing that needs dropping.
        unsafe { ffi::luaL_error(state, c"interrupted".as_ptr()) };
        return;
    }
    if arm.is_some_and(|arm| arm.trace.swap(false, Ordering::SeqCst)) {
        // SAFETY: as above.
        let traceback = unsafe { copy_traceback(state) };
        // The hook must never panic on a borrow conflict.
        TRACEBACK.with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut() {
                *slot = traceback.map(sampler::capture);
            }
        });
    }
    // SAFETY: removes this hook from the state that runs it.
    unsafe { ffi::lua_sethook(state, None, 0, 0) };
}

/// Allocates without running Lua code.
///
/// # Safety
///
/// The caller must be a hook running on `state` in a ned VM. This uses one of the
/// hook's `LUA_MINSTACK` free slots.
unsafe fn copy_traceback(state: *mut ffi::lua_State) -> Option<String> {
    // SAFETY: the caller's contract; the traceback string is popped again below, after it was copied.
    unsafe {
        ffi::luaL_traceback(state, state, std::ptr::null(), 0);
        let mut len = 0;
        let text = ffi::lua_tolstring(state, -1, &mut len);
        let copied = (!text.is_null()).then(|| {
            let bytes = std::slice::from_raw_parts(text.cast::<u8>(), len);
            String::from_utf8_lossy(bytes).into_owned()
        });
        ffi::lua_pop(state, 1);
        copied
    }
}

/// The prelude must never close a stopped coroutine. An error raised in a hook can
/// leave `allowhook` cleared, making even `__close` uninterruptible.
///
/// # Safety
///
/// The caller must be a hook running on `state` in a ned VM. This uses three of the
/// hook's `LUA_MINSTACK` free slots.
unsafe fn record_stopped(state: *mut ffi::lua_State) {
    // SAFETY: the caller's contract; every push below is popped again, by `lua_rawset` or `lua_pop`.
    unsafe {
        if ffi::lua_rawgetp(state, ffi::LUA_REGISTRYINDEX, stopped_key()) == ffi::LUA_TTABLE {
            if ffi::lua_pushthread(state) == 0 {
                ffi::lua_pushboolean(state, 1);
                ffi::lua_rawset(state, -3);
            } else {
                ffi::lua_pop(state, 1);
            }
        }
        ffi::lua_pop(state, 1);
    }
}

/// Weak keys let stopped coroutines be collected. The hook and prelude share this table.
fn stopped_table(lua: &Lua) -> mlua::Result<Table> {
    let stopped = lua.create_table()?;
    let weak_keys = lua.create_table()?;
    weak_keys.raw_set("__mode", "k")?;
    stopped.set_metatable(Some(weak_keys))?;
    // SAFETY: `exec_raw` pushes the table and runs the closure in protected mode; `lua_rawsetp` pops it.
    unsafe {
        lua.exec_raw::<()>(&stopped, |state| {
            ffi::lua_rawsetp(state, ffi::LUA_REGISTRYINDEX, stopped_key());
        })?;
    }
    Ok(stopped)
}

#[derive(Clone, Debug)]
pub(crate) enum EntryKind {
    Sync,
    Task(CancelToken, Weak<PendingCommand>),
    Nested,
}

struct Entry {
    state: *mut ffi::lua_State,
    kind: EntryKind,
    door: Option<AsyncCx>,
}

pub(crate) struct TaskCtx {
    pub(crate) cancel: CancelToken,
    pub(crate) command: Weak<PendingCommand>,
    pub(crate) core: AsyncCx,
}

pub(crate) struct Running {
    entries: RefCell<Vec<Entry>>,
    arm: &'static CoreArm,
    interrupt: OnceCell<Arc<InterruptState>>,
    /// When the outermost frame last returned after an interrupt (`monotonic_us`).
    interrupted_at: Cell<Option<u64>>,
    watching: OnceCell<sampler::Watching>,
    /// `perf.trace_ms` until the sampler watches.
    trace_after: Cell<Option<Duration>>,
    warn_after: Cell<Duration>,
    outermost: RefCell<Option<(Instant, SourceLoc)>>,
}

impl Running {
    pub(crate) fn new() -> Self {
        Self {
            entries: RefCell::new(Vec::new()),
            arm: CoreArm::current(),
            interrupt: OnceCell::new(),
            interrupted_at: Cell::new(None),
            watching: OnceCell::new(),
            trace_after: Cell::new(None),
            warn_after: Cell::new(Duration::ZERO),
            outermost: RefCell::new(None),
        }
    }

    pub(crate) fn set_trace_after(&self, after: Duration) {
        self.trace_after.set(Some(after));
        sampler::set_limit(after);
        if let Some(watching) = self.watching.get() {
            watching.set(after);
        }
    }

    pub(crate) fn set_warn_after(&self, after: Duration) {
        self.warn_after.set(after);
    }

    /// The guard must live exactly as long as `state` runs. Pass `None` for load units and
    /// evaluations to exclude them from debug callback timing.
    pub(crate) fn enter(
        &self,
        state: *mut ffi::lua_State,
        kind: EntryKind,
        door: Option<&AsyncCx>,
        what: Option<&SourceLoc>,
    ) -> LuaGuard<'_> {
        if let Some(core) = door {
            self.attach(core);
        }
        sampler::set_limit(self.trace_after.get().unwrap_or_default());
        let depth = self.push(Entry {
            state,
            kind,
            door: door.cloned(),
        });
        if cfg!(debug_assertions)
            && depth == 1
            && let Some(what) = what
        {
            self.outermost.replace(Some((Instant::now(), what.clone())));
        }
        LuaGuard {
            running: self,
            depth: depth - 1,
        }
    }

    pub(crate) fn door(&self) -> Option<AsyncCx> {
        self.entries.borrow().iter().rev().find_map(|e| e.door.clone())
    }

    /// Nested coroutines inherit the task. A synchronous Rust entry blocks that inheritance.
    pub(crate) fn task(&self) -> Option<TaskCtx> {
        let entries = self.entries.borrow();
        let entry = entries
            .iter()
            .rev()
            .find(|e| !matches!(e.kind, EntryKind::Nested))?;
        match &entry.kind {
            EntryKind::Task(cancel, command) => Some(TaskCtx {
                command: command.clone(),
                cancel: cancel.clone(),
                core: entry.door.clone()?,
            }),
            EntryKind::Sync | EntryKind::Nested => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn depth(&self) -> usize {
        self.entries.borrow().len()
    }

    pub(crate) fn interrupted_at_us(&self) -> Option<u64> {
        self.interrupted_at.get()
    }

    fn attach(&self, core: &AsyncCx) {
        if self.interrupt.get().is_some() {
            return;
        }
        let interrupt = Arc::clone(&core.services().interrupt);
        // Set first: the warning below runs an update, whose deferred calls may enter Lua again.
        let _ = self.interrupt.set(Arc::clone(&interrupt));
        let (trace, warn) = core
            .read(|r| (sampler::trace_after(r.editor()), sampler::warn_after(r.editor())))
            .unwrap_or((Duration::ZERO, Duration::ZERO));
        // An applier that ran before this first entry set the limits already.
        let trace = self.trace_after.take().unwrap_or(trace);
        self.trace_after.set(Some(trace));
        if let Some(watching) = sampler::watch(&interrupt, trace) {
            let _ = self.watching.set(watching);
        }
        self.warn_after.set(warn);
        match ThreadSignal::current(arm_routine, std::ptr::from_ref(self.arm) as usize) {
            Ok(signal) => {
                if !interrupt.install_signal(Box::new(move || signal.raise())) {
                    tracing::warn!(target: "ned_lua", "an interrupt signal was already installed");
                }
            }
            Err(unavailable) => {
                tracing::warn!(target: "ned_lua", "{unavailable}");
                let warned = core.update(|cx| cx.editor().message(format!("[ned][warning] {unavailable}")));
                if let Err(err) = warned {
                    tracing::warn!(target: "ned_lua", "{err}");
                }
            }
        }
    }

    fn push(&self, entry: Entry) -> usize {
        let state = entry.state;
        let depth = {
            let mut entries = self.entries.borrow_mut();
            entries.push(entry);
            entries.len()
        };
        if depth == 1 {
            let interrupt = self
                .interrupt
                .get()
                .map_or(std::ptr::null_mut(), |i| Arc::as_ptr(i).cast_mut());
            self.arm.interrupt.store(interrupt, Ordering::SeqCst);
        }
        self.arm.top.store(state, Ordering::SeqCst);
        // A pending interrupt or traceback must follow Lua into a resumed coroutine.
        if self.arm.hook_wanted() {
            self.arm.arm(state);
        }
        depth
    }

    /// Arm each parent on return so an interrupt unwinds through nested coroutines.
    fn pop_to(&self, depth: usize) {
        loop {
            let (left, parent) = {
                let mut entries = self.entries.borrow_mut();
                if entries.len() <= depth {
                    return;
                }
                let left = entries.pop();
                (left, entries.last().map(|e| e.state))
            };
            let Some(left) = left else {
                return;
            };
            self.arm.disarm(left.state);
            match parent {
                Some(parent) => {
                    self.arm.top.store(parent, Ordering::SeqCst);
                    if self.arm.hook_wanted() {
                        self.arm.arm(parent);
                    }
                }
                None => self.left_outermost(),
            }
            // The door is dropped outside the stack's borrow.
            drop(left);
        }
    }

    /// Clear pending requests before the next Lua call in the same batch.
    fn left_outermost(&self) {
        if cfg!(debug_assertions) {
            self.time_outermost();
        }
        self.arm.top.store(std::ptr::null_mut(), Ordering::SeqCst);
        self.arm.trace.store(false, Ordering::SeqCst);
        if let Some(interrupt) = self.interrupt.get()
            && interrupt.fired()
        {
            self.interrupted_at.set(Some(monotonic_us()));
            interrupt.clear_fired();
        }
        self.arm.interrupt.store(std::ptr::null_mut(), Ordering::SeqCst);
    }

    fn time_outermost(&self) {
        let Some((started, what)) = self.outermost.take() else {
            return;
        };
        let limit = self.warn_after.get();
        let ran = started.elapsed();
        if !limit.is_zero() && ran > limit {
            tracing::warn!(
                target: "ned_lua",
                "{what} ran Lua for {:.1} ms, more than perf.warn_ms ({} ms)",
                ran.as_secs_f64() * 1e3,
                limit.as_millis()
            );
        }
    }
}

#[must_use = "Lua counts as running only while the guard lives"]
pub struct LuaGuard<'a> {
    running: &'a Running,
    depth: usize,
}

impl LuaGuard<'_> {
    /// Check before dropping the guard. The outermost return clears the interrupt.
    pub fn fired(&self) -> bool {
        self.running.arm.fired()
    }
}

impl Drop for LuaGuard<'_> {
    fn drop(&mut self) {
        debug_assert!(
            std::thread::panicking() || self.running.entries.borrow().len() == self.depth + 1,
            "a running-state entry outlived the frame that pushed it"
        );
        self.running.pop_to(self.depth);
    }
}

impl std::fmt::Debug for LuaGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LuaGuard").field("depth", &self.depth).finish()
    }
}

/// Keep `co` alive and bracket its resume or close in Rust. No Lua instruction of the
/// resumer may run before the pop, or an interrupt could skip it.
pub(crate) fn internals(lua: &Lua, ned: &Table, shared: &Rc<Shared>) -> mlua::Result<Table> {
    let tracking = Rc::clone(shared);
    let stopped = stopped_table(lua)?;
    let errors = stopped.clone();
    ned.set(
        "__run_on",
        lua.create_function(move |_, (co, f, args): (Thread, Function, MultiValue)| {
            let running = tracking.running.enter(co.state(), EntryKind::Nested, None, None);
            let result = f.call::<MultiValue>(args);
            // A later close must return the original error even if the binding changes meanwhile.
            if running.fired()
                && matches!(
                    errors.raw_get::<mlua::Value>(co.clone())?,
                    mlua::Value::Boolean(true)
                )
                && let Some(core) = tracking.running.door()
            {
                errors.raw_set(
                    co,
                    ScriptError::Interrupted(core.interrupt_key().to_string()).to_string(),
                )?;
            }
            result
        })?,
    )?;
    Ok(stopped)
}

/// After drop, this deadline cannot interrupt a subsequent load unit.
#[derive(Debug)]
pub(crate) struct Watch {
    id: u64,
    armed: Arc<Mutex<bool>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        // The watchdog fires under this lock, so a fire in progress finishes before the disarm.
        *self.armed.lock().unwrap_or_else(PoisonError::into_inner) = false;
        if let Some(watchdog) = watchdog() {
            let _ = watchdog.send(Order::Disarm(self.id));
        }
    }
}

/// Returns `None` if the watchdog cannot start or the deadline exceeds the clock's range.
pub(crate) fn watch(limit: Duration, interrupt: Arc<InterruptState>, unit: Arc<str>) -> Option<Watch> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let watchdog = watchdog()?;
    let at = Instant::now().checked_add(limit)?;
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let armed = Arc::new(Mutex::new(true));
    let _ = watchdog.send(Order::Arm(Deadline {
        id,
        at,
        interrupt,
        unit,
        armed: Arc::clone(&armed),
    }));
    Some(Watch { id, armed })
}

enum Order {
    Arm(Deadline),
    Disarm(u64),
}

struct Deadline {
    id: u64,
    at: Instant,
    interrupt: Arc<InterruptState>,
    unit: Arc<str>,
    armed: Arc<Mutex<bool>>,
}

impl Deadline {
    fn fire(&self) {
        let armed = self.armed.lock().unwrap_or_else(PoisonError::into_inner);
        if *armed {
            self.interrupt.fire_timeout(&self.unit);
        }
    }
}

/// Callers ignore send errors because the watchdog runs for the lifetime of the process.
fn watchdog() -> Option<&'static Sender<Order>> {
    static WATCHDOG: OnceLock<Option<Sender<Order>>> = OnceLock::new();
    WATCHDOG
        .get_or_init(|| {
            let (tx, rx) = crossbeam_channel::unbounded();
            match spawn_named("ned-watch".to_owned(), Role::Watch, move || serve(&rx)) {
                Ok(_) => Some(tx),
                Err(err) => {
                    tracing::error!(target: "ned_lua", "cannot start ned-watch: {err}; load units have no time limit");
                    None
                }
            }
        })
        .as_ref()
}

#[expect(
    clippy::disallowed_methods,
    reason = "ned-watch is a dedicated thread whose job is to wait for deadlines"
)]
fn serve(orders: &Receiver<Order>) {
    let mut armed: Vec<Deadline> = Vec::new();
    loop {
        let next = armed.iter().map(|deadline| deadline.at).min();
        let order = match next {
            Some(at) => match orders.recv_deadline(at) {
                Ok(order) => Some(order),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
            None => match orders.recv() {
                Ok(order) => Some(order),
                Err(_) => return,
            },
        };
        match order {
            Some(Order::Arm(deadline)) => armed.push(deadline),
            Some(Order::Disarm(id)) => armed.retain(|deadline| deadline.id != id),
            None => {
                let now = Instant::now();
                armed.retain(|deadline| {
                    let due = deadline.at <= now;
                    if due {
                        deadline.fire();
                    }
                    !due
                });
            }
        }
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
