// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lazy commands and keys share one detached load per package so config runs outside the caller.

use std::future::poll_fn;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};

use futures_util::future::LocalBoxFuture;
use ned_base::UnitId;
use ned_core::command::{CmdError, CmdResult, CommandDef, Handler, LazyPackage, StaticPlace};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::event::{EventKind, bus};
use ned_core::keymap::Binding;
use ned_core::registry::Registrar;
use ned_core::runtime::TaskScope;
use ned_core::value::Value;

use crate::plugin::local;
use crate::vm::Vm;

/// The load task reports the panic.
pub(crate) const UNFINISHED: &str = "its load ended early (see Messages)";

/// Removing a package must wake callers even if its load never finishes.
#[derive(Default)]
pub(crate) struct LazyLoad {
    /// A load task was started and has not settled.
    asked: bool,
    waiting: Vec<Waker>,
}

impl Drop for LazyLoad {
    fn drop(&mut self) {
        self.settle();
    }
}

impl LazyLoad {
    pub(crate) fn settle(&mut self) {
        self.asked = false;
        self.waiting.drain(..).for_each(Waker::wake);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Lazy,
    Busy,
    Loaded,
    Failed(String),
}

pub(crate) fn failed_to_load(name: &str, why: &str) -> String {
    format!("package {name} failed to load: {why}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Loader {
    Local,
    /// A git or `file:` source ([`crate::pkg`]).
    Git,
}

#[derive(Clone, Debug)]
pub(crate) struct PackageRef {
    loader: Loader,
    pub(crate) name: Arc<str>,
    pub(crate) serial: u64,
}

impl PackageRef {
    pub(crate) fn new(loader: Loader, name: &str, serial: u64) -> Rc<PackageRef> {
        let name = Arc::from(name);
        Rc::new(PackageRef { loader, name, serial })
    }

    fn with<R>(&self, vm: &Vm, f: impl FnOnce(Stage, &mut LazyLoad) -> R) -> Option<R> {
        match self.loader {
            Loader::Local => local::Packages::of(vm.lua())
                .ok()?
                .lazy_load(&self.name, self.serial, f),
            Loader::Git => super::Packages::of(vm.lua())
                .ok()?
                .lazy_load(&self.name, self.serial, f),
        }
    }

    pub(crate) fn request_load(&self, cx: &mut Cx<'_>) {
        let Some(vm) = cx.editor().ext.get::<Vm>().cloned() else {
            return;
        };
        let starts = self.with(&vm, |stage, load| {
            stage == Stage::Lazy && !std::mem::replace(&mut load.asked, true)
        });
        if starts != Some(true) {
            return;
        }
        let pkg = self.clone();
        cx.spawn(TaskScope::Detached, "pkg.load", move |core| {
            Box::pin(async move {
                // An event can load it and `pkg.reload` renew its triggers before this task runs.
                if pkg.with(&vm, |stage, load| stage == Stage::Lazy && load.asked) != Some(true) {
                    return;
                }
                let loaded = match pkg.loader {
                    Loader::Local => local::load_lazy(&core, &pkg).await,
                    Loader::Git => super::lazy::load(&core, &pkg.name),
                };
                if let Err(err) = loaded {
                    let _ = core.update(|cx| cx.editor().report_error("pkg.load", &err));
                }
            })
        });
    }

    /// Returns `None` if the package was removed or replaced.
    async fn settled(&self, core: &AsyncCx) -> Option<Stage> {
        poll_fn(|task| {
            let stage = Vm::of(core).and_then(|vm| {
                self.with(&vm, |stage, load| {
                    let busy = stage == Stage::Busy || (stage == Stage::Lazy && load.asked);
                    if busy && !load.waiting.iter().any(|w| w.will_wake(task.waker())) {
                        load.waiting.push(task.waker().clone());
                    }
                    (!busy).then_some(stage)
                })
            });
            match stage {
                Some(None) => Poll::Pending,
                settled => Poll::Ready(settled.flatten()),
            }
        })
        .await
    }
}

impl LazyPackage for PackageRef {
    fn name(&self) -> &str {
        &self.name
    }

    fn load(&self, core: &AsyncCx) -> LocalBoxFuture<'static, CmdResult> {
        let (pkg, core) = (self.clone(), core.clone());
        Box::pin(async move {
            core.update(|cx| pkg.request_load(cx))?;
            match pkg.settled(&core).await {
                Some(Stage::Failed(why)) => Err(CmdError::Reported(failed_to_load(&pkg.name, &why).into())),
                Some(_) => Ok(()),
                None => Err(CmdError::user(format!("package {} was removed", pkg.name))),
            }
        })
    }
}

/// Replay through the bus so the usual scope and name filters still apply.
pub(crate) fn replay(cx: &mut Cx<'_>, unit: UnitId, kind: EventKind, mut args: Vec<Value>) {
    let buffer = args.first().and_then(Value::as_buffer);
    if !args.is_empty() {
        args.remove(0);
    }
    bus::deliver_owned(cx, unit, kind, buffer, args);
}

pub(crate) fn command(
    reg: &mut Registrar<'_>,
    pkg: &Rc<dyn LazyPackage>,
    command: &str,
    problems: &mut Vec<String>,
) {
    let doc = format!("Load the package {}, then run its `{command}`.", pkg.name());
    let def = CommandDef::anywhere(command, &doc, Handler::Lazy(Rc::clone(pkg)));
    if let Err(err) = reg.command(def) {
        problems.push(err.to_string());
    }
}

pub(crate) fn bind_keys(
    reg: &mut Registrar<'_>,
    pkg: &Rc<dyn LazyPackage>,
    keys: &[String],
    problems: &mut Vec<String>,
) {
    if keys.is_empty() {
        return;
    }
    let name = format!("pkg.lazy.{}", pkg.name());
    let doc = format!(
        "Load the package {}, then run what it binds the key to.",
        pkg.name()
    );
    let def = CommandDef::at(StaticPlace::Internal, &name, &doc, Handler::Lazy(Rc::clone(pkg)));
    if let Err(err) = reg.command(def) {
        return problems.push(err.to_string());
    }
    for key in keys {
        if let Err(err) = reg.bind("global", key, Binding::command(&name)) {
            problems.push(format!("lazy key `{key}`: {err}"));
        }
    }
}
