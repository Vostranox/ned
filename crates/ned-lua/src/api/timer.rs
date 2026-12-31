// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Stopping a timer lets the current run finish. A load unit owns its timers and the
//! registrations their callbacks make while it is open.

use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use futures_util::future::{Either, select};
use mlua::{Function, Lua, MultiValue, Table, UserData, UserDataFields, UserDataMethods};
use ned_base::{CancelToken, Clock, ErrorKind};
use ned_core::command::{CommandEnd, PostInvocationHook};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::{AsyncCx, Cx};

use super::spawn::run_reported;
use super::{calling_task, field};
use crate::callable::origin_of;
use crate::error;
use crate::unit;
use crate::vm::Shared;

/// Only consecutive failures count toward stopping a repeating timer.
pub const MAX_FAILURES: u32 = 3;

pub(crate) fn millis(ms: f64) -> Option<Duration> {
    if ms.is_finite() && ms >= 0.0 {
        Duration::try_from_secs_f64(ms / 1e3).ok()
    } else {
        None
    }
}

fn after(now: Instant, ms: f64) -> Option<Instant> {
    now.checked_add(millis(ms)?)
}

fn sleep(lua: Lua, ms: f64) -> impl Future<Output = mlua::Result<()>> {
    // The future lives inside the task's coroutine. Capturing the sleep and token here keeps it
    // from holding an `AsyncCx` while it waits.
    let wait = calling_task(&lua).and_then(|task| {
        let clock = Arc::clone(&task.core.services().clock);
        let due = after(clock.now(), ms).ok_or_else(|| {
            error::raise(
                &lua,
                ErrorKind::InvalidArgument,
                format!("ned.sleep: {ms:?} is not a duration in milliseconds the clock can wait for"),
            )
        })?;
        let offer = super::command_interrupt(&task.core, &task.cancel);
        Ok((clock.sleep_until(due), task.cancel, offer))
    });
    async move {
        let (sleep, cancel, _offer) = wait?;
        let cancelled = Box::pin(async move { cancel.cancelled().await });
        match select(cancelled, sleep).await {
            Either::Left(_) => Err(error::cancelled()),
            Either::Right(_) => Ok(()),
        }
    }
}

#[derive(Default)]
struct Activity {
    last: Cell<Option<Instant>>,
    commands: Cell<u64>,
    waiting: crate::task::Waiters,
    idle_timers: RefCell<Vec<CancelToken>>,
}

impl Activity {
    fn of(lua: &Lua) -> mlua::Result<Rc<Activity>> {
        lua.app_data_ref::<Rc<Activity>>()
            .map(|a| Rc::clone(&a))
            .ok_or_else(|| mlua::Error::runtime("idle timers are not installed"))
    }

    async fn next_command(&self, seen: u64) {
        let wait = self.waiting.register();
        poll_fn(|cx| {
            if self.commands.get() != seen {
                return Poll::Ready(());
            }
            wait.pending(cx)
        })
        .await;
    }
}

impl PostInvocationHook for Activity {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        // A callback or one of its children must not rearm idle timers.
        if let Some(caller) = ended.caller
            && self
                .idle_timers
                .borrow()
                .iter()
                .any(|timer| timer.same_tree(caller))
        {
            return;
        }
        self.last.set(Some(cx.services().clock.now()));
        self.commands.set(self.commands.get().wrapping_add(1));
        self.waiting.wake();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Schedule {
    After(Duration),
    Every(Duration),
    Idle { after: Duration, once: bool },
}

impl Schedule {
    fn repeats(self) -> bool {
        !matches!(self, Schedule::After(_) | Schedule::Idle { once: true, .. })
    }
}

#[derive(Debug, Default)]
struct TimerState {
    active: Cell<bool>,
    runs: Cell<u64>,
}

struct Timer {
    cancel: CancelToken,
    state: Rc<TimerState>,
}

impl UserData for Timer {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("active", |_, this| Ok(this.state.active.get()));
        fields.add_field_method_get("runs", |_, this| Ok(this.state.runs.get()));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        let stop = |_: &Lua, this: &Timer, (): ()| {
            this.cancel.cancel();
            this.state.active.set(false);
            Ok(())
        };
        methods.add_method("stop", stop);
        methods.add_method("remove", stop);
    }
}

struct Driver {
    _child: Option<unit::Child>,
    shared: Rc<Shared>,
    core: AsyncCx,
    func: Function,
    schedule: Schedule,
    cancel: CancelToken,
    runs: CancelToken,
    state: Rc<TimerState>,
    activity: Rc<Activity>,
    name: String,
}

impl Drop for Driver {
    fn drop(&mut self) {
        if matches!(self.schedule, Schedule::Idle { .. }) {
            self.activity
                .idle_timers
                .borrow_mut()
                .retain(|t| !t.same(&self.runs));
        }
    }
}

impl Driver {
    async fn sleep_until(&self, clock: &Arc<dyn Clock>, due: Instant) -> bool {
        let cancel = self.cancel.clone();
        let stopped = Box::pin(async move { cancel.cancelled().await });
        matches!(select(clock.sleep_until(due), stopped).await, Either::Left(_))
    }

    /// Count idle time from the last command's end, never from before the timer started.
    async fn idle_for(&self, clock: &Arc<dyn Clock>, after: Duration, start: Instant) -> bool {
        loop {
            let since = self.activity.last.get().map_or(start, |last| last.max(start));
            let Some(due) = since.checked_add(after) else {
                return false;
            };
            if !self.sleep_until(clock, due).await {
                return false;
            }
            if self.activity.last.get().is_none_or(|last| last <= since) {
                return true;
            }
        }
    }

    /// Wait for a command so the timer fires only once per idle period.
    async fn next_period(&self, seen: u64) -> bool {
        let cancel = self.cancel.clone();
        let stopped = Box::pin(async move { cancel.cancelled().await });
        let next = Box::pin(self.activity.next_command(seen));
        matches!(select(next, stopped).await, Either::Left(_))
    }

    async fn fire(&self) -> bool {
        let ran = run_reported(
            &self.shared,
            &self.core,
            &self.func,
            Ok(MultiValue::new()),
            self.runs.child(),
            &self.name,
        )
        .await;
        self.state.runs.set(self.state.runs.get() + 1);
        ran.is_ok()
    }

    async fn run(self) {
        let clock = Arc::clone(&self.core.services().clock);
        let start = clock.now();
        let mut due = start;
        let mut failures = 0;
        loop {
            let ready = match self.schedule {
                Schedule::After(delay) | Schedule::Every(delay) => match due.checked_add(delay) {
                    Some(next) => {
                        due = next;
                        self.sleep_until(&clock, due).await
                    }
                    None => false,
                },
                Schedule::Idle { after, .. } => self.idle_for(&clock, after, start).await,
            };
            if !ready || self.cancel.is_cancelled() {
                break;
            }
            let seen = self.activity.commands.get();
            failures = if self.fire().await { 0 } else { failures + 1 };
            if !self.schedule.repeats() || self.cancel.is_cancelled() {
                break;
            }
            if failures >= MAX_FAILURES {
                let notice = format!(
                    "[ned][warning] {} stopped after {MAX_FAILURES} failed runs",
                    self.name
                );
                let _ = self.core.update(|cx| cx.editor().messages.push(notice));
                break;
            }
            match self.schedule {
                Schedule::Every(period) => due = caught_up(due, period, clock.now()),
                Schedule::Idle { .. } if !self.next_period(seen).await => break,
                _ => {}
            }
        }
        self.state.active.set(false);
    }
}

/// Skip whole periods after an overrun to keep the timer's phase without overlapping runs.
fn caught_up(due: Instant, period: Duration, now: Instant) -> Instant {
    let late = now.saturating_duration_since(due).as_nanos();
    let skipped = late - late % period.as_nanos().max(1);
    u64::try_from(skipped)
        .ok()
        .and_then(|nanos| due.checked_add(Duration::from_nanos(nanos)))
        .unwrap_or(now)
}

fn start(
    lua: &Lua,
    api: &str,
    ms: f64,
    func: Function,
    schedule: impl FnOnce(Duration) -> Schedule,
) -> mlua::Result<Timer> {
    let shared = Shared::of(lua)?;
    let core = shared.core()?;
    let period = millis(ms)
        .filter(|delay| core.services().clock.now().checked_add(*delay).is_some())
        .ok_or_else(|| {
            error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("{api}: {ms:?} is not a duration in milliseconds"),
            )
        })?;
    let runs = CancelToken::detached();
    let cancel = runs.child();
    let state = Rc::new(TimerState::default());
    state.active.set(true);
    let name = format!("{api} {}", origin_of(&func));
    let driver = Driver {
        _child: unit::track_child(lua, &shared, &runs)?,
        shared: Rc::clone(&shared),
        core: core.clone(),
        func,
        schedule: schedule(period),
        cancel: cancel.clone(),
        runs,
        state: Rc::clone(&state),
        activity: Activity::of(lua)?,
        name: name.clone(),
    };
    let adoption = shared.units.adoption();
    if matches!(driver.schedule, Schedule::Idle { .. }) {
        driver.activity.idle_timers.borrow_mut().push(driver.runs.clone());
    }
    core.spawn(
        TaskScope::Detached,
        &name,
        unit::adopted(Rc::clone(&shared), adoption, driver.run()),
    );
    Ok(Timer { cancel, state })
}

fn after_ms(lua: &Lua, (ms, func): (f64, Function)) -> mlua::Result<Timer> {
    start(lua, "ned.timer.after", ms, func, Schedule::After)
}

fn every(lua: &Lua, (ms, func): (f64, Function)) -> mlua::Result<Timer> {
    if millis(ms).is_some_and(|period| period.is_zero()) {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "ned.timer.every: the period must be positive",
        ));
    }
    start(lua, "ned.timer.every", ms, func, Schedule::Every)
}

fn idle(lua: &Lua, (ms, func, opts): (f64, Function, Option<Table>)) -> mlua::Result<Timer> {
    let once = field::<bool>(opts.as_ref(), "once")?.unwrap_or(false);
    start(lua, "ned.timer.idle", ms, func, |after| Schedule::Idle {
        after,
        once,
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let activity = Rc::new(Activity::default());
    super::install_with(reg, "timer", |vm| {
        vm.lua().set_app_data(Rc::clone(&activity));
        vm.set("sleep", vm.lua().create_async_function(sleep)?)?;
        let timer = vm.namespace("timer")?;
        timer.set("after", vm.lua().create_function(after_ms)?)?;
        timer.set("every", vm.lua().create_function(every)?)?;
        timer.set("idle", vm.lua().create_function(idle)?)
    })?;
    reg.post_invocation(activity);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_past_the_clock_are_refused_instead_of_overflowing() {
        let now = Instant::now();
        assert_eq!(millis(1500.0), Some(Duration::from_millis(1500)));
        assert_eq!(after(now, 0.0), Some(now));
        // 9.3e21 ms exceeds a Unix clock's i64 seconds. Windows spans every `Duration`,
        // so only the duration overflow (1e300) applies there.
        let past_the_clock: &[f64] = if ned_platform::RUNNING_ON_WINDOWS {
            &[]
        } else {
            &[9.3e21]
        };
        for &refused in [-1.0, f64::NAN, f64::INFINITY, 1e300]
            .iter()
            .chain(past_the_clock)
        {
            assert_eq!(after(now, refused), None, "{refused}");
        }
    }

    #[test]
    fn a_cancelled_idle_timer_unregisters_before_the_next_command() {
        let activity = Activity::default();
        let mut wait = Box::pin(activity.next_command(0));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for _ in 0..3 {
            assert!(wait.as_mut().poll(&mut cx).is_pending());
        }
        assert!(!activity.waiting.is_empty());
        drop(wait);
        assert!(activity.waiting.is_empty());
    }
}
