// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lazy package triggers roll back on load. Spec keys stay bound to the package's commands.

use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, SubId, UnitId};
use ned_core::command::{CmdError, LazyPackage};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::event::{EventKind, Scope, Subscription, bus};
use ned_core::keymap::Binding;
use ned_core::keymap::places::{self, Wanted};
use ned_core::mode::def::ancestry;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Handle, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};

use super::first_use::{self, Loader, PackageRef};
use super::spec::Lazy;
use super::{Packages, State, run_config};
use crate::plugin::manifest;

pub(crate) fn install_triggers(core: &AsyncCx, packages: &Rc<Packages>, name: &str, lazy: &Lazy) {
    let Some(serial) = packages.with(name, |p| p.serial) else {
        return;
    };
    let pkg = PackageRef::new(Loader::Git, name, serial);
    let package: Rc<dyn LazyPackage> = Rc::<PackageRef>::clone(&pkg);
    let installed = core.update(|cx| {
        let ed = cx.editor();
        let stubs = ed.units.open(&format!("package {name} (lazy)"));
        let mut problems = Vec::new();
        let mut reg = Registrar::new(ed, stubs, OwnerClass::User);
        for command in lazy.stub_commands() {
            first_use::command(&mut reg, &package, &command, &mut problems);
        }
        first_use::bind_keys(&mut reg, &package, &lazy.global_keys, &mut problems);
        for mode in &lazy.modes {
            let trigger = mode_trigger(mode, &pkg.name, stubs);
            reg.on(trigger);
        }
        for (mode, line) in &lazy.manifest_modes {
            let at = Arc::from(format!("{name}/{}:{line}", manifest::FILE));
            places::mention(reg.editor(), stubs, Wanted::Mode, mode, at);
        }
        for event in &lazy.events {
            match EventKind::parse(event) {
                Ok(parsed) if parsed.about.is_none() && mode_or_option(&parsed.kind) => {
                    let pkg = Rc::clone(&pkg);
                    bus::subscribe_trigger(&mut reg, parsed.kind, Scope::Global, move |kind| {
                        Rc::new(LazyEvent {
                            pkg: Rc::clone(&pkg),
                            kind,
                        })
                    });
                }
                Ok(parsed) if parsed.about.is_none() => {
                    reg.on(event_trigger(parsed.kind, &pkg, stubs));
                }
                Ok(_) => problems.push(format!("lazy event `{event}`: name a mode in `modes`")),
                Err(err) => problems.push(format!("lazy event `{event}`: {err}")),
            }
        }
        let ed = reg.editor();
        let keys = ed.units.open(&format!("package {name} (keys)"));
        let mut reg = Registrar::new(ed, keys, OwnerClass::User);
        for key in &lazy.keys {
            if let Err(err) = reg.bind(&key.map, &key.keys, Binding::command(&key.command)) {
                problems.push(format!("lazy key `{}`: {err}", key.keys));
            }
        }
        let messages = &mut reg.editor().messages;
        for problem in problems {
            messages.push(Arc::from(format!("[ned][warning] package {name}: {problem}")));
        }
        (stubs, keys)
    });
    let (stubs, keys) = match installed {
        Ok(units) => units,
        Err(err) => {
            tracing::error!(target: "ned_lua", "cannot install the lazy triggers of {name}: {err}");
            return;
        }
    };
    packages.with(name, |p| {
        p.stubs = Some(stubs);
        p.keys = Some(keys);
        p.settle(State::Lazy);
    });
    // A buffer already in a lazy mode heard no mode change.
    if !lazy.modes.is_empty() {
        let _ = core.update(|cx| {
            if !matching_buffers(cx.editor(), &lazy.modes).is_empty() {
                load_then_activate(cx, &pkg.name, stubs);
            }
        });
    }
}

fn matching_buffers(ed: &ned_core::Editor, modes: &[String]) -> Vec<BufferId> {
    let ids: Vec<_> = modes.iter().filter_map(|name| ed.reg.modes.id(name)).collect();
    ed.buffers
        .iter()
        .filter(|(_, b)| {
            ids.iter()
                .any(|id| ned_core::mode::def::derived_p(&ed.reg.modes, b.major, *id))
        })
        .map(|(b, _)| b)
        .collect()
}

/// Either the old or the new mode can match.
fn mode_trigger(mode: &str, pkg: &Arc<str>, unit: UnitId) -> Subscription {
    let pkg = Arc::clone(pkg);
    Subscription {
        id: SubId::default(),
        kind: EventKind::BufferModeChanged,
        priority: 0,
        scope: Scope::ModeNamed(Arc::from(mode)),
        once: true,
        is_async: false,
        callback: Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
            load_then_activate(cx, &pkg, unit);
            Ok(Value::Nil)
        })),
        owner: unit,
    }
}

/// Several triggers can fire before the first task runs. Only the task with current stubs may load.
fn load_then_activate(cx: &mut Cx<'_>, pkg: &Arc<str>, stubs: UnitId) {
    let pkg = Arc::clone(pkg);
    cx.spawn(TaskScope::Detached, "pkg.load", move |core| {
        Box::pin(async move {
            let Ok(packages) = Packages::of_core(&core) else {
                return;
            };
            if packages.with(&pkg, |p| p.stubs) != Some(Some(stubs)) {
                return;
            }
            match load(&core, &pkg) {
                Ok(()) => {
                    // The config itself can change modes. Only replay buffers that still match.
                    if let Some((Some(unit), modes)) = packages.with(&pkg, |p| (p.unit, p.lazy.modes.clone()))
                    {
                        let _ = core.update(|cx| replay_modes(cx, unit, &modes));
                    }
                }
                Err(err) => {
                    let _ = core.update(|cx| cx.editor().report_error("pkg.load", &err));
                }
            }
        })
    });
}

/// A switch can enable several modes before the first deferred trigger runs.
/// Replay each change with its own subject and scope.
fn mode_or_option(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::ModeEnabled(_)
            | EventKind::ModeDisabled(_)
            | EventKind::ModeLeaving
            | EventKind::BufferModeChanged
            | EventKind::AnyOptionChanged
            | EventKind::OptionChanged(_)
    )
}

fn event_trigger(kind: EventKind, pkg: &Rc<PackageRef>, unit: UnitId) -> Subscription {
    Subscription {
        id: SubId::default(),
        kind: kind.clone(),
        priority: 0,
        scope: Scope::Global,
        once: true,
        is_async: false,
        callback: Callback::Script(Rc::new(LazyEvent {
            pkg: Rc::clone(pkg),
            kind,
        })),
        owner: unit,
    }
}

/// Script callbacks run outside the editor borrow, so config can run here. Hooks such as
/// `buffer.pre_save` must wait for the new handlers to process the triggering event.
#[derive(Clone)]
struct LazyEvent {
    pkg: Rc<PackageRef>,
    kind: EventKind,
}

struct PassOn {
    callback: Callback,
    once: Option<SubId>,
}

impl LazyEvent {
    fn load_unit(&self, core: &AsyncCx) -> Result<Option<UnitId>, ScriptError> {
        let packages = Packages::of_core(core).map_err(|err| err.into_script(core.interrupt_key()))?;
        let name = &self.pkg.name;
        let serial = self.pkg.serial;
        if packages.current(name, serial, |_| ()).is_none() {
            return Ok(None);
        }
        load(core, name).map_err(|err| err.into_script(core.interrupt_key()))?;
        Ok(packages.current(name, serial, |p| p.unit).flatten())
    }

    fn load(&self, core: &AsyncCx, args: &[Value]) -> Result<Vec<PassOn>, ScriptError> {
        let Some(unit) = self.load_unit(core)? else {
            return Ok(Vec::new());
        };
        let buffer = match args.first() {
            Some(Value::Handle(Handle::Buffer(b))) => Some(*b),
            _ => None,
        };
        let handlers = core
            .read(|r| {
                r.editor()
                    .reg
                    .subscriptions
                    .iter()
                    .filter(|s| s.owner == unit && self.kind.reaches(&s.kind))
                    .filter(|s| match s.scope {
                        Scope::Global => true,
                        Scope::Buffer(b) => Some(b) == buffer,
                        Scope::Mode(_) | Scope::ModeNamed(_) => false,
                    })
                    .map(|s| PassOn {
                        callback: s.callback.clone(),
                        once: s.once.then_some(s.id),
                    })
                    .collect()
            })
            .map_err(|err| ScriptError::Reentrant {
                origin: SourceLoc::of(err.at),
            })?;
        Ok(handlers)
    }

    fn fire_rust(core: &AsyncCx, handler: &PassOn, args: Vec<Value>) {
        let _ = core.update(|cx| {
            cx.fire(&handler.callback, args, None);
            if let Some(id) = handler.once {
                cx.editor().reg.subscriptions.remove(id);
            }
        });
    }

    fn spend(core: &AsyncCx, handler: &PassOn) {
        if let Some(id) = handler.once {
            let _ = core.update(|cx| cx.editor().reg.subscriptions.remove(id));
        }
    }
}

impl ScriptFn for LazyEvent {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        if mode_or_option(&self.kind) {
            if let Some(unit) = self.load_unit(core)? {
                core.update(|cx| first_use::replay(cx, unit, self.kind.clone(), args))
                    .map_err(|err| CmdError::from(err).into_script(core.interrupt_key()))?;
            }
            return Ok(Value::Nil);
        }
        for handler in self.load(core, &args)? {
            match &handler.callback {
                Callback::Script(f) => {
                    let result = f.call(core, args.clone());
                    Self::spend(core, &handler);
                    result?;
                }
                Callback::Rust(_) => Self::fire_rust(core, &handler, args.clone()),
            }
        }
        Ok(Value::Nil)
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        let this = self.clone();
        let core = core.clone();
        Box::pin(async move {
            for handler in this.load(&core, &args)? {
                match &handler.callback {
                    Callback::Script(f) => {
                        let result = f.start(&core, args.clone(), cancel.clone()).await;
                        Self::spend(&core, &handler);
                        result?;
                    }
                    Callback::Rust(_) => Self::fire_rust(&core, &handler, args.clone()),
                }
            }
            Ok(Value::Nil)
        })
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc {
            file: Arc::from(format!("package {} (lazy)", self.pkg.name)),
            line: 0,
        }
    }
}

/// Replay the major mode's enable events root to leaf without resetting any buffer state.
fn replay_modes(cx: &mut Cx<'_>, unit: UnitId, modes: &[String]) {
    use ned_core::event::bus::deliver_owned;
    for b in matching_buffers(cx.editor(), modes) {
        let Some(id) = cx.editor().buffers.get(b).map(|buf| buf.major) else {
            continue;
        };
        for mode in ancestry(&cx.editor().reg.modes, id).into_iter().rev() {
            let name = cx
                .editor()
                .reg
                .modes
                .name_of(mode)
                .cloned()
                .map_or(Value::Nil, Value::Str);
            deliver_owned(cx, unit, EventKind::ModeEnabled(Some(mode)), Some(b), vec![name]);
        }
        let name = cx
            .editor()
            .reg
            .modes
            .name_of(id)
            .cloned()
            .map_or(Value::Nil, Value::Str);
        deliver_owned(
            cx,
            unit,
            EventKind::BufferModeChanged,
            Some(b),
            vec![name.clone(), name],
        );
    }
}

/// Roll back the stubs before config so the package can define its own commands.
pub(crate) fn load(core: &AsyncCx, name: &str) -> Result<(), CmdError> {
    let packages = Packages::of_core(core)?;
    let stubs = packages
        .with(name, |p| (p.state == State::Lazy).then(|| p.stubs.take()))
        .flatten();
    let Some(stubs) = stubs else {
        return Ok(());
    };
    if let Some(unit) = stubs {
        core.update(|cx| {
            // The first deferred event loads the package in the middle of a mode switch.
            cx.editor().reg.subscriptions.spend_triggers(unit);
            ned_core::unit::rollback(cx, unit);
        })?;
    }
    packages.with(name, |p| p.state = State::Loading);
    run_config(core, &packages, name);
    // A trigger may name a map the package itself declares.
    if let Some(keys) = packages.with(name, |p| p.keys).flatten() {
        core.update(|cx| {
            crate::unit::report_keymap_warnings(cx.editor(), keys, OwnerClass::User);
        })?;
    }
    match packages.with(name, |p| (p.state, p.error.clone())) {
        Some((State::Loaded, _)) => Ok(()),
        Some((_, why)) => Err(CmdError::user(first_use::failed_to_load(
            name,
            &why.unwrap_or_default(),
        ))),
        None => Err(CmdError::user(format!("package {name} was removed"))),
    }
}
