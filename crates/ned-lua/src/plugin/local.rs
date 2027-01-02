// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Local packages belong to the unit that added them. Check the manifest's API range before
//! adding a package to the module path, even when `require` gets there before the loader.
//! Reload must also clear `package.loaded` entries that another unit loaded first.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use mlua::{Function, Lua, Table};
use ned_base::{CancelToken, ModeId, UnitId};
use ned_core::command::{CmdError, CmdResult, LazyPackage};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::event::{EventKind, Scope, bus};
use ned_core::keymap::places::{self, Wanted};
use ned_core::mode::def::derived_p;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Handle, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use toml::Spanned;

use super::manifest::{self, Manifest, ManifestError};
use crate::error::invalid;
use crate::pkg::first_use::{self, LazyLoad, Loader, PackageRef, Stage};
use crate::pkg::templates;
use crate::unit;
use crate::vm::{Shared, Vm};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Pending,
    Lazy,
    Loading,
    Loaded,
    Failed,
}

impl State {
    pub(crate) fn name(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Lazy => "lazy",
            State::Loading => "loading",
            State::Loaded => "loaded",
            State::Failed => "failed",
        }
    }
}

pub(crate) struct Package {
    pub(crate) name: Arc<str>,
    pub(crate) dir: PathBuf,
    /// The module that starts it, unless its manifest names another.
    main: String,
    pub(crate) manifest: Option<Manifest>,
    opts: mlua::Value,
    /// Its `config(module, opts)`, run in place of the module's `setup`.
    config: Option<Function>,
    pub(crate) state: State,
    unit: Option<UnitId>,
    stubs: Option<UnitId>,
    pub(crate) templates: Option<String>,
    /// The unit that added this package.
    owner: Option<UnitId>,
    redirects: Vec<(PathBuf, String)>,
    pub(crate) error: Option<String>,
    serial: u64,
    replays: Vec<(EventKind, Vec<Value>)>,
    load: LazyLoad,
    /// A changed count after an await means a newer load took over.
    loads: u64,
}

impl Package {
    fn settle(&mut self, state: State) {
        self.state = state;
        self.load.settle();
    }

    fn failed(&mut self, why: String) {
        self.error = Some(why);
        self.replays.clear();
        self.settle(State::Failed);
    }

    fn stage(&self) -> Stage {
        match self.state {
            State::Lazy => Stage::Lazy,
            State::Pending | State::Loading => Stage::Busy,
            State::Loaded => Stage::Loaded,
            State::Failed => Stage::Failed(self.error.clone().unwrap_or_default()),
        }
    }

    /// A setup can redirect to a new source, but it cannot revisit one in the same load.
    fn redirect(&mut self, dir: &Path, main: &str) -> Option<Vec<(PathBuf, String)>> {
        let source = (ned_platform::path::lexical(dir), main.to_owned());
        let current = (ned_platform::path::lexical(&self.dir), self.main.clone());
        if source == current || self.redirects.contains(&source) {
            return None;
        }
        self.redirects.push(current);
        Some(std::mem::take(&mut self.redirects))
    }

    pub(crate) fn main(&self) -> &str {
        self.manifest
            .as_ref()
            .and_then(|m| m.main.as_deref())
            .unwrap_or(&self.main)
    }
}

#[derive(Default)]
pub(crate) struct Packages {
    pub(crate) list: RefCell<Vec<Package>>,
    loading: Cell<bool>,
    added: Cell<u64>,
}

impl Packages {
    pub(crate) fn of(lua: &Lua) -> mlua::Result<Rc<Packages>> {
        lua.app_data_ref::<Rc<Packages>>()
            .map(|p| Rc::clone(&p))
            .ok_or_else(|| mlua::Error::runtime("ned.pkg is not installed"))
    }

    pub(crate) fn with<R>(&self, name: &str, f: impl FnOnce(&mut Package) -> R) -> Option<R> {
        self.list
            .borrow_mut()
            .iter_mut()
            .find(|p| &*p.name == name)
            .map(f)
    }

    pub(crate) fn lazy_load<R>(
        &self,
        name: &str,
        serial: u64,
        f: impl FnOnce(Stage, &mut LazyLoad) -> R,
    ) -> Option<R> {
        self.with(name, |p| (p.serial == serial).then(|| f(p.stage(), &mut p.load)))
            .flatten()
    }

    pub(crate) fn names(&self) -> Vec<Arc<str>> {
        self.list.borrow().iter().map(|p| Arc::clone(&p.name)).collect()
    }

    fn pending(self: &Rc<Self>) -> Vec<Attempt<'_>> {
        self.list
            .borrow()
            .iter()
            .filter(|p| p.state == State::Pending)
            .map(|p| Attempt::new(self, p))
            .collect()
    }
}

/// One load of one registration. A panic fails that load and wakes its waiters.
struct Attempt<'a> {
    packages: &'a Rc<Packages>,
    name: Arc<str>,
    serial: u64,
    loads: u64,
}

impl<'a> Attempt<'a> {
    fn new(packages: &'a Rc<Packages>, p: &Package) -> Self {
        Self {
            packages,
            name: Arc::clone(&p.name),
            serial: p.serial,
            loads: p.loads,
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Package) -> R) -> Option<R> {
        self.packages
            .with(&self.name, |p| {
                ((p.serial, p.loads) == (self.serial, self.loads)).then(|| f(p))
            })
            .flatten()
    }

    /// A startup lookup may already have admitted or refused this package during a read.
    fn accept_manifest(
        &self,
        lua: &Lua,
        read: std::io::Result<impl AsRef<[u8]>>,
    ) -> Result<Option<()>, (PathBuf, String)> {
        self.with(|p| {
            if p.state == State::Failed {
                return Ok(None);
            }
            if p.state == State::Pending && p.templates.is_some() {
                return Ok(Some(()));
            }
            let manifest = admit(read).map_err(|err| (p.dir.join(manifest::FILE), err.to_string()))?;
            if p.templates.is_none() {
                let path = templates(&p.dir);
                crate::pkg::add_templates(lua, &path).map_err(|err| (p.dir.clone(), err.to_string()))?;
                p.templates = Some(path);
            }
            p.manifest = manifest;
            Ok(Some(()))
        })
        .unwrap_or(Ok(None))
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.with(|p| {
            if p.state == State::Loading {
                p.failed(first_use::UNFINISHED.to_owned());
            }
        });
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub(crate) fn has(lua: &Lua, name: &str) -> bool {
    Packages::of(lua).is_ok_and(|packages| packages.list.borrow().iter().any(|p| &*p.name == name))
}

pub(crate) fn add(lua: &Lua, spec: &Table, dir: &str) -> mlua::Result<()> {
    let shared = Shared::of(lua)?;
    let core = shared.core()?;
    let base = core
        .read(|r| unit::config_dir(r.editor()))
        .map_err(|err| crate::api::reentrant(lua, err))?
        .unwrap_or_default();
    let dir = ned_core::files::visit::resolve_path(&base, Path::new(dir));
    let name = match spec
        .get::<Option<String>>(1)?
        .or(spec.get::<Option<String>>("name")?)
    {
        Some(name) => name,
        None => dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| invalid(lua, "ned.pkg.add: name the package"))?,
    };
    if !valid_name(&name) {
        return Err(invalid(
            lua,
            format!("ned.pkg.add: `{name}` is no package name (letters, digits, `-`, `_` and `.`)"),
        ));
    }
    if crate::pkg::has(lua, &name) {
        return Err(invalid(
            lua,
            format!("ned.pkg.add: package {name} is already added from git or a file"),
        ));
    }
    let main = spec
        .get::<Option<String>>("main")?
        .unwrap_or_else(|| name.strip_prefix("ned-").unwrap_or(&name).to_owned());
    let packages = Packages::of(lua)?;
    let opts = spec.get("opts")?;
    let config = spec.get("config")?;
    crate::pkg::validate_dir(lua, &dir)?;
    core.update(|cx| {
        let mut owner = shared.units.recording();
        let mut redirects = Vec::new();
        let old = packages.with(&name, |p| {
            // A setup that replaces itself rolls back. Its caller owns the replacement.
            if owner.is_some_and(|id| unit::package_name(cx.editor(), id).as_ref() == Some(&name)) {
                redirects = p.redirect(&dir, &main)?;
                owner = p.owner;
            }
            Some(p.serial)
        });
        match old {
            Some(Some(serial)) => forget(cx, lua, &packages, serial),
            Some(None) => return,
            None => {}
        }
        let serial = packages.added.get() + 1;
        packages.added.set(serial);
        packages.list.borrow_mut().push(Package {
            name: Arc::from(name),
            dir,
            main,
            manifest: None,
            opts,
            config,
            state: State::Pending,
            unit: None,
            stubs: None,
            templates: None,
            owner,
            redirects,
            error: None,
            serial,
            replays: Vec::new(),
            load: LazyLoad::default(),
            loads: 0,
        });
        if let Some(owner) = owner {
            let packages = Rc::clone(&packages);
            cx.editor().units.record(
                owner,
                Box::new(move |cx| {
                    if let Some(vm) = cx.editor().ext.get::<Vm>().cloned() {
                        forget(cx, vm.lua(), &packages, serial);
                    }
                }),
            );
        }
    })
    .map_err(|err| crate::api::reentrant(lua, err))?;
    schedule(&core, &packages);
    Ok(())
}

/// Remove only the registration the unit owned, even after a replacement.
fn forget(cx: &mut Cx<'_>, lua: &Lua, packages: &Packages, serial: u64) {
    let gone = {
        let mut list = packages.list.borrow_mut();
        let Some(at) = list.iter().position(|p| p.serial == serial) else {
            return;
        };
        list.remove(at)
    };
    for unit in gone.unit.into_iter().chain(gone.stubs) {
        ned_core::unit::rollback(cx, unit);
    }
    if let Some(templates) = gone.templates {
        crate::pkg::unload(cx, lua, &gone.name, &templates, &gone.dir);
    }
}

fn roll_back(core: &AsyncCx, units: impl DoubleEndedIterator<Item = UnitId>) {
    if let Err(err) = core.update(|cx| {
        for unit in units.rev() {
            ned_core::unit::rollback(cx, unit);
        }
    }) {
        tracing::error!(target: "ned_lua", "cannot roll a package back: {err}");
    }
}

fn schedule(core: &AsyncCx, packages: &Rc<Packages>) {
    if packages.loading.replace(true) {
        return;
    }
    let started = core.update(|cx| {
        let packages = Rc::clone(packages);
        unit::defer_keymap_checks(cx.editor());
        cx.spawn(TaskScope::Detached, "pkg.load", move |core| {
            Box::pin(async move {
                load_pending(&core, &packages).await;
                packages.loading.set(false);
                let _ = core.update(|cx| unit::finish_keymap_checks(cx.editor(), &mut []));
            })
        });
    });
    if let Err(err) = started {
        packages.loading.set(false);
        tracing::error!(target: "ned_lua", "cannot start the package loader: {err}");
    }
}

/// Admit a batch in path order so one cache fill still covers every package.
async fn load_pending(core: &AsyncCx, packages: &Rc<Packages>) {
    loop {
        let pending = packages.pending();
        if pending.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        for attempt in pending {
            match prepare(core, &attempt).await {
                Ok(Some(_)) => ready.push(attempt),
                Ok(None) => {}
                Err((path, err)) => fail(core, &attempt, &path, &err),
            }
        }
        if !ready.is_empty() {
            crate::require::refresh(core).await;
            for attempt in ready {
                start(core, &attempt);
            }
        }
    }
}

async fn prepare(core: &AsyncCx, attempt: &Attempt<'_>) -> Result<Option<PathBuf>, (PathBuf, String)> {
    let Some((dir, admitted)) =
        attempt.with(|p| (p.dir.clone(), p.state == State::Pending && p.templates.is_some()))
    else {
        return Ok(None);
    };
    if admitted {
        return Ok(Some(dir));
    }
    let read = core.services().vfs.read(&dir.join(manifest::FILE)).await;
    let vm = Vm::of(core).ok_or_else(|| (dir.clone(), "no Lua VM".to_owned()))?;
    let accepted = attempt.accept_manifest(vm.lua(), read)?;
    Ok(accepted.map(|()| dir))
}

fn admit(read: std::io::Result<impl AsRef<[u8]>>) -> Result<Option<Manifest>, ManifestError> {
    match read {
        Ok(bytes) => {
            let manifest = manifest::parse(&String::from_utf8_lossy(bytes.as_ref()))?;
            manifest.admit(super::API_VERSION)?;
            Ok(Some(manifest))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(ManifestError::Invalid(err.to_string())),
    }
}

/// A startup miss can reach packages that the loader has not yet admitted.
/// Stop at the first match and leave the rest to the loader.
#[expect(
    clippy::disallowed_methods,
    reason = "require accounts for this startup-only read"
)]
pub(crate) fn search_pending<T>(lua: &Lua, mut search: impl FnMut(&str) -> Option<T>) -> Option<T> {
    let packages = Packages::of(lua).ok()?;
    let core = crate::api::core(lua).ok()?;
    for attempt in packages.pending() {
        let Some(dir) = attempt
            .with(|p| p.templates.is_none().then(|| p.dir.clone()))
            .flatten()
        else {
            continue;
        };
        if ned_platform::fs::ssh::is_remote(&dir) {
            continue;
        }
        match attempt.accept_manifest(lua, std::fs::read(dir.join(manifest::FILE))) {
            Ok(Some(())) => {
                if let Some(found) = search(&templates(&dir)) {
                    return Some(found);
                }
            }
            Ok(None) => {}
            Err((path, err)) => fail(&core, &attempt, &path, &err),
        }
    }
    None
}

fn fail(core: &AsyncCx, attempt: &Attempt<'_>, source: &Path, why: &str) {
    let name = &attempt.name;
    let Some(path) = attempt.with(|p| {
        p.failed(why.to_owned());
        p.templates.take().map(|t| (t, p.dir.clone()))
    }) else {
        return;
    };
    unit::package_refused(core, &unit_name(name), source, why);
    let line = format!("[ned][error] package {name} refused: {why}");
    if let Err(err) = core.update(|cx| {
        if let Some((templates, dir)) = path
            && let Some(vm) = cx.editor().ext.get::<Vm>().cloned()
        {
            crate::pkg::unload(cx, vm.lua(), name, &templates, &dir);
        }
        cx.editor().message(line);
    }) {
        tracing::error!(target: "ned_lua", "cannot report a refused package: {err}");
    }
}

fn start(core: &AsyncCx, attempt: &Attempt<'_>) {
    let Some(dir) = attempt.with(|p| p.dir.clone()) else {
        return;
    };
    crate::pkg::announce(core, &attempt.name, &dir, &unit_name(&attempt.name));
    let Some(lazy) = attempt.with(|p| p.manifest.as_ref().map(|m| m.lazy.clone())) else {
        return;
    };
    match lazy.filter(manifest::Lazy::any) {
        Some(triggers) => install_triggers(core, attempt, &dir, &triggers),
        None => run(core, attempt),
    }
}

fn unit_name(name: &str) -> String {
    format!("pkg:{name}")
}

fn run(core: &AsyncCx, attempt: &Attempt<'_>) {
    let name = &attempt.name;
    let Some(package) = attempt.with(|p| ned_core::unit::PackageId {
        name: name.to_string(),
        locator: crate::pkg::spec::Source::Local(ned_platform::path::lexical(&p.dir)).locator(),
        main: Some(p.main().to_owned()),
    }) else {
        return;
    };
    let source = format!(
        "local p = ned.pkg.get({name:?})\n\
         local m = require(p.main)\n\
         if p.config then p.config(m, p.opts)\n\
         elseif type(m) == \"table\" and type(m.setup) == \"function\" then m.setup(p.opts or {{}}) end\n"
    );
    let unit = unit_name(name);
    let (report, opened) = unit::run_package(core, &unit, package, &source);
    let published = attempt.with(|p| {
        p.redirects.clear();
        if report.ok() {
            p.unit = opened;
            p.error = None;
            p.settle(State::Loaded);
        } else {
            p.error = report.outcome.error();
            p.settle(State::Failed);
        }
    });
    if published.is_none() && opened.is_some() {
        roll_back(core, opened.into_iter());
    }
}

/// Keep stubs through the cache refresh to capture events, then remove them before the package
/// defines its own commands.
pub(crate) async fn load_lazy(core: &AsyncCx, pkg: &PackageRef) -> Result<(), CmdError> {
    let (name, serial) = (&*pkg.name, pkg.serial);
    let Some(vm) = Vm::of(core) else { return Ok(()) };
    let Ok(packages) = Packages::of(vm.lua()) else {
        return Ok(());
    };
    let started = packages.with(name, |p| {
        (p.serial == serial && p.state == State::Lazy).then(|| {
            p.state = State::Loading;
            p.loads += 1;
            Attempt::new(&packages, p)
        })
    });
    let Some(attempt) = started.flatten() else {
        return Ok(());
    };
    crate::require::refresh(core).await;
    let Some(stubs) = attempt.with(|p| p.stubs.take()) else {
        return Ok(());
    };
    roll_back(core, stubs.into_iter());
    run(core, &attempt);
    let loaded = attempt.with(|p| {
        let events = std::mem::take(&mut p.replays);
        match p.state {
            State::Failed => Err(CmdError::user(first_use::failed_to_load(
                name,
                p.error.as_deref().unwrap_or_default(),
            ))),
            _ => Ok(p.unit.map(|unit| (unit, events))),
        }
    });
    if let Some(Some((unit, events))) = loaded.transpose()? {
        core.update(|cx| {
            for (kind, args) in events {
                first_use::replay(cx, unit, kind, args);
            }
        })?;
    }
    Ok(())
}

fn install_triggers(core: &AsyncCx, attempt: &Attempt<'_>, dir: &Path, lazy: &manifest::Lazy) {
    let name = &attempt.name;
    let pkg = PackageRef::new(Loader::Local, name, attempt.serial);
    let package: Rc<dyn LazyPackage> = Rc::<PackageRef>::clone(&pkg);
    let installed = core.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open(&format!("{} (lazy)", unit_name(name)));
        let mut reg = Registrar::new(ed, unit, OwnerClass::User);
        let mut problems = Vec::new();
        for command in &lazy.commands {
            first_use::command(&mut reg, &package, command, &mut problems);
        }
        first_use::bind_keys(&mut reg, &package, &lazy.keys, &mut problems);
        let trigger = {
            let pkg = Rc::clone(&pkg);
            let packages = Rc::clone(attempt.packages);
            move |kind| -> Rc<dyn ScriptFn> {
                Rc::new(Trigger {
                    kind,
                    pkg: Rc::clone(&pkg),
                    packages: Rc::clone(&packages),
                })
            }
        };
        for (mode, line) in lazy.modes.iter().zip(&lazy.mode_lines) {
            let mode = mode.get_ref().as_str();
            let at = Arc::from(format!("{name}/{}:{line}", manifest::FILE));
            places::mention(reg.editor(), unit, Wanted::Mode, mode, at);
            bus::subscribe_trigger(
                &mut reg,
                EventKind::BufferModeChanged,
                Scope::ModeNamed(Arc::from(mode)),
                trigger.clone(),
            );
        }
        for event in &lazy.events {
            match EventKind::parse(event) {
                Ok(parsed) if parsed.about.is_none() => {
                    bus::subscribe_trigger(&mut reg, parsed.kind, Scope::Global, trigger.clone());
                }
                Ok(_) => problems.push(format!("lazy event `{event}`: name a mode in `modes`")),
                Err(err) => problems.push(format!("lazy event `{event}`: {err}")),
            }
        }
        let messages = &mut reg.editor().messages;
        for problem in problems {
            messages.push(format!("[ned][warning] package {name}: {problem}"));
        }
        unit
    });
    let unit = match installed {
        Ok(unit) => unit,
        Err(err) => return fail(core, attempt, dir, &err.to_string()),
    };
    attempt.with(|p| {
        p.stubs = Some(unit);
        p.settle(State::Lazy);
    });
    let mut shown = core
        .read(|r| in_modes(r.editor(), &lazy.modes))
        .unwrap_or_default();
    // A reload keeps the real changes from the load it took over. Skip the extra event
    // for the same buffer and new mode, the first two arguments.
    let waits = attempt.with(|p| {
        shown.retain(|(_, args)| {
            !p.replays.iter().any(|(kind, pending)| {
                *kind == EventKind::BufferModeChanged && pending.get(..2) == args.get(..2)
            })
        });
        p.replays.extend(shown);
        !p.replays.is_empty()
    });
    if waits != Some(true) {
        return;
    }
    if let Err(err) = core.update(|cx| pkg.request_load(cx)) {
        tracing::error!(target: "ned_lua", "cannot load package {name}: {err}");
    }
}

/// Buffers already in a matching mode missed the trigger, so replay their mode change.
fn in_modes(ed: &Editor, modes: &[Spanned<String>]) -> Vec<(EventKind, Vec<Value>)> {
    let wanted: Vec<ModeId> = modes
        .iter()
        .filter_map(|m| ed.reg.modes.id(m.get_ref()))
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    ed.buffers
        .iter()
        .filter(|(_, b)| wanted.iter().any(|&m| derived_p(&ed.reg.modes, b.major, m)))
        .filter(|(id, _)| !bus::mode_change_pending(ed, *id))
        .map(|(id, b)| {
            let mode = ed
                .reg
                .modes
                .get(b.major)
                .map_or(Value::Nil, |d| Value::Str(Arc::clone(&d.name)));
            let args = vec![Value::Handle(Handle::Buffer(id)), mode, Value::Nil];
            (EventKind::BufferModeChanged, args)
        })
        .collect()
}

/// Use a script callback so the bus excludes edits to masked prompts.
struct Trigger {
    kind: EventKind,
    pkg: Rc<PackageRef>,
    packages: Rc<Packages>,
}

impl ScriptFn for Trigger {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        self.packages
            .with(&self.pkg.name, |p| p.replays.push((self.kind.clone(), args)));
        core.update(|cx| self.pkg.request_load(cx))
            .map_err(|err| CmdError::from(err).into_script(core.interrupt_key()))?;
        Ok(Value::Nil)
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, _: CancelToken) -> ScriptTask {
        Box::pin(std::future::ready(self.call(core, args)))
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc {
            file: Arc::from(format!("package {} (lazy)", self.pkg.name)),
            line: 0,
        }
    }
}

/// `start` already reported the failure. Return `Cancelled` to avoid a second message.
pub(crate) async fn reload(core: &AsyncCx, name: &str) -> CmdResult {
    let vm = Vm::of(core).ok_or_else(|| CmdError::user("no Lua VM"))?;
    let packages = Packages::of(vm.lua()).map_err(|err| CmdError::user(err.to_string()))?;
    let taken = packages.with(name, |p| {
        p.state = State::Loading;
        p.error = None;
        p.redirects.clear();
        p.loads += 1;
        let units = p.unit.take().into_iter().chain(p.stubs.take());
        (units, Attempt::new(&packages, p))
    });
    let Some((units, attempt)) = taken else {
        return crate::pkg::reload(core, name).await;
    };
    roll_back(core, units);
    match prepare(core, &attempt).await {
        Ok(Some(dir)) => crate::require::refresh_checkout(core, dir.join("lua")).await,
        Ok(None) => return Ok(()),
        Err((path, err)) => {
            if attempt.with(|_| ()).is_none() {
                return Ok(());
            }
            fail(core, &attempt, &path, &err);
            return Err(CmdError::user(format!("package {name} refused: {err}")));
        }
    }
    start(core, &attempt);
    let Some((state, error)) = attempt.with(|p| (p.state, p.error.clone())) else {
        return Ok(());
    };
    core.update(|cx| {
        cx.editor().message(match state {
            State::Failed => format!("Reloading {name} failed: {}", error.unwrap_or_default()),
            _ => format!("Reloaded {name}"),
        });
    })?;
    match state {
        State::Failed => Err(CmdError::Cancelled),
        _ => Ok(()),
    }
}

pub(crate) fn describe(lua: &Lua, p: &Package, with_code: bool) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("name", &*p.name)?;
    t.set("dir", p.dir.to_string_lossy().as_ref())?;
    t.set("main", p.main())?;
    t.set("state", p.state.name())?;
    t.set("error", p.error.as_deref())?;
    if let Some(m) = &p.manifest {
        t.set("version", m.version.as_deref())?;
        t.set("ned", m.ned.as_deref())?;
        t.set("description", m.description.as_deref())?;
    }
    if with_code {
        t.set("opts", p.opts.clone())?;
        t.set("config", p.config.clone())?;
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names_and_path_templates() {
        assert!(valid_name("ned-hello"));
        assert!(valid_name("tree_panel.v2"));
        assert!(!valid_name("a b"));
        assert!(!valid_name("x\"y"));
        assert!(!valid_name(""));
        assert_eq!(
            templates(Path::new("/home/me/code/ned-hello")),
            "/home/me/code/ned-hello/lua/?.lua;/home/me/code/ned-hello/lua/?/init.lua"
        );
        assert_eq!(unit_name("ned-hello"), "pkg:ned-hello");
    }

    #[test]
    fn a_late_manifest_belongs_to_no_replaced_or_reloaded_package() {
        let h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let vm = Vm::new().expect("vm");
        let packages = Rc::new(Packages::default());
        packages.loading.set(true);
        vm.lua().set_app_data(Rc::clone(&packages));
        let _entry = vm.enter(h.core());
        add(vm.lua(), &vm.lua().create_table().expect("spec"), "demo").expect("add");
        let old = packages
            .with("demo", |p| Attempt::new(&packages, p))
            .expect("old package");
        add(vm.lua(), &vm.lua().create_table().expect("spec"), "demo").expect("replace");
        let reloading = packages.with("demo", |p| Attempt::new(&packages, p)).unwrap();
        packages.with("demo", |p| p.loads += 1);
        for attempt in [old, reloading] {
            assert!(
                attempt
                    .accept_manifest(vm.lua(), Ok(b"name = 'demo'"))
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(
            packages.with("demo", |p| p.manifest.is_none() && p.templates.is_none()),
            Some(true)
        );
    }
}
