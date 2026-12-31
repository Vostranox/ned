// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git and `file:` packages. Startup defers network access until `startup.done`.
//! An unreadable lockfile allows existing packages to load but blocks background installs and syncs.

pub mod commands;
pub(crate) mod first_use;
pub mod install;
pub mod lazy;
pub mod lock;
pub mod spec;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::task::Poll;

use mlua::{Function, Lua, Table};
use ned_base::{CancelToken, ErrorKind, SubId, UnitId};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::keymap::places::Wanted;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{TaskScope, waits};
use ned_core::syntax::languages::PackagePacks;
use ned_core::value::{Callback, Value};
use ned_platform::dirs::Dirs;

use self::first_use::{LazyLoad, Stage};
use self::lock::Lockfile;
use self::spec::{Lazy, LazyKey, Source, Spec, Version};
use crate::error::{self, invalid};
use crate::module;
use crate::require;
use crate::unit;
use crate::vm::Vm;

/// `{kind, names}` lists successful checkouts even if the rest of the job failed.
pub const CHANGED_EVENT: &str = "pkg.changed";
pub const PACKAGES_DIR: &str = "packages";

ned_core::declare_options! {
    /// Whether ned installs missing git packages and syncs those that differ from their locked commit.
    /// After startup, ned does both in the background and activates the packages in the running session.
    pub AUTO_INSTALL: bool = "pkg.auto_install", default true, scopes GLOBAL;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    Pending,
    /// No valid build receipt (`pkg.install`), or an inaccessible `file:` path.
    Missing,
    /// The checkout is not at the locked commit (`pkg.sync`).
    Stale,
    Lazy,
    Loading,
    Loaded,
    Failed,
    Disabled,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Missing => "not installed",
            State::Stale => "needs sync",
            State::Lazy => "lazy",
            State::Loading => "loading",
            State::Loaded => "loaded",
            State::Failed => "failed",
            State::Disabled => "disabled",
        }
    }
}

type Registration = (String, u64);

pub(crate) struct Package {
    /// Identifies this registration across waits, even when the replacement has the same spec.
    serial: u64,
    /// The unit that called `add`. An implicit dependency lasts while any package needs it.
    owner: Option<UnitId>,
    implicit: bool,
    /// This checkout is ready, but a dependency has not supplied its modules yet.
    deferred: bool,
    pub(crate) spec: Spec,
    pub(crate) lazy: Lazy,
    pub(crate) config: Option<Function>,
    pub(crate) state: State,
    pub(crate) dir: PathBuf,
    pub(crate) error: Option<String>,
    /// How long its config ran, in milliseconds.
    pub(crate) millis: Option<f64>,
    pub(crate) rev: Option<String>,
    pub(crate) tag: Option<String>,
    /// The unit its config ran as.
    pub(crate) unit: Option<UnitId>,
    pub(crate) stubs: Option<UnitId>,
    pub(crate) keys: Option<UnitId>,
    /// The `package.path` templates it added.
    pub(crate) templates: Option<String>,
    pub(crate) load: LazyLoad,
}

impl Package {
    fn needs(&self, name: &str, source: &Source) -> bool {
        self.spec.deps.iter().any(|(n, s)| n == name && s == source)
    }

    fn registration(&self) -> Registration {
        (self.spec.name.clone(), self.serial)
    }

    pub(crate) fn settle(&mut self, state: State) {
        self.state = state;
        self.deferred = false;
        self.load.settle();
    }

    fn stage(&self) -> Stage {
        match self.state {
            State::Lazy => Stage::Lazy,
            State::Pending | State::Loading => Stage::Busy,
            State::Loaded => Stage::Loaded,
            State::Missing | State::Stale | State::Failed | State::Disabled => {
                let why = self.error.as_deref().unwrap_or(self.state.name());
                Stage::Failed(why.to_owned())
            }
        }
    }
}

/// Work on one package within a job. Withdrawing the spec stops this part only.
struct Running {
    spec: Spec,
    cancel: CancelToken,
}

#[derive(Default)]
pub(crate) struct Packages {
    pub(crate) list: RefCell<Vec<Package>>,
    serial: Cell<u64>,
    loading: Cell<bool>,
    /// The packages to install in the background once `startup.done` fires.
    waiting: RefCell<Vec<Registration>>,
    pub(crate) updates: RefCell<Rc<[commands::Review]>>,
    /// An addition makes the cleaner's directory snapshot obsolete, even after it reached the I/O pool.
    pub(crate) cleaning: RefCell<Option<ned_base::CancelToken>>,
    /// Only one job at a time may change the shared checkouts or lockfile.
    jobs: futures_util::lock::Mutex<()>,
    running: RefCell<Weak<Running>>,
    /// A loader and a job may run together, but never in the same checkout.
    busy: RefCell<HashSet<PathBuf>>,
    ready: crate::task::Waiters,
}

struct Checkout<'a>(&'a Packages, PathBuf);

impl Drop for Checkout<'_> {
    fn drop(&mut self) {
        self.0.busy.borrow_mut().remove(&self.1);
        self.0.ready.wake();
    }
}

impl Packages {
    pub(crate) fn of(lua: &Lua) -> mlua::Result<Rc<Packages>> {
        lua.app_data_ref::<Rc<Packages>>()
            .map(|p| Rc::clone(&p))
            .ok_or_else(|| mlua::Error::runtime("ned.pkg is not installed"))
    }

    pub(crate) fn of_core(core: &AsyncCx) -> Result<Rc<Packages>, ned_core::CmdError> {
        let vm = Vm::of(core).ok_or_else(|| ned_core::CmdError::user("no Lua VM"))?;
        Packages::of(vm.lua()).map_err(|err| ned_core::CmdError::user(err.to_string()))
    }

    pub(crate) fn of_editor(ed: &ned_core::Editor) -> Result<Rc<Packages>, ned_core::CmdError> {
        let vm = ed
            .ext
            .get::<Vm>()
            .ok_or_else(|| ned_core::CmdError::user("no Lua VM"))?;
        Packages::of(vm.lua()).map_err(|err| ned_core::CmdError::user(err.to_string()))
    }

    pub(crate) fn with<R>(&self, name: &str, f: impl FnOnce(&mut Package) -> R) -> Option<R> {
        self.list
            .borrow_mut()
            .iter_mut()
            .find(|p| p.spec.name == name)
            .map(f)
    }

    fn current<R>(&self, name: &str, serial: u64, f: impl FnOnce(&mut Package) -> R) -> Option<R> {
        self.with(name, |p| (p.serial == serial).then(|| f(p))).flatten()
    }

    fn compatible(&self, spec: &Spec) -> bool {
        self.with(&spec.name, |p| {
            p.spec.enabled && p.spec.source == spec.source && p.spec.version == spec.version
        }) == Some(true)
    }

    /// A build can finish between the rollback of init.lua and the next run of it.
    async fn still_requested(&self, core: &AsyncCx, spec: &Spec) -> bool {
        let wait = self.ready.register();
        poll_fn(|cx| {
            if self.compatible(spec) {
                return Poll::Ready(true);
            }
            if core.read(|r| unit::reloading(r.editor())).unwrap_or(false) {
                let _ = core.update(|cx| unit::apply_after_reload(cx, "pkg", check_running));
                return wait.pending(cx);
            }
            Poll::Ready(false)
        })
        .await
    }

    fn start_work(&self, spec: &Spec, cancel: &CancelToken) -> Rc<Running> {
        let work = Rc::new(Running {
            spec: spec.clone(),
            cancel: cancel.child(),
        });
        self.running.replace(Rc::downgrade(&work));
        work
    }

    pub(crate) fn lazy_load<R>(
        &self,
        name: &str,
        serial: u64,
        f: impl FnOnce(Stage, &mut LazyLoad) -> R,
    ) -> Option<R> {
        self.current(name, serial, |p| f(p.stage(), &mut p.load))
    }

    fn try_checkout(&self, dir: &Path) -> Option<Checkout<'_>> {
        self.busy
            .borrow_mut()
            .insert(dir.to_owned())
            .then(|| Checkout(self, dir.to_owned()))
    }

    async fn checkout(&self, dir: &Path) -> Checkout<'_> {
        let wait = self.ready.register();
        poll_fn(|cx| {
            self.try_checkout(dir)
                .map_or_else(|| wait.pending(cx), Poll::Ready)
        })
        .await
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.list.borrow().iter().map(|p| p.spec.name.clone()).collect()
    }

    pub(crate) async fn job(&self, core: &AsyncCx, what: &str) -> futures_util::lock::MutexGuard<'_, ()> {
        if let Some(guard) = self.jobs.try_lock() {
            return guard;
        }
        commands::log(core, &format!("{what}: waits for the package job that runs"));
        self.jobs.lock().await
    }
}

fn strings(lua: &Lua, t: &Table, key: &str) -> mlua::Result<Vec<String>> {
    match t.get::<mlua::Value>(key)? {
        mlua::Value::Nil => Ok(Vec::new()),
        mlua::Value::Table(list) => list.sequence_values::<String>().collect(),
        _ => Err(invalid(
            lua,
            format!("ned.pkg.add: `{key}` is no list of strings"),
        )),
    }
}

fn lazy_of(lua: &Lua, spec: &Table) -> mlua::Result<Lazy> {
    let Some(t) = spec.get::<Option<Table>>("lazy")? else {
        return Ok(Lazy::default());
    };
    crate::api::refuse_unknown(
        lua,
        &t,
        &["commands", "modes", "events", "keys"],
        "ned.pkg.add: lazy",
    )?;
    let mut keys = Vec::new();
    if let Some(list) = t.get::<Option<Table>>("keys")? {
        for entry in list.sequence_values::<Table>() {
            let entry = entry?;
            let word = |i: i64| entry.get::<Option<String>>(i);
            match (word(1)?, word(2)?, word(3)?) {
                (Some(map), Some(keys_text), Some(command)) => keys.push(LazyKey {
                    map,
                    keys: keys_text,
                    command,
                }),
                _ => return Err(invalid(lua, "ned.pkg.add: a lazy key is {map, keys, command}")),
            }
        }
    }
    Ok(Lazy {
        commands: strings(lua, &t, "commands")?,
        modes: strings(lua, &t, "modes")?,
        manifest_modes: Vec::new(),
        events: strings(lua, &t, "events")?,
        keys,
        global_keys: Vec::new(),
    })
}

const SPEC_FIELDS: [&str; 7] = ["name", "version", "enabled", "deps", "lazy", "build", "config"];

fn config_dir(lua: &Lua) -> mlua::Result<PathBuf> {
    let core = crate::api::core(lua)?;
    core.read(|r| unit::config_dir(r.editor()))
        .map_err(|err| crate::api::reentrant(lua, err))
        .map(Option::unwrap_or_default)
}

fn checkout_root(ed: &ned_core::Editor) -> Option<PathBuf> {
    ed.ext.get::<Dirs>().map(|d| d.data().join(PACKAGES_DIR))
}

fn checkout_dir(lua: &Lua, name: &str) -> mlua::Result<PathBuf> {
    let core = crate::api::core(lua)?;
    let root = core
        .read(|r| checkout_root(r.editor()))
        .map_err(|err| crate::api::reentrant(lua, err))?
        .ok_or_else(|| {
            error::raise(
                lua,
                ErrorKind::Unsupported,
                "ned.pkg.add: this ned has no data directory",
            )
        })?;
    Ok(root.join(name))
}

pub(crate) fn check_spec_fields(lua: &Lua, t: &Table, fields: &[&str]) -> mlua::Result<()> {
    for pair in t.pairs::<mlua::Value, mlua::Value>() {
        let (key, _) = pair?;
        let known = match &key {
            mlua::Value::Integer(1) => true,
            mlua::Value::String(s) => fields.iter().any(|f| s.as_bytes().as_ref() == f.as_bytes()),
            _ => false,
        };
        if !known {
            return Err(invalid(
                lua,
                format!(
                    "ned.pkg.add: unknown field `{}` (it reads [1], {})",
                    crate::api::field_name(&key),
                    fields.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

fn parse_spec(lua: &Lua, t: &Table, base: &Path) -> mlua::Result<Vec<Package>> {
    check_spec_fields(lua, t, &SPEC_FIELDS)?;
    let text: String = t
        .get::<Option<String>>(1)?
        .ok_or_else(|| invalid(lua, "ned.pkg.add: give the source first (\"github:owner/repo\")"))?;
    let source =
        spec::parse_source(&text, base).map_err(|err| invalid(lua, format!("ned.pkg.add: {err}")))?;
    let name = t
        .get::<Option<String>>("name")?
        .unwrap_or_else(|| spec::default_name(&source));
    if !spec::valid_name(&name) {
        return Err(invalid(
            lua,
            format!(
                "ned.pkg.add: `{name}` is no package name (letters, digits, `-`, `_` and `.`, no leading dot)"
            ),
        ));
    }
    let version_text = t.get::<Option<String>>("version")?;
    let version = spec::parse_version(version_text.as_deref())
        .map_err(|err| invalid(lua, format!("ned.pkg.add: {err}")))?;
    let mut deps = Vec::new();
    for dep in strings(lua, t, "deps")? {
        let source =
            spec::parse_source(&dep, base).map_err(|err| invalid(lua, format!("ned.pkg.add: dep {err}")))?;
        let dep_name = spec::default_name(&source);
        if !spec::valid_name(&dep_name) {
            return Err(invalid(
                lua,
                format!("ned.pkg.add: dep `{dep}` gives no package name (`{dep_name}`)"),
            ));
        }
        deps.push((dep_name, source));
    }
    let spec = Spec {
        name,
        source,
        version_text,
        version,
        enabled: t.get::<Option<bool>>("enabled")?.unwrap_or(true),
        deps,
        lazy: lazy_of(lua, t)?,
        build: strings(lua, t, "build")?,
    };
    let modes: Vec<&str> = spec.lazy.modes.iter().map(String::as_str).collect();
    if !modes.is_empty() {
        module::mention(lua, Wanted::Mode, &modes)?;
    }
    let config = t.get::<Option<Function>>("config")?;
    let packages = Packages::of(lua)?;
    let mut prepared = Vec::new();
    for (name, source) in &spec.deps {
        let known = packages
            .list
            .borrow()
            .iter()
            .chain(&prepared)
            .any(|p| p.spec.name == *name && (!p.implicit || p.spec.enabled || !spec.enabled));
        if !known {
            let dep = dependency(name, source, spec.enabled);
            prepared.push(prepare(lua, dep, None, true)?);
        }
    }
    prepared.push(prepare(lua, spec, config, false)?);
    Ok(prepared)
}

fn dependency(name: &str, source: &Source, enabled: bool) -> Spec {
    Spec {
        name: name.to_owned(),
        source: source.clone(),
        version_text: None,
        version: Version::Default,
        enabled,
        deps: Vec::new(),
        lazy: Lazy::default(),
        build: Vec::new(),
    }
}

fn prepare(lua: &Lua, spec: Spec, config: Option<Function>, implicit: bool) -> mlua::Result<Package> {
    let dir = match &spec.source {
        Source::Local(dir) => dir.clone(),
        Source::Git(_) => checkout_dir(lua, &spec.name)?,
    };
    validate_dir(lua, &dir)?;
    let packages = Packages::of(lua)?;
    Ok(pending(&packages, spec, dir, config, implicit))
}

fn pending(
    packages: &Packages,
    spec: Spec,
    dir: PathBuf,
    config: Option<Function>,
    implicit: bool,
) -> Package {
    let serial = packages.serial.get() + 1;
    packages.serial.set(serial);
    Package {
        serial,
        owner: None,
        implicit,
        deferred: false,
        lazy: spec.lazy.clone(),
        spec,
        config,
        state: State::Pending,
        dir,
        error: None,
        millis: None,
        rev: None,
        tag: None,
        unit: None,
        stubs: None,
        keys: None,
        templates: None,
        load: LazyLoad::default(),
    }
}

/// Remove the registration before rolling back its units. Those units can own other packages.
fn forget(cx: &mut Cx<'_>, lua: &Lua, packages: &Rc<Packages>, serial: u64) {
    let gone = {
        let mut list = packages.list.borrow_mut();
        let Some(index) = list.iter().position(|p| p.serial == serial) else {
            return;
        };
        list.remove(index)
    };
    packages.waiting.borrow_mut().retain(|(_, id)| *id != serial);
    packages.ready.wake();
    for unit in [gone.unit, gone.stubs, gone.keys].into_iter().flatten() {
        ned_core::unit::rollback(cx, unit);
    }
    if let Some(templates) = gone.templates {
        unload(cx, lua, &gone.spec.name, &templates, &gone.dir);
    }

    // Another unit can still need the same source. Keep only the dependency it asked
    // for, without the departing unit's config, build or triggers.
    let name = &gone.spec.name;
    let source = &gone.spec.source;
    if !gone.implicit
        && packages.with(name, |_| ()).is_none()
        && packages
            .list
            .borrow()
            .iter()
            .any(|p| p.spec.enabled && p.needs(name, source))
    {
        let spec = dependency(name, source, true);
        let dep = pending(packages, spec, gone.dir, None, true);
        packages.list.borrow_mut().push(dep);
        start_loader(cx, packages);
    }
    for (name, source) in &gone.spec.deps {
        let unused = !packages
            .list
            .borrow()
            .iter()
            .any(|p| p.spec.enabled && p.needs(name, source));
        if unused
            && let Some((true, serial)) =
                packages.with(name, |p| (p.implicit && p.spec.source == *source, p.serial))
        {
            forget(cx, lua, packages, serial);
        }
    }

    unit::apply_after_reload(cx, "pkg", check_running);
}

/// Wait for reload to finish before cancelling builds. It may add the same package again.
fn check_running(cx: &mut Cx<'_>) {
    let Ok(packages) = Packages::of_editor(cx.editor()) else {
        return;
    };
    if let Some(work) = packages.running.borrow().upgrade()
        && !packages.compatible(&work.spec)
    {
        work.cancel.cancel();
    }
    packages.ready.wake();
}

fn record(cx: &mut Cx<'_>, packages: &Rc<Packages>, owner: UnitId, serial: u64) {
    let packages = Rc::clone(packages);
    cx.editor().units.record(
        owner,
        Box::new(move |cx| {
            if let Some(vm) = cx.editor().ext.get::<Vm>().cloned() {
                forget(cx, vm.lua(), &packages, serial);
            }
        }),
    );
}

/// Validate the spec and all dependencies before replacing any package.
pub fn add(lua: &Lua, t: &Table) -> mlua::Result<()> {
    let base = config_dir(lua)?;
    let prepared = parse_spec(lua, t, &base)?;
    // The two loaders share a namespace, including implicit dependencies.
    if let Some(local) = prepared
        .iter()
        .find(|p| crate::plugin::local::has(lua, &p.spec.name))
    {
        return Err(invalid(
            lua,
            format!(
                "ned.pkg.add: package {} is already added from a directory",
                local.spec.name
            ),
        ));
    }
    let packages = Packages::of(lua)?;
    crate::api::update(lua, |cx, shared| {
        for mut package in prepared {
            let name = &package.spec.name;
            let old = packages.with(name, |p| (p.serial, p.owner));
            if !package.implicit {
                let mut owner = shared.units.recording();
                // A config that replaces itself is about to roll back. The replacement
                // still belongs to the unit that added the package.
                if owner.is_some_and(|id| unit::package_name(cx.editor(), id).as_ref() == Some(name)) {
                    owner = old.and_then(|(_, owner)| owner);
                }
                package.owner = owner;
                if let Some(owner) = owner {
                    record(cx, &packages, owner, package.serial);
                }
            }
            packages.list.borrow_mut().push(package);
            if let Some((serial, _)) = old {
                forget(cx, lua, &packages, serial);
            }
        }
        start_loader(cx, &packages);
    })
}

pub(crate) fn has(lua: &Lua, name: &str) -> bool {
    Packages::of(lua).is_ok_and(|packages| packages.list.borrow().iter().any(|p| p.spec.name == name))
}

/// Template delimiters cannot be escaped inside a package directory.
pub(crate) fn validate_dir(lua: &Lua, dir: &Path) -> mlua::Result<()> {
    if ned_platform::path::shown(dir).contains([';', '?']) {
        return Err(invalid(
            lua,
            "ned.pkg.add: a directory in package.path cannot contain ; or ?",
        ));
    }
    Ok(())
}

pub(crate) fn templates(dir: &Path) -> String {
    let lua = dir.join("lua");
    format!("{0}/?.lua;{0}/?/init.lua", ned_platform::path::shown(&lua))
}

pub(crate) fn add_templates(lua: &Lua, templates: &str) -> mlua::Result<()> {
    let package: Table = lua.globals().get("package")?;
    let path: String = package.raw_get::<Option<String>>("path")?.unwrap_or_default();
    let joined = if path.is_empty() {
        templates.to_owned()
    } else {
        format!("{path};{templates}")
    };
    package.raw_set("path", joined)
}

fn remove_templates(lua: &Lua, templates: &str) -> mlua::Result<()> {
    let package: Table = lua.globals().raw_get("package")?;
    let path: String = package.raw_get::<Option<String>>("path")?.unwrap_or_default();
    let mut kept: Vec<_> = path.split(';').collect();
    // Each registration appends one copy. Leave earlier user entries in place.
    for template in templates.split(';') {
        if let Some(i) = kept.iter().rposition(|entry| *entry == template) {
            kept.remove(i);
        }
    }
    package.raw_set("path", kept.join(";"))
}

fn schedule(core: &AsyncCx, packages: &Rc<Packages>) {
    if let Err(err) = core.update(|cx| start_loader(cx, packages)) {
        tracing::error!(target: "ned_lua", "cannot start the package loader: {err}");
    }
}

/// The running loader picks up packages added by another package's config.
fn start_loader(cx: &mut Cx<'_>, packages: &Rc<Packages>) {
    if packages.loading.replace(true) {
        packages.ready.wake();
        return;
    }
    let packages = Rc::clone(packages);
    unit::defer_keymap_checks(cx.editor());
    cx.spawn(TaskScope::Detached, "pkg.load", move |core| {
        Box::pin(async move {
            load_pending(&core, &packages).await;
            packages.loading.set(false);
            let _ = core.update(|cx| unit::finish_keymap_checks(cx.editor(), &mut []));
        })
    });
}

pub(crate) fn lock_path(core: &AsyncCx) -> Option<PathBuf> {
    core.read(|r| unit::config_dir(r.editor()))
        .ok()
        .flatten()
        .map(|dir| lock::path_in(&dir))
}

pub(crate) async fn read_lock(core: &AsyncCx) -> Result<Lockfile, String> {
    match lock_path(core) {
        Some(path) => lock::read(core, &path).await,
        None => Ok(Lockfile::default()),
    }
}

/// Only an admitted dependency has put its modules on the search path and filled the cache.
/// Keep a failed dependent eligible for another look when the dependency is repaired.
fn defer(list: &mut [Package], index: usize) -> bool {
    let mut waiting = None;
    for (name, source) in &list[index].spec.deps {
        let dep = list.iter().find(|p| p.spec.name == *name);
        match dep {
            Some(p) if p.spec.source != *source => {
                waiting = Some((State::Failed, format!("dependency {name}: different source")));
                break;
            }
            Some(p) if matches!(p.state, State::Loaded | State::Lazy) => continue,
            Some(p)
                if p.state == State::Pending
                    || (!matches!(p.state, State::Failed | State::Disabled) && p.error.is_none()) =>
            {
                waiting = Some((State::Pending, format!("dependency {name}: {}", p.state.name())));
            }
            _ => {
                let why = dep.map_or("missing", |p| p.error.as_deref().unwrap_or(p.state.name()));
                waiting = Some((State::Failed, format!("dependency {name}: {why}")));
                break;
            }
        }
    }
    let package = &mut list[index];
    if let Some((state, why)) = waiting {
        package.settle(state);
        package.deferred = true;
        package.error = Some(why);
        return true;
    }
    if package.deferred {
        package.settle(State::Pending);
        package.error = None;
    }
    false
}

fn resume_dependents(core: &AsyncCx, packages: &Rc<Packages>) {
    if packages.list.borrow().iter().any(|p| p.deferred) {
        schedule(core, packages);
    }
}

/// A later registration can repair a dependency. Only report failures still
/// deferred at the end of the check. Direct refusals clear `deferred`.
pub(crate) fn report_failed_dependencies(core: &AsyncCx) {
    let Ok(packages) = Packages::of_core(core) else {
        return;
    };
    for p in packages.list.borrow().iter() {
        if p.deferred
            && p.state == State::Failed
            && let Some(why) = &p.error
        {
            unit::package_refused(core, &unit_name(&p.spec.name), &p.dir, why);
        }
    }
}

async fn load_pending(core: &AsyncCx, packages: &Rc<Packages>) {
    let wait = packages.ready.register();
    loop {
        // Skip an unfinished checkout, even if it was registered first. An addition or
        // a completed checkout wakes the loader when nothing else is ready.
        let pending = poll_fn(|cx| {
            let mut pending = Vec::new();
            let mut blocked = false;
            let mut list = packages.list.borrow_mut();
            for index in 0..list.len() {
                if list[index].deferred && defer(&mut list, index) {
                    continue;
                }
                let p = &list[index];
                if p.state != State::Pending {
                    continue;
                }
                if let Some(guard) = packages.try_checkout(&p.dir) {
                    pending.push((p.spec.name.clone(), p.serial, guard));
                } else {
                    blocked = true;
                }
            }
            if blocked && pending.is_empty() {
                return wait.pending(cx);
            }
            Poll::Ready(pending)
        })
        .await;
        if pending.is_empty() {
            return;
        }
        load_ready(core, packages, pending).await;
    }
}

/// Read the lock after claiming the checkouts so it agrees with their receipts.
async fn load_ready(core: &AsyncCx, packages: &Rc<Packages>, pending: Vec<(String, u64, Checkout<'_>)>) {
    let (lock, unreadable) = match read_lock(core).await {
        Ok(lock) => (lock, None),
        Err(err) => (Lockfile::default(), Some(err)),
    };
    if let Some(err) = &unreadable {
        let _ = core.update(|cx| {
            cx.editor().message(format!(
                "[ned][warning] {err}: no package is installed until it is fixed"
            ));
        });
    }
    let mut background = Vec::new();
    for (name, serial, _checkout) in pending {
        let Some(state) = examine(core, packages, &name, serial, &lock).await else {
            continue;
        };
        match state {
            State::Pending => activate(core, packages, &name, serial).await,
            State::Missing | State::Stale => {
                let what = if state == State::Missing {
                    "not installed (\\[pkg.install])"
                } else {
                    "not at its locked commit (\\[pkg.sync])"
                };
                let _ = core.update(|cx| {
                    cx.editor()
                        .message(format!("[ned][warning] package {name}: {what}"));
                });
                background.push((name, serial));
            }
            _ => {}
        }
    }
    let auto = core
        .read(|r| {
            let ed = r.editor();
            ed.reg
                .options
                .id(AUTO_INSTALL.name)
                .and_then(|id| ned_core::option::store::value(ed, id, None, None).as_bool())
        })
        .ok()
        .flatten()
        .unwrap_or(true);
    if auto && unreadable.is_none() && !background.is_empty() {
        install_later(core, packages, background);
    }
}

async fn examine(
    core: &AsyncCx,
    packages: &Packages,
    name: &str,
    serial: u64,
    lock: &Lockfile,
) -> Option<State> {
    let (enabled, source, dir) = packages.current(name, serial, |p| {
        (p.spec.enabled, p.spec.source.clone(), p.dir.clone())
    })?;
    let locked = lock.packages.get(name);
    let mut receipt = None;
    let state = if !enabled {
        State::Disabled
    } else if let Source::Git(url) = source {
        receipt = match install::inspect(core, &dir, &url, locked).await {
            Ok(entry) => entry,
            Err(why) => {
                packages.current(name, serial, |_| ())?;
                refuse(core, packages, name, &dir, &why);
                return Some(State::Failed);
            }
        };
        match (&receipt, locked) {
            (None, _) => State::Missing,
            (Some(built), Some(entry)) if built.rev != entry.rev => State::Stale,
            _ => State::Pending,
        }
    } else if core.services().vfs.stat(&dir).await.is_ok() {
        State::Pending
    } else {
        State::Missing
    };
    packages.current(name, serial, |p| {
        p.settle(state);
        p.tag = receipt.as_ref().and_then(|entry| entry.tag.clone());
        p.rev = receipt.map(|entry| entry.rev);
        state
    })
}

fn install_later(core: &AsyncCx, packages: &Rc<Packages>, names: Vec<Registration>) {
    let _ = core.update(|cx| {
        if starting(cx.editor()) {
            packages.waiting.borrow_mut().extend(names);
        } else {
            spawn_install(cx, packages, names);
        }
    });
}

fn starting(ed: &ned_core::Editor) -> bool {
    ed.phase() == Default::default()
}

/// A command may have installed or synced these packages while the job waited.
fn spawn_install(cx: &mut Cx<'_>, packages: &Rc<Packages>, names: Vec<Registration>) {
    let packages = Rc::clone(packages);
    cx.spawn(TaskScope::Detached, "pkg.auto_install", move |core| {
        Box::pin(async move {
            let _job = packages.job(&core, "pkg.auto_install").await;
            let in_state = |state: State| -> Vec<Registration> {
                names
                    .iter()
                    .filter(|(name, serial)| packages.current(name, *serial, |p| p.state) == Some(state))
                    .cloned()
                    .collect()
            };
            let (missing, stale) = (in_state(State::Missing), in_state(State::Stale));
            if missing.is_empty() && stale.is_empty() {
                return;
            }
            // Only an idle quit reaches this wait. A quit of a command queued behind us
            // belongs to that command, even after the input gate opens.
            let cancel = CancelToken::detached();
            let stop = cancel.clone();
            let Ok(_wait) = core.update(|cx| {
                let id = waits::push(
                    cx,
                    waits::Wait {
                        frame: None,
                        source: "pkg.auto_install",
                        text: None,
                        key: None,
                        ended: Rc::new(move |_, _| {
                            stop.cancel();
                            true
                        }),
                    },
                );
                waits::EntryGuard::new(cx, move |cx| waits::leave(cx, id))
            }) else {
                return;
            };
            for (names, kind) in [(missing, "install"), (stale, "sync")] {
                if !names.is_empty()
                    && !cancel.is_cancelled()
                    && let Err(err) = commands::install_all(&core, &packages, &names, kind, &cancel).await
                    && !matches!(err, ned_core::CmdError::Cancelled)
                {
                    let _ = core.update(|cx| cx.editor().report_error("pkg.auto_install", &err));
                }
            }
        })
    });
}

fn at_startup(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, ned_core::CmdError> {
    let Ok(packages) = Packages::of_editor(cx.editor()) else {
        return Ok(Value::Nil);
    };
    let names = packages.waiting.take();
    if !names.is_empty() {
        spawn_install(cx, &packages, names);
    }
    Ok(Value::Nil)
}

fn retire(core: &AsyncCx, packages: &Packages, name: &str, serial: u64) {
    let Some(units) = packages.current(name, serial, |p| {
        p.millis = None;
        [p.unit.take(), p.stubs.take(), p.keys.take()]
    }) else {
        return;
    };
    let _ = core.update(|cx| {
        for unit in units.into_iter().flatten() {
            ned_core::unit::rollback(cx, unit);
        }
    });
}

/// A missing or refused checkout must stop supplying modules to `require`.
fn deactivate(core: &AsyncCx, packages: &Packages, name: &str, serial: u64) {
    retire(core, packages, name, serial);
    let Some((Some(templates), dir)) =
        packages.current(name, serial, |p| (p.templates.take(), p.dir.clone()))
    else {
        return;
    };
    if let Some(vm) = Vm::of(core) {
        let _ = core.update(|cx| unload(cx, vm.lua(), name, &templates, &dir));
    }
}

pub(crate) fn unload(cx: &mut Cx<'_>, lua: &Lua, name: &str, templates: &str, dir: &Path) {
    language_packs(cx, name, None);
    if let Err(err) = remove_templates(lua, templates) {
        tracing::warn!(target: "ned_lua", "restoring package.path: {err}");
    }
    // Unit rollback already removed the departing package's own modules.
    // Other names can still use this directory, including through a file: spec.
    if crate::plugin::local::Packages::of(lua).is_ok_and(|packages| {
        packages
            .list
            .borrow()
            .iter()
            .any(|p| p.dir == dir && p.templates.is_some())
    }) || Packages::of(lua).is_ok_and(|packages| {
        packages
            .list
            .borrow()
            .iter()
            .any(|p| p.dir == dir && p.templates.is_some())
    }) {
        return;
    }
    if let Err(err) = require::forget_under(lua, &dir.join("lua")) {
        tracing::warn!(target: "ned_lua", "unloading {name}: {err}");
    }
}

/// Startup, reload and live checkouts all admit the manifest before exposing a revision.
pub(crate) async fn activate(core: &AsyncCx, packages: &Rc<Packages>, name: &str, serial: u64) {
    let Some(vm) = Vm::of(core) else { return };
    let blocked = || {
        let mut list = packages.list.borrow_mut();
        let index = list.iter().position(|p| p.serial == serial);
        index.is_none_or(|i| defer(&mut list, i))
    };
    if blocked() {
        deactivate(core, packages, name, serial);
        return;
    }
    let Some((dir, mut lazy, replacing)) = packages
        .current(name, serial, |p| {
            p.spec
                .enabled
                .then(|| (p.dir.clone(), p.spec.lazy.clone(), p.templates.is_some()))
        })
        .flatten()
    else {
        return;
    };
    retire(core, packages, name, serial);
    let admission = admit(core, &dir, &mut lazy).await;
    if packages.current(name, serial, |_| ()).is_none() {
        return;
    }
    if let Err(why) = admission {
        deactivate(core, packages, name, serial);
        let path = dir.join(crate::plugin::manifest::FILE);
        refuse(core, packages, name, &path, &why);
        return;
    }
    let added = packages.current(name, serial, |p| -> mlua::Result<()> {
        if p.templates.is_none() {
            let t = templates(&p.dir);
            add_templates(vm.lua(), &t)?;
            p.templates = Some(t);
        }
        p.lazy = lazy.clone();
        p.error = None;
        Ok(())
    });
    if let Some(Err(err)) = added {
        refuse(core, packages, name, &dir, &err.to_string());
        return;
    }
    if replacing {
        require::refresh_checkout(core, dir.join("lua")).await;
    } else {
        require::refresh(core).await;
    }
    if blocked() {
        deactivate(core, packages, name, serial);
        return;
    }
    announce(core, name, &dir, &unit_name(name));
    if packages.current(name, serial, |_| ()).is_none() {
        return;
    }
    if lazy.any() {
        lazy::install_triggers(core, packages, name, &lazy);
    } else {
        run_config(core, packages, name);
    }
}

/// Read the manifest into a private copy of the triggers while the registration can still change.
async fn admit(core: &AsyncCx, dir: &Path, lazy: &mut Lazy) -> Result<(), String> {
    let vfs = Arc::clone(&core.services().vfs);
    let text = match vfs.read(&dir.join(crate::plugin::manifest::FILE)).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };
    let manifest = crate::plugin::manifest::parse(&text).map_err(|err| err.to_string())?;
    manifest
        .admit(crate::plugin::API_VERSION)
        .map_err(|err| err.to_string())?;
    let triggers = manifest.lazy;
    for (mode, line) in triggers.modes.into_iter().zip(triggers.mode_lines) {
        let mode = mode.into_inner();
        if !lazy.modes.contains(&mode) {
            lazy.modes.push(mode.clone());
            lazy.manifest_modes.push((mode, line));
        }
    }
    for (into, from) in [
        (&mut lazy.commands, triggers.commands),
        (&mut lazy.events, triggers.events),
    ] {
        for trigger in from {
            if !into.contains(&trigger) {
                into.push(trigger);
            }
        }
    }
    lazy.add_global_keys(triggers.keys);
    Ok(())
}

fn refuse(core: &AsyncCx, packages: &Packages, name: &str, path: &Path, why: &str) {
    packages.with(name, |p| {
        p.settle(State::Failed);
        p.error = Some(why.to_owned());
    });
    unit::package_refused(core, &unit_name(name), path, why);
    let line = format!("[ned][error] package {name} refused: {why}");
    let reported = core.update(|cx| cx.editor().message(line));
    if let Err(err) = reported {
        tracing::error!(target: "ned_lua", "cannot report a refused package: {err}");
    }
}

pub(crate) async fn reload(core: &AsyncCx, name: &str) -> Result<(), ned_core::CmdError> {
    let packages = core
        .read(|r| Packages::of_editor(r.editor()))
        .map_err(|err| ned_core::CmdError::user(err.to_string()))??;
    let gone = || ned_core::CmdError::user(format!("No package {name}"));
    let (serial, dir) = packages
        .with(name, |p| (p.serial, p.dir.clone()))
        .ok_or_else(gone)?;
    let ready = packages
        .jobs
        .try_lock()
        .and_then(|job| packages.try_checkout(&dir).map(|checkout| (job, checkout)));
    let (_job, _checkout) = match ready {
        Some(guards) => guards,
        None => {
            let _activity = commands::progress(core, "pkg.reload")?;
            let cancel = ned_base::CancelToken::quit_scoped(&core.services().interrupt.quit);
            ned_core::command::cancellable(&cancel, async {
                let job = packages.job(core, "pkg.reload").await;
                (job, packages.checkout(&dir).await)
            })
            .await?
        }
    };
    let lock = read_lock(core).await.map_err(ned_core::CmdError::user)?;
    let state = examine(core, &packages, name, serial, &lock)
        .await
        .ok_or_else(gone)?;
    if state != State::Pending {
        deactivate(core, &packages, name, serial);
        resume_dependents(core, &packages);
        return Err(ned_core::CmdError::user(format!(
            "Package {name}: {}",
            state.name()
        )));
    }
    activate(core, &packages, name, serial).await;
    resume_dependents(core, &packages);
    let (state, error) = packages
        .current(name, serial, |p| (p.state, p.error.clone()))
        .ok_or_else(gone)?;
    let message = match state {
        State::Failed => format!("Reloading {name} failed: {}", error.unwrap_or_default()),
        _ => format!("Reloaded {name}"),
    };
    core.update(|cx| cx.editor().message(message))?;
    Ok(())
}

/// Language packs in `<dir>/languages/*/` are defined on this event.
pub(crate) const ACTIVATED: &str = "pkg.activated";

fn language_packs(cx: &mut Cx<'_>, name: &str, source: Option<(&Path, &str)>) {
    if let Some(&PackagePacks(update)) = cx.editor().ext.get::<PackagePacks>() {
        update(cx, name, source);
    }
}

pub(crate) fn announce(core: &AsyncCx, name: &str, dir: &Path, unit: &str) {
    let spec: std::collections::BTreeMap<Arc<str>, Value> = [
        (Arc::from("name"), Value::Str(Arc::from(name))),
        (
            Arc::from("dir"),
            Value::Str(Arc::from(dir.to_string_lossy().as_ref())),
        ),
    ]
    .into_iter()
    .collect();
    let fired = core.update(|cx| {
        language_packs(cx, name, Some((dir, unit)));
        cx.emit(
            EventKind::Feature(Arc::from(ACTIVATED)),
            None,
            vec![Value::Map(Rc::new(spec))],
        );
    });
    if let Err(err) = fired {
        tracing::error!(target: "ned_lua", "cannot announce package {name}: {err}");
    }
}

fn unit_name(name: &str) -> String {
    format!("package {name}")
}

/// If config panics, fail the load and wake its waiters.
struct ConfigRun<'a> {
    packages: &'a Packages,
    name: &'a str,
    serial: u64,
}

impl Drop for ConfigRun<'_> {
    fn drop(&mut self) {
        self.packages.current(self.name, self.serial, |p| {
            if matches!(p.state, State::Pending | State::Loading) {
                p.error = Some(first_use::UNFINISHED.to_owned());
                p.settle(State::Failed);
            }
        });
    }
}

pub(crate) fn run_config(core: &AsyncCx, packages: &Packages, name: &str) {
    let Some((serial, has_config, locator)) =
        packages.with(name, |p| (p.serial, p.config.is_some(), p.spec.source.locator()))
    else {
        return;
    };
    if !has_config {
        packages.with(name, |p| {
            p.settle(State::Loaded);
            p.error = None;
        });
        return;
    }
    let source = format!("local p = ned.pkg.info({name:?})\nif p and p.config then p.config(p) end\n");
    let unit = unit_name(name);
    let _run = ConfigRun {
        packages,
        name,
        serial,
    };
    let package = ned_core::unit::PackageId {
        name: name.to_owned(),
        locator,
        main: None,
    };
    let (report, opened) = unit::run_package(core, &unit, package, &source);
    let published = packages.current(name, serial, |p| {
        p.millis = Some(report.millis());
        if report.ok() {
            p.unit = opened;
            p.error = None;
            p.settle(State::Loaded);
        } else {
            p.error = report.outcome.error();
            p.settle(State::Failed);
        }
    });
    if published.is_none()
        && let Some(unit) = opened
    {
        // Configuration may itself have registered a replacement.
        let _ = core.update(|cx| ned_core::unit::rollback(cx, unit));
    }
}

pub(crate) fn changed(core: &AsyncCx, kind: &str, names: &[String]) {
    let fields = [
        (Arc::from("kind"), Value::Str(Arc::from(kind))),
        (
            Arc::from("names"),
            Value::List(names.iter().map(|n| Value::Str(Arc::from(n.as_str()))).collect()),
        ),
    ];
    let payload = Value::Map(Rc::new(fields.into_iter().collect()));
    let _ = core.update(|cx| cx.emit(EventKind::Feature(Arc::from(CHANGED_EVENT)), None, vec![payload]));
}

fn describe(lua: &Lua, p: &Package, with_config: bool) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("name", p.spec.name.as_str())?;
    t.set("source", p.spec.source.locator())?;
    t.set("dir", p.dir.to_string_lossy().as_ref())?;
    t.set("version", p.spec.version_text.as_deref())?;
    t.set("rev", p.rev.as_deref())?;
    t.set("tag", p.tag.as_deref())?;
    t.set("state", p.state.name())?;
    t.set("lazy", p.lazy.any())?;
    t.set("error", p.error.as_deref())?;
    t.set("millis", p.millis)?;
    t.set(
        "deps",
        lua.create_sequence_from(p.spec.deps.iter().map(|(name, _)| name.as_str()))?,
    )?;
    if with_config {
        t.set("config", p.config.clone())?;
    }
    Ok(t)
}

pub(crate) fn info(lua: &Lua, name: String) -> mlua::Result<Option<Table>> {
    let packages = Packages::of(lua)?;
    let list = packages.list.borrow();
    list.iter()
        .find(|p| p.spec.name == name)
        .map(|p| describe(lua, p, true))
        .transpose()
}

pub(crate) fn status(lua: &Lua, (): ()) -> mlua::Result<Vec<Table>> {
    let packages = Packages::of(lua)?;
    let list = packages.list.borrow();
    list.iter().map(|p| describe(lua, p, false)).collect()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    crate::api::install_with(reg, "pkg", |vm| {
        let lua = vm.lua();
        lua.set_app_data(Rc::new(Packages::default()));
        let ns = vm.namespace("pkg")?;
        ns.set("info", lua.create_function(info)?)?;
        ns.set("status", lua.create_function(status)?)?;
        Ok(())
    })?;
    let unit = reg.unit();
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::StartupDone,
        priority: 0,
        scope: Scope::Global,
        once: true,
        is_async: false,
        callback: Callback::Rust(Rc::new(at_startup)),
        owner: unit,
    });
    commands::install(reg)
}
