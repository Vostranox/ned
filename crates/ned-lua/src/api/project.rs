// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `root` and `info` read only the cache. `find_root` and `load` can suspend to fill it.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use mlua::{Lua, Table};
use ned_base::{ErrorKind, SubId};
use ned_core::CmdError;
use ned_core::cx::{AsyncCx, Cx};
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::project::config::{self, LOADED_EVENT, LUA_FILE, Policy, ProjectFiles, Task};
use ned_core::project::root;
use ned_core::project::trust::{self, TrustState};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Value};

use super::{calling_task, path_string};
use crate::error;
use crate::unit::{self, UnitOptions};

fn directory(lua: &Lua, api: &str, dir: Option<String>) -> mlua::Result<PathBuf> {
    let dir = match dir {
        Some(dir) => PathBuf::from(dir),
        None => super::update(lua, |cx, _| super::env::default_dir(cx.editor()))?.unwrap_or_default(),
    };
    if ned_platform::fs::ssh::is_absolute(&dir) {
        Ok(dir)
    } else {
        Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("{api}: {} is not an absolute directory", dir.display()),
        ))
    }
}

fn cached(lua: &Lua, dir: Option<String>) -> mlua::Result<Option<String>> {
    let dir = directory(lua, "ned.project.root", dir)?;
    let root = super::core(lua)?
        .read(|r| root::cached_root(r.editor(), &dir))
        .map_err(|err| super::reentrant(lua, err))?;
    Ok(root.flatten().map(|root| path_string(&root.dir)))
}

fn find_root(lua: Lua, dir: Option<String>) -> impl Future<Output = mlua::Result<Option<String>>> {
    let setup =
        calling_task(&lua).and_then(|task| Ok((task, directory(&lua, "ned.project.find_root", dir)?)));
    async move {
        let (task, dir) = setup?;
        if task.cancel.is_cancelled() {
            return Err(error::cancelled());
        }
        Ok(root::find_root(&task.core, &dir)
            .await
            .map_err(|err| error::raise_model(&lua, &err))?
            .map(|root| path_string(&root.dir)))
    }
}

struct Known {
    name: Arc<str>,
    tasks: Vec<Task>,
    untrusted: Vec<String>,
}

fn info_table(lua: &Lua, files: &ProjectFiles, known: Known) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("root", path_string(&files.root))?;
    t.set("name", &*known.name)?;
    let tasks = lua.create_table()?;
    for task in &known.tasks {
        let entry = lua.create_table()?;
        entry.set("name", &*task.name)?;
        entry.set("cmd", &*task.cmd)?;
        entry.set("dir", task.dir.as_deref().map(path_string))?;
        tasks.push(entry)?;
    }
    t.set("tasks", tasks)?;
    t.set(
        "error",
        files
            .snapshot
            .config
            .as_ref()
            .and_then(|c| c.as_ref().err())
            .cloned(),
    )?;
    t.set("untrusted", known.untrusted)?;
    t.set("lua", files.snapshot.lua.is_some())?;
    Ok(t)
}

fn known(cx: &mut Cx<'_>, files: &ProjectFiles) -> Known {
    let pending = trust::pending(cx.editor(), files);
    let untrusted = pending
        .into_iter()
        .filter(|p| trust::state(cx, &files.snapshot.canonical, p) == TrustState::Untrusted)
        .flat_map(|p| p.items)
        .collect();
    Known {
        name: config::name(cx.editor(), files),
        tasks: config::offered_tasks(cx.editor(), files).to_vec(),
        untrusted,
    }
}

fn info(lua: &Lua, dir: Option<String>) -> mlua::Result<Option<Table>> {
    let dir = directory(lua, "ned.project.info", dir)?;
    let root = super::core(lua)?
        .read(|r| root::cached_root(r.editor(), &dir))
        .map_err(|err| super::reentrant(lua, err))?;
    root.flatten().map_or(Ok(None), |root| info_of(lua, &root.dir))
}

fn info_of(lua: &Lua, root: &Path) -> mlua::Result<Option<Table>> {
    let found = super::update(lua, |cx, _| {
        let files = config::files(cx.editor(), root)?;
        let now = known(cx, &files);
        Some((files, now))
    })?;
    found.map(|(files, now)| info_table(lua, &files, now)).transpose()
}

fn load(lua: Lua, dir: Option<String>) -> impl Future<Output = mlua::Result<Option<Table>>> {
    let setup = calling_task(&lua).and_then(|task| Ok((task, directory(&lua, "ned.project.load", dir)?)));
    async move {
        let (task, dir) = setup?;
        let Some(root) = root::find_root(&task.core, &dir)
            .await
            .map_err(|err| error::raise_model(&lua, &err))?
        else {
            return Ok(None);
        };
        match config::load(&task.core, &root).await {
            Ok(_) => info_of(&lua, &root.dir),
            Err(err @ CmdError::Cancelled) => Err(error::raise_model(&lua, &err)),
            Err(_) => Ok(None),
        }
    }
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<Table>> {
    let known = super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            config::known(ed)
                .into_iter()
                .map(|files| (files.root.clone(), config::name(ed, &files)))
                .collect::<Vec<_>>()
        })
        .map_err(|err| super::reentrant(lua, err))?;
    known
        .into_iter()
        .map(|(root, name)| {
            let t = lua.create_table()?;
            t.set("root", path_string(&root))?;
            t.set("name", &*name)?;
            Ok(t)
        })
        .collect()
}

fn on_loaded(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    // The event is about no buffer. Its first argument is nil, the root comes after it.
    let Some(root) = args.iter().find_map(Value::as_str).map(Path::new) else {
        return Ok(Value::Nil);
    };
    let Some(files) = config::files(cx.editor(), root) else {
        return Ok(Value::Nil);
    };
    let key = &files.snapshot.canonical;
    let wanted = files.snapshot.lua.as_ref().filter(|source| {
        config::policy(cx.editor()) == Policy::Trusted && trust::lua_trusted(cx, key, source)
    });
    let Some(lua) = config::project_lua(cx.editor(), key) else {
        return Ok(Value::Nil);
    };
    if lua.source.as_ref() == wanted {
        return Ok(Value::Nil);
    }
    // Book before spawning so another name of the same project cannot start a second run.
    lua.source = wanted.cloned();
    // Withdrawing trust must undo the old script even when no new script will run.
    if let Some(unit) = lua.unit.take() {
        ned_core::unit::rollback(cx, unit);
    }
    if let Some(source) = wanted.cloned() {
        let key = key.clone();
        cx.spawn(TaskScope::Detached, "project.lua", move |core| {
            Box::pin(async move { run_lua(&core, &key, &source) })
        });
    }
    Ok(Value::Nil)
}

/// A run needs both its booking and the current, trusted source. If either goes away while the
/// script runs, roll back what it defined.
fn run_lua(core: &AsyncCx, key: &Path, source: &str) {
    let pending = |cx: &mut Cx<'_>| {
        let current = config::current_snapshot(cx.editor(), key)
            .is_some_and(|snapshot| snapshot.lua.as_deref() == Some(source))
            && config::policy(cx.editor()) == Policy::Trusted
            && trust::lua_trusted(cx, key, source);
        let Some(lua) = config::project_lua(cx.editor(), key) else {
            return false;
        };
        if lua.unit.is_some() || lua.source.as_deref() != Some(source) {
            return false;
        }
        if !current {
            // A later read or grant of trust can schedule these same bytes again.
            lua.source = None;
        }
        current
    };
    if !core.update(pending).unwrap_or(false) {
        return;
    }
    let name = key.join(LUA_FILE);
    let (_, Some(opened)) = unit::run_source_unit(
        core,
        &name.to_string_lossy(),
        source.as_bytes(),
        &UnitOptions::reload(),
    ) else {
        return;
    };
    let _ = core.update(|cx| {
        if pending(cx)
            && let Some(lua) = config::project_lua(cx.editor(), key)
        {
            lua.unit = Some(opened);
        } else {
            ned_core::unit::rollback(cx, opened);
        }
    });
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "project", |vm| {
        let lua = vm.lua();
        let project = vm.namespace("project")?;
        project.set("root", lua.create_function(cached)?)?;
        project.set("find_root", lua.create_async_function(find_root)?)?;
        project.set("info", lua.create_function(info)?)?;
        project.set("load", lua.create_async_function(load)?)?;
        project.set("list", lua.create_function(list)?)
    })?;
    let unit = reg.unit();
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::Feature(Arc::from(LOADED_EVENT)),
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(on_loaded)),
        owner: unit,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_withdrawn_project_booking_cannot_start_lua() {
        let h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.core()
            .update(|cx| cx.editor().ext.insert(crate::Vm::new().expect("VM")))
            .expect("install");
        run_lua(h.core(), Path::new("project"), "project_ran = true");
        let vm = crate::Vm::of(h.core()).expect("VM");
        assert_eq!(
            vm.eval(h.core(), "test", "return project_ran").expect("read"),
            Value::Nil
        );
    }
}
