// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A task spawned by a load unit is cancelled on rollback. Its registrations belong to
//! that unit while it is open.
//! Keep results and error data in the Lua handle so the collector sees cycles back to it.

use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use futures_util::task::AtomicWaker;
use mlua::{AnyUserData, Function, Lua, MultiValue, Table, UserData, UserDataFields, UserDataMethods};
use ned_base::{CancelToken, ErrorKind};
use ned_core::AsyncCx;
use ned_core::command::CmdError;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{ScriptError, SourceLoc};

use crate::callable::origin_of;
use crate::error;
use crate::task::LuaTask;
use crate::unit;
use crate::vm::Shared;

pub(crate) struct Task {
    cancel: CancelToken,
    state: Rc<TaskState>,
}

#[derive(Default)]
struct TaskState {
    /// Publish completion only after the Lua handle holds the results or error data.
    end: RefCell<Option<Result<(), ScriptError>>>,
    /// Report failures only when no awaiter remains to receive them.
    waiting: crate::task::Waiters,
}

impl TaskState {
    fn finish(&self, end: Result<(), ScriptError>) {
        *self.end.borrow_mut() = Some(end);
        self.waiting.wake();
    }
    fn poll_end(&self, wait: &crate::task::Wait<'_>, cx: &mut Context<'_>) -> Poll<Result<(), ScriptError>> {
        if let Some(end) = self.end.borrow().as_ref() {
            return Poll::Ready(end.clone());
        }
        wait.pending(cx)
    }
}

impl UserData for Task {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("done", |_, this| Ok(this.state.end.borrow().is_some()));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("cancel", |_, this, ()| {
            this.cancel.cancel();
            Ok(())
        });
        methods.add_async_function("await", await_task);
        methods.add_function("result", result);
    }
}

pub(crate) fn report(core: &AsyncCx, name: &str, err: ScriptError) {
    let err = CmdError::from(err);
    if let Err(reentrant) = core.update(|cx| cx.editor().report_error(name, &err)) {
        tracing::error!(target: "ned_lua", "{name}: {err} ({reentrant})");
    }
}

#[derive(Debug, Default)]
pub(crate) struct Wakeup {
    woken: AtomicBool,
    waker: AtomicWaker,
}

impl Wakeup {
    /// Wakes the waiting task, or the next one to wait.
    pub(crate) fn wake(&self) {
        self.woken.store(true, Ordering::Release);
        self.waker.wake();
    }

    pub(crate) async fn wait(&self) {
        poll_fn(|cx| {
            if self.woken.swap(false, Ordering::AcqRel) {
                return Poll::Ready(());
            }
            self.waker.register(cx.waker());
            // Another thread can wake us between the first check and registration.
            if self.woken.swap(false, Ordering::AcqRel) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

/// Report callback errors in `Messages` unless cancelled.
pub(crate) async fn run_reported(
    shared: &Rc<Shared>,
    core: &AsyncCx,
    func: &Function,
    args: mlua::Result<MultiValue>,
    cancel: CancelToken,
    name: &str,
) -> Result<(), ScriptError> {
    let ended = match crate::task::start(shared, core, func, args, cancel, origin_of(func)) {
        Ok(task) => task.await.map(drop),
        Err(err) => Err(err),
    };
    if let Err(err) = &ended
        && *err != ScriptError::Cancelled
    {
        report(core, name, err.clone());
    }
    ended
}

/// A child can catch cancellation and finish successfully before the caller resumes.
async fn join<T>(caller: CancelToken, wait: impl Future<Output = T>) -> mlua::Result<T> {
    let value = crate::module::cancellable(&caller, wait).await?;
    caller.check().map_err(error::from_kinded)?;
    Ok(value)
}

fn join_caller(lua: &Lua) -> mlua::Result<(CancelToken, Option<impl Drop + use<>>)> {
    let task = super::calling_task(lua)?;
    let offer = super::command_interrupt(&task.core, &task.cancel);
    Ok((task.cancel, offer))
}

fn await_task(lua: Lua, handle: AnyUserData) -> impl Future<Output = mlua::Result<MultiValue>> {
    let state = handle.borrow::<Task>().map(|task| Rc::clone(&task.state));
    let caller = join_caller(&lua);
    async move {
        let state = state?;
        let (caller, _offer) = caller?;
        let wait = state.waiting.register();
        match join(caller, poll_fn(|cx| state.poll_end(&wait, cx))).await? {
            Ok(()) => results(&handle),
            Err(err) => Err(raised_again(&lua, &handle, &err)),
        }
    }
}

fn result(lua: &Lua, handle: AnyUserData) -> mlua::Result<MultiValue> {
    let end = handle.borrow::<Task>()?.state.end.borrow().clone();
    match end {
        Some(Ok(())) => results(&handle),
        Some(Err(err)) => Err(raised_again(lua, &handle, &err)),
        None => Err(error::raise(lua, ErrorKind::Busy, "the task is still running")),
    }
}

fn raised_again(lua: &Lua, handle: &AnyUserData, err: &ScriptError) -> mlua::Error {
    handle
        .user_value()
        .and_then(|data| error::with_data(lua, error::as_api(err), data))
        .unwrap_or_else(|err| err)
}

fn results(handle: &AnyUserData) -> mlua::Result<MultiValue> {
    let stored: Table = handle.user_value()?;
    let count: usize = stored.raw_get("n")?;
    (1..=count).map(|i| stored.raw_get::<mlua::Value>(i)).collect()
}

fn store(lua: &Lua, handle: &AnyUserData, values: MultiValue) -> mlua::Result<()> {
    let stored = lua.create_table_with_capacity(values.len(), 1)?;
    stored.raw_set("n", values.len())?;
    for (i, value) in values.into_iter().enumerate() {
        stored.raw_set(i + 1, value)?;
    }
    handle.set_user_value(stored)
}

fn spawn(lua: &Lua, (func, opts): (Function, Option<Table>)) -> mlua::Result<AnyUserData> {
    let shared = Shared::of(lua)?;
    let name = super::field::<String>(opts.as_ref(), "name")?;
    let detached = super::field::<bool>(opts.as_ref(), "detached")?.unwrap_or(false);
    let cancel = match (detached, shared.running.task()) {
        (false, Some(parent)) => parent.cancel.child(),
        _ => CancelToken::detached(),
    };
    let scope = if detached {
        TaskScope::Detached
    } else {
        scope_here(&shared)?
    };
    start(lua, &shared, &func, name, cancel, scope)
}

/// While the invocation runs, each poll joins the command's undo node.
fn scope_here(shared: &Shared) -> mlua::Result<TaskScope> {
    Ok(match shared.core()?.invocation() {
        Some(inv) => TaskScope::Foreground(inv.id),
        None => TaskScope::Detached,
    })
}

/// A callback's unit owns the task when no unit is loading.
/// Cooperative cancellation lets Lua unwind through `<close>` handlers on quit or rollback.
fn start(
    lua: &Lua,
    shared: &Rc<Shared>,
    func: &Function,
    name: Option<String>,
    cancel: CancelToken,
    scope: TaskScope,
) -> mlua::Result<AnyUserData> {
    let core = shared.core()?;
    let origin = origin_of(func);
    let name = name.unwrap_or_else(|| format!("lua task {origin}"));
    let task = LuaTask::new(
        shared,
        &core,
        func,
        MultiValue::new(),
        cancel.clone(),
        origin.clone(),
    )?;
    let state = Rc::new(TaskState::default());
    let handle = lua.create_userdata(Task {
        cancel: cancel.clone(),
        state: Rc::clone(&state),
    })?;
    let runner = run(
        task,
        Runner {
            _child: unit::track_child(lua, shared, &cancel)?,
            shared: Rc::clone(shared),
            handle: handle.clone(),
            state,
            core: core.clone(),
            name: name.clone(),
            origin,
        },
    );
    let adoption = shared.units.adoption();
    core.spawn_cooperative(
        scope,
        &name,
        cancel,
        unit::adopted(Rc::clone(shared), adoption, runner),
    );
    Ok(handle)
}

struct Runner {
    _child: Option<unit::Child>,
    shared: Rc<Shared>,
    handle: AnyUserData,
    state: Rc<TaskState>,
    core: AsyncCx,
    name: String,
    origin: SourceLoc,
}

impl Drop for Runner {
    /// Panic or shutdown can drop the runner. Wake awaiters as cancelled so none wait forever.
    fn drop(&mut self) {
        let unfinished = self.state.end.borrow().is_none();
        if unfinished {
            self.state.finish(Err(ScriptError::Cancelled));
        }
    }
}

async fn run(mut task: LuaTask, runner: Runner) {
    let end = match (&mut task).await {
        Ok(values) => runner
            .shared
            .lua()
            .and_then(|lua| store(&lua, &runner.handle, values))
            .map_err(|err| error::script_error(&err, &runner.origin)),
        Err(err) => runner
            .handle
            .set_user_value(task.into_data())
            .map_err(|failed| error::script_error(&failed, &runner.origin))
            .and(Err(err)),
    };
    if let Err(err) = &end
        && *err != ScriptError::Cancelled
        && runner.state.waiting.is_empty()
    {
        report(&runner.core, &runner.name, err.clone());
    }
    runner.state.finish(end);
}

/// On failure `all` cancels only tasks it started. `any` cancels every loser, even a supplied task.
struct Member {
    handle: AnyUserData,
    cancel: CancelToken,
    state: Rc<TaskState>,
    started: bool,
}

enum Element {
    Function(Function),
    Task(AnyUserData),
}

/// Validate the entire list before starting any tasks.
fn members(lua: &Lua, what: &str, list: &Table, parent: &CancelToken) -> mlua::Result<Vec<Member>> {
    let elements = list
        .sequence_values::<mlua::Value>()
        .enumerate()
        .map(|(i, value)| match value? {
            mlua::Value::Function(func) => Ok(Element::Function(func)),
            mlua::Value::UserData(handle) if handle.is::<Task>() => Ok(Element::Task(handle)),
            other => Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!(
                    "{what}: element {} ({}) is not a function or a task",
                    i + 1,
                    other.type_name()
                ),
            )),
        })
        .collect::<mlua::Result<Vec<_>>>()?;
    let shared = Shared::of(lua)?;
    let mut members = Vec::with_capacity(elements.len());
    for (i, element) in elements.into_iter().enumerate() {
        let joined = match element {
            Element::Function(func) => {
                let name = format!("{what}[{}] {}", i + 1, origin_of(&func));
                let scope = scope_here(&shared)?;
                start(lua, &shared, &func, Some(name), parent.child(), scope).map(|handle| (handle, true))
            }
            Element::Task(handle) => Ok((handle, false)),
        };
        let member = joined.and_then(|(handle, started)| Member::new(handle, started));
        match member {
            Ok(member) => members.push(member),
            Err(err) => {
                cancel_started(&members);
                return Err(err);
            }
        }
    }
    Ok(members)
}

fn cancel_started(members: &[Member]) {
    for member in members.iter().filter(|m| m.started) {
        member.cancel.cancel();
    }
}

impl Member {
    fn new(handle: AnyUserData, started: bool) -> mlua::Result<Member> {
        let (cancel, state) = {
            let task = handle.borrow::<Task>()?;
            (task.cancel.clone(), Rc::clone(&task.state))
        };
        Ok(Member {
            handle,
            cancel,
            state,
            started,
        })
    }
}

enum Standing {
    AllDone,
    Ended(usize, Result<(), ScriptError>),
}

/// List order breaks ties between ready results for `any` or failures for `all`.
fn poll_members(
    members: &[Member],
    waits: &[crate::task::Wait<'_>],
    all: bool,
    cx: &mut Context<'_>,
) -> Poll<Standing> {
    let mut pending = false;
    for (i, member) in members.iter().enumerate() {
        match member.state.poll_end(&waits[i], cx) {
            Poll::Ready(Ok(())) if all => {}
            Poll::Ready(end) => return Poll::Ready(Standing::Ended(i, end)),
            Poll::Pending => pending = true,
        }
    }
    if pending {
        Poll::Pending
    } else {
        Poll::Ready(Standing::AllDone)
    }
}

async fn settle(members: &[Member], all: bool, caller: CancelToken) -> mlua::Result<Standing> {
    let waits: Vec<_> = members.iter().map(|m| m.state.waiting.register()).collect();
    join(caller, poll_fn(|cx| poll_members(members, &waits, all, cx))).await
}

fn all(lua: Lua, list: Table) -> impl Future<Output = mlua::Result<Table>> {
    let members = join_caller(&lua).and_then(|(caller, offer)| {
        let members = members(&lua, "ned.all", &list, &caller)?;
        Ok((members, caller, offer))
    });
    async move {
        let (members, caller, _offer) = members?;
        let standing = settle(&members, true, caller).await;
        let failed = match standing {
            Ok(Standing::AllDone | Standing::Ended(_, Ok(()))) => None,
            Ok(Standing::Ended(i, Err(err))) => Some(raised_again(&lua, &members[i].handle, &err)),
            Err(err) => Some(err),
        };
        if let Some(err) = failed {
            cancel_started(&members);
            return Err(err);
        }
        let firsts = lua.create_table_with_capacity(members.len(), 1)?;
        for (i, member) in members.iter().enumerate() {
            let first = results(&member.handle)?.into_iter().next().unwrap_or(mlua::Nil);
            firsts.raw_set(i + 1, first)?;
        }
        // A nil result leaves a hole, so Lua's length operator can miss entries.
        firsts.raw_set("n", members.len())?;
        Ok(firsts)
    }
}

fn any(lua: Lua, list: Table) -> impl Future<Output = mlua::Result<MultiValue>> {
    let members = join_caller(&lua).and_then(|(caller, offer)| {
        let members = members(&lua, "ned.any", &list, &caller)?;
        if members.is_empty() {
            return Err(error::raise(
                &lua,
                ErrorKind::InvalidArgument,
                "ned.any: nothing to wait for",
            ));
        }
        Ok((members, caller, offer))
    });
    async move {
        let (members, caller, _offer) = members?;
        let standing = settle(&members, false, caller).await;
        let winner = match &standing {
            Ok(Standing::Ended(i, _)) => Some(*i),
            _ => None,
        };
        for (i, member) in members.iter().enumerate() {
            if Some(i) != winner {
                member.cancel.cancel();
            }
        }
        match standing? {
            Standing::Ended(i, Ok(())) => {
                let mut values = results(&members[i].handle)?;
                values.push_front(mlua::Value::Integer((i + 1) as i64));
                Ok(values)
            }
            Standing::Ended(i, Err(err)) => Err(raised_again(&lua, &members[i].handle, &err)),
            Standing::AllDone => Err(error::raise(
                &lua,
                ErrorKind::Internal,
                "ned.any: no member ended",
            )),
        }
    }
}

/// Yield once so input and redisplay run before the task resumes.
struct YieldOnce(bool);

impl Future for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

fn yield_now(lua: Lua, (): ()) -> impl Future<Output = mlua::Result<()>> {
    let caller = super::calling_task(&lua).map(|task| task.cancel);
    async move {
        let caller = caller?;
        if caller.is_cancelled() {
            return Err(error::cancelled());
        }
        YieldOnce(false).await;
        if caller.is_cancelled() {
            return Err(error::cancelled());
        }
        Ok(())
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "spawn", |vm| {
        let lua = vm.lua();
        vm.set("spawn", lua.create_function(spawn)?)?;
        vm.set("all", lua.create_async_function(all)?)?;
        vm.set("any", lua.create_async_function(any)?)?;
        vm.set("yield", lua.create_async_function(yield_now)?)
    })
}

#[cfg(test)]
#[test]
fn cancellation_wins_when_a_join_becomes_ready_in_the_same_poll() {
    let caller = CancelToken::detached();
    let mut wait = std::pin::pin!(join(caller.clone(), async { caller.cancel() }));
    let mut cx = Context::from_waker(std::task::Waker::noop());
    assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
}

#[cfg(test)]
#[test]
fn a_finished_race_releases_the_pending_tasks_waiter() {
    let lua = Lua::new();
    let member = || {
        let task = Task {
            state: Rc::new(TaskState::default()),
            cancel: CancelToken::detached(),
        };
        Member::new(lua.create_userdata(task).expect("handle"), false).expect("member")
    };
    let members = [member(), member()];
    let mut race = Box::pin(settle(&members, false, CancelToken::detached()));
    let mut cx = Context::from_waker(std::task::Waker::noop());
    assert!(race.as_mut().poll(&mut cx).is_pending());
    assert!(!members[0].state.waiting.is_empty());
    members[1].state.finish(Ok(()));
    assert!(race.as_mut().poll(&mut cx).is_ready());
    assert!(members[0].state.waiting.is_empty());
}
