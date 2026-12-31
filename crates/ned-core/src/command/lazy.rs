// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Load before an input affects prefixes, transients or macros. Named calls keep their
//! command id so they run the definition installed by the package.

use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, CommandId, InvocationId, ViewId};
use smallvec::SmallVec;

use super::args::cancellable;
use super::def::{CmdError, CmdResult, Handler};
use super::invocation::Invocation;
use super::place::CommandPlace;
use crate::cx::AsyncCx;
use crate::editor::Editor;
use crate::prompt::launch::origin_window;
use crate::redisplay::modeline::RunningActivity;

pub trait LazyPackage {
    fn name(&self) -> &str;

    /// Join any load in progress. Reloading may install new lazy bindings before this returns.
    /// Load failures are already reported. Removal is a user error.
    fn load(&self, core: &AsyncCx) -> LocalBoxFuture<'static, CmdResult>;
}

pub(crate) fn package_of(ed: &Editor, command: CommandId) -> Option<Rc<dyn LazyPackage>> {
    let mut def = ed.reg.commands.get(command)?;
    loop {
        match &def.handler {
            Handler::Alias(alias) => def = ed.reg.commands.get(alias.target)?,
            Handler::Lazy(package) => return Some(Rc::clone(package)),
            _ => return None,
        }
    }
}

/// Include the window behind a prompt when checking whether the target changed.
pub(super) type Target = SmallVec<[(ViewId, BufferId); 2]>;

pub(super) fn target_at(ed: &Editor, view: ViewId) -> Target {
    let shown = |view| Some((view, ed.views.get(view)?.buffer));
    let windows = [Some(view), origin_window(ed, view)];
    windows.into_iter().flatten().filter_map(shown).collect()
}

/// Cancelling stops the wait but lets the package finish loading.
pub(crate) async fn load(core: &AsyncCx, package: &dyn LazyPackage, cancel: &CancelToken) -> CmdResult {
    let text = format!("Loading package {}", package.name());
    let loading = RunningActivity::begin_for(core, "pkg", text, Some(cancel))?;
    let loaded = cancellable(cancel, package.load(core)).await;
    loading.end_silently();
    if cancel.is_cancelled() {
        return Err(CmdError::Quit);
    }
    loaded?
}

/// On `true`, look up the key again because loading can change its binding.
pub async fn load_lazy(core: &AsyncCx, inv: &Invocation, command: CommandId) -> Result<bool, CmdError> {
    let Some(package) = core.read(|r| package_of(r.editor(), command))? else {
        return Ok(false);
    };
    load_waiting(core, inv.id, inv.view, command, package).await?;
    Ok(true)
}

/// A placeholder for a lazy key cannot be run by name.
pub(super) async fn load_first(
    core: &AsyncCx,
    id: InvocationId,
    view: ViewId,
    command: CommandId,
) -> CmdResult {
    let waits = core.read(|r| {
        let package = package_of(r.editor(), command)?;
        let place = &r.editor().reg.commands.get(command)?.place;
        Some((package, *place == CommandPlace::Internal))
    })?;
    let Some((package, stands_for_a_key)) = waits else {
        return Ok(());
    };
    Box::pin(load_waiting(core, id, view, command, Rc::clone(&package))).await?;
    if stands_for_a_key {
        return Err(CmdError::user(format!(
            "Package {} is loaded: press the key again",
            package.name()
        )));
    }
    Ok(())
}

/// The invocation holds the input lane while it waits, so what is typed after it stays after it.
async fn load_waiting(
    core: &AsyncCx,
    id: InvocationId,
    view: ViewId,
    command: CommandId,
    mut package: Rc<dyn LazyPackage>,
) -> CmdResult {
    let rt = core.runtime();
    let running = rt.running.borrow().get(id).map(|running| running.cancel.clone());
    let cancel = running.unwrap_or_else(|| CancelToken::quit_scoped(&core.services().interrupt.quit));
    let target = core.read(|r| target_at(r.editor(), view))?;
    loop {
        let kept = rt.gate.keep_until_prompt(id);
        let loaded = load(core, &*package, &cancel).await;
        if kept {
            rt.gate.asks_nothing(id);
        }
        loaded?;
        let (now, waits) = core.read(|r| {
            let ed = r.editor();
            (target_at(ed, view), package_of(ed, command))
        })?;
        if now != target {
            return Err(CmdError::user(format!(
                "Package {} is loaded, but the window shows something else now: try again",
                package.name()
            )));
        }
        // Added or reloaded meanwhile, it waits again.
        match waits {
            Some(again) => package = again,
            None => return Ok(()),
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::cx::Cx;

    type Config = Box<dyn FnOnce(&mut Cx<'_>)>;

    #[derive(Default)]
    pub(crate) struct Package {
        pub(crate) loads: Cell<u32>,
        pub(crate) config: RefCell<Option<Config>>,
    }

    impl LazyPackage for Package {
        fn name(&self) -> &'static str {
            "pack"
        }

        fn load(&self, core: &AsyncCx) -> LocalBoxFuture<'static, CmdResult> {
            self.loads.set(self.loads.get() + 1);
            let (core, config) = (core.clone(), self.config.take());
            Box::pin(async move {
                tokio::task::yield_now().await;
                match config {
                    Some(config) => Ok(core.update(config)?),
                    None => Err(CmdError::Reported("package pack failed to load".into())),
                }
            })
        }
    }
}
