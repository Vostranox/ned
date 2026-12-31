// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `require` may read synchronously during startup and configuration reload. Otherwise only tasks can
//! suspend to fetch a cache miss. The module path must never supply `ned` or `ned.*`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::poll_fn;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::Instant;

use futures_util::future::{Either, select};
use futures_util::stream::{self, StreamExt};
use mlua::chunk::ChunkMode;
use mlua::{Function, IntoLuaMulti, Lua, MultiValue, Table};
use ned_base::ErrorKind;
use ned_base::SubId;
use ned_core::AsyncCx;
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Value};
use ned_platform::fs::local::open_regular;
use ned_platform::fs::{FileKind, Vfs};
use ned_platform::path::into_shown;

use crate::embed;
use crate::error::{self, ApiError};
use crate::vm::{Shared, Vm};

pub const MAX_MODULES: usize = 4_096;

/// The largest module file a cache fill selects. Configuration units and tasks can read more on demand.
pub const MAX_MODULE_BYTES: u64 = 1 << 20;

const MAX_DEPTH: usize = 16;

const EMBEDDED: &str = "ned";

/// Keep `require` in Lua so nested calls can suspend on either backend.
const REQUIRE: &str = r#"
local package, fetch, owned, type, tostring, error, ipairs, missing, current, path_searcher = ...
local loaded = package.loaded
return function(name)
  if type(name) == "number" then name = tostring(name) end
  if type(name) ~= "string" then
    error("bad argument #1 to 'require' (string expected, got " .. type(name) .. ")", 2)
  end
  local value = loaded[name]
  if value then return value end
  local tried, loader, data, from_path = {}, nil, nil, true
  for _, searcher in ipairs(package.searchers or package.loaders) do
    loader, data = searcher(name)
    if type(loader) == "function" then
      from_path = searcher == path_searcher
      break
    end
    if type(loader) == "string" then tried[#tried + 1] = loader end
    loader = nil
  end
  if not loader then
    loader, data = fetch(name, tried)
    if not loader then missing(data) end
  end
  local generation = owned(name, data, from_path)
  local result = loader(name, data)
  if generation and not current(name, generation) then return result, data end
  if result ~= nil then
    loaded[name] = result
  elseif loaded[name] == nil then
    loaded[name] = true
  end
  return loaded[name], data
end
"#;

const REQUIRE_CHUNK: &str = "@ned/require.lua";

fn missing(lua: &Lua, message: String) -> mlua::Result<()> {
    let at = error::caller_outside(lua, REQUIRE_CHUNK);
    Err(mlua::Error::external(ApiError::new(
        ErrorKind::NotFound,
        format!("{at}{message}"),
    )))
}

#[derive(Clone, Debug)]
struct Cached {
    file: Rc<Path>,
    source: Rc<[u8]>,
}

impl Cached {
    fn new(file: &Path, source: &[u8]) -> Self {
        Self {
            file: Rc::from(file),
            source: Rc::from(source),
        }
    }

    /// Only the Lua chunk name and loader data need a text spelling. Require text because
    /// malformed bytecode can crash PUC Lua.
    fn loader(&self, lua: &Lua, name: &str) -> mlua::Result<MultiValue> {
        let file = self.file.to_string_lossy();
        let loader = lua
            .load(self.source.as_ref())
            .set_name(format!("@{file}"))
            .set_mode(ChunkMode::Text)
            .into_function()
            .map_err(|err| refused(lua, name, &file, err))?;
        (loader, file.as_ref()).into_lua_multi(lua)
    }
}

pub(crate) struct Modules {
    loaded: Table,
    origins: RefCell<HashMap<String, (Rc<Path>, u64)>>,
    /// The last checkout change, and which change last invalidated each module directory.
    generation: Cell<u64>,
    changed: RefCell<HashMap<PathBuf, u64>>,
    /// The first fill that can publish each checkout's replacement sources.
    replacements: RefCell<HashMap<PathBuf, u64>>,
    cache: RefCell<HashMap<String, Cached>>,
    /// The number of the last completed fill. Fills run one at a time and a dropped fill leaves a gap.
    fills: Cell<u64>,
    started: Cell<u64>,
    filling: Cell<bool>,
    waiting: crate::task::Waiters,
    config: RefCell<Option<PathBuf>>,
}

impl Modules {
    fn of(lua: &Lua) -> mlua::Result<Rc<Modules>> {
        lua.app_data_ref::<Rc<Modules>>()
            .map(|m| Rc::clone(&m))
            .ok_or_else(|| mlua::Error::runtime("the module cache is not installed"))
    }

    fn cached(&self, name: &str) -> Option<Cached> {
        self.cache.borrow().get(name).cloned()
    }

    /// The path searcher and task fetch both cached the file before returning the loader.
    /// A custom searcher can supply an absolute path of its own, even for a cached name.
    fn origin(&self, name: &str, data: &mlua::Value, from_path: bool) -> Option<Rc<Path>> {
        if from_path {
            let cache = self.cache.borrow();
            let file = &cache.get(name)?.file;
            return file.is_absolute().then(|| Rc::clone(file));
        }
        let label = data.as_string()?.to_str().ok()?;
        let file = Path::new(label.as_ref());
        file.is_absolute().then(|| Rc::from(file))
    }

    fn invalidated(&self, file: &Path, since: u64) -> bool {
        self.changed
            .borrow()
            .iter()
            .any(|(dir, generation)| *generation > since && file.starts_with(dir))
    }
}

fn is_embedded(name: &str) -> bool {
    name == EMBEDDED
        || name
            .strip_prefix(EMBEDDED)
            .is_some_and(|rest| rest.starts_with('.'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    File,
    Init,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Root {
    dir: PathBuf,
    layout: Layout,
}

/// Only `package.path` uses `;` and `?` as syntax. Both can occur in a directory name.
#[derive(Default, PartialEq, Eq)]
struct ModulePath {
    config: Option<PathBuf>,
    user: String,
}

/// Windows templates may use `\` separators, as in `C:\x\?.lua`.
/// The cache walk skips other `package.path` templates. `candidates` still tries them on demand.
fn roots(path: &ModulePath) -> Vec<Root> {
    let config = path.config.iter().flat_map(|dir| {
        [Layout::File, Layout::Init].map(|layout| Root {
            dir: into_shown(dir.join("lua")),
            layout,
        })
    });
    let user = path
        .user
        .split(';')
        .filter_map(|template| {
            let template = ned_platform::path::shown_in(template, ned_platform::path::Style::HOST);
            if let Some(dir) = template.strip_suffix("/?.lua") {
                Some(Root {
                    dir: PathBuf::from(dir),
                    layout: Layout::File,
                })
            } else {
                template.strip_suffix("/?/init.lua").map(|dir| Root {
                    dir: PathBuf::from(dir),
                    layout: Layout::Init,
                })
            }
        })
        .filter(|root| root.dir.is_absolute());
    config.chain(user).collect()
}

fn module_name(relative: &Path, layout: Layout) -> Option<String> {
    let mut parts: Vec<&str> = relative
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect::<Option<_>>()?;
    let file = parts.pop()?;
    let stem = file.strip_suffix(".lua")?;
    match layout {
        Layout::File => parts.push(stem),
        Layout::Init if stem == "init" => {}
        Layout::Init => return None,
    }
    let valid = !parts.is_empty() && parts.iter().all(|p| !p.is_empty() && !p.contains('.'));
    valid.then(|| parts.join("."))
}

pub(crate) fn set_config_dir(lua: &Lua, config_dir: &Path) -> mlua::Result<()> {
    *Modules::of(lua)?.config.borrow_mut() = Some(config_dir.to_owned());
    Ok(())
}

fn config_dir(lua: &Lua, modules: &Modules) -> Option<PathBuf> {
    if let Some(dir) = modules.config.borrow().as_ref() {
        return Some(dir.clone());
    }
    let core = Shared::of(lua).and_then(|shared| shared.core()).ok()?;
    let dir = core
        .read(|r| crate::unit::config_dir(r.editor()))
        .ok()
        .flatten()?;
    *modules.config.borrow_mut() = Some(dir.clone());
    Some(dir)
}

/// Leave `package.path` empty until configured and exclude C modules.
pub(crate) fn apply(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<()> {
    let package: Table = lua.globals().get("package")?;
    package.set("path", "")?;
    package.set("cpath", "")?;
    let modules = Rc::new(Modules {
        loaded: package.get("loaded")?,
        origins: RefCell::default(),
        generation: Cell::default(),
        changed: RefCell::default(),
        replacements: RefCell::default(),
        cache: RefCell::new(HashMap::new()),
        fills: Cell::new(0),
        started: Cell::new(0),
        filling: Cell::new(false),
        waiting: crate::task::Waiters::default(),
        config: RefCell::new(None),
    });
    lua.set_app_data(Rc::clone(&modules));
    let path = path_searcher(lua, shared)?;
    let searchers = lua.create_sequence_from([
        lua.create_function(preload_searcher)?,
        lua.create_function(embedded_searcher)?,
        path.clone(),
    ])?;
    package.set(
        if cfg!(feature = "luajit") {
            "loaders"
        } else {
            "searchers"
        },
        searchers,
    )?;
    let require: Function = lua
        .load(REQUIRE)
        .set_name(REQUIRE_CHUNK)
        .set_mode(ChunkMode::Text)
        .call((
            &package,
            lua.create_async_function(fetch)?,
            owned(lua, shared)?,
            lua.globals().get::<Function>("type")?,
            lua.globals().get::<Function>("tostring")?,
            lua.globals().get::<Function>("error")?,
            lua.globals().get::<Function>("ipairs")?,
            lua.create_function(missing)?,
            lua.create_function(|lua, (name, generation): (String, u64)| {
                Ok(Modules::of(lua)?
                    .origins
                    .borrow()
                    .get(&name)
                    .is_some_and(|(_, id)| *id == generation))
            })?,
            path,
        ))?;
    lua.globals().set("require", require)
}

fn preload_searcher(lua: &Lua, name: String) -> mlua::Result<MultiValue> {
    let preload: Table = lua.globals().get::<Table>("package")?.get("preload")?;
    match preload.get::<mlua::Value>(name.as_str())? {
        mlua::Value::Function(loader) => (loader, ":preload:").into_lua_multi(lua),
        _ => format!("no field package.preload['{name}']").into_lua_multi(lua),
    }
}

fn embedded_searcher(lua: &Lua, name: String) -> mlua::Result<MultiValue> {
    if !is_embedded(&name) {
        return ().into_lua_multi(lua);
    }
    let base = name.replace('.', "/");
    let found = [format!("{base}.lua"), format!("{base}/init.lua")]
        .into_iter()
        .find_map(|file| embed::load(lua, &file, &format!("@{file}")).map(|loaded| (file, loaded)));
    match found {
        Some((file, loaded)) => {
            (loaded.map_err(|err| refused(lua, &name, &file, err))?, file).into_lua_multi(lua)
        }
        None => format!("no embedded module '{base}.lua'").into_lua_multi(lua),
    }
}

const BUILT_IN: &str = "the ned.* modules are built in";

fn path_searcher(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<Function> {
    let shared = Rc::clone(shared);
    lua.create_function(move |lua, name: String| {
        if is_embedded(&name) {
            return BUILT_IN.into_lua_multi(lua);
        }
        let modules = Modules::of(lua)?;
        let cached = modules.cached(&name);
        if !shared.units.can_read_module() {
            if let Some(cached) = cached {
                return cached.loader(lua, &name);
            }
            return "module not cached: modules load at startup, after settings.reload and inside tasks"
                .into_lua_multi(lua);
        }
        let started = Instant::now();
        let mut files = Vec::new();
        let mut refusal = None;
        let mut search = |path: &ModulePath| {
            let start = files.len();
            files.extend(candidates(&name, path));
            find_module(&files[start..], cached.as_ref(), &mut refusal)
        };
        let found = search(&module_path(lua)?).or_else(|| {
            crate::plugin::local::search_pending(lua, |templates| {
                search(&ModulePath {
                    config: None,
                    user: templates.to_owned(),
                })
            })
        });
        shared.units.account_io(started.elapsed());
        if let Some(module) = found {
            load_module(lua, &modules, name, module)
        } else if let Some((file, err)) = refusal {
            Err(refused(
                lua,
                &name,
                &file.to_string_lossy(),
                mlua::Error::external(err),
            ))
        } else {
            tried_files(&files).into_lua_multi(lua)
        }
    })
}

fn module_path(lua: &Lua) -> mlua::Result<ModulePath> {
    let user = lua
        .globals()
        .get::<Table>("package")?
        .get::<Option<String>>("path")
        .ok()
        .flatten()
        .ok_or_else(|| error::raise(lua, ErrorKind::InvalidArgument, "package.path must be a string"))?;
    let modules = Modules::of(lua)?;
    Ok(ModulePath {
        config: config_dir(lua, &modules),
        user,
    })
}

fn candidates(name: &str, path: &ModulePath) -> Vec<PathBuf> {
    let name = name.replace('.', "/");
    let mut files = Vec::new();
    if let Some(dir) = &path.config {
        files.push(into_shown(dir.join(format!("lua/{name}.lua"))));
        files.push(into_shown(dir.join(format!("lua/{name}/init.lua"))));
    }
    files.extend(
        path.user
            .split(';')
            .filter(|template| !template.is_empty())
            .map(|template| PathBuf::from(template.replace('?', &name))),
    );
    files
}

fn tried_files(files: &[PathBuf]) -> String {
    files
        .iter()
        .map(|file| format!("no file '{}'", file.display()))
        .collect::<Vec<_>>()
        .join("\n\t")
}

/// A template can name a directory before its init.lua. Keep the first refusal in case no file loads.
fn find_module(
    files: &[PathBuf],
    cached: Option<&Cached>,
    refusal: &mut Option<(PathBuf, io::Error)>,
) -> Option<Cached> {
    for file in files {
        // The cache walk may have skipped an earlier candidate, for example a large ?.lua.
        if let Some(hit) = cached.filter(|hit| hit.file.as_ref() == file.as_path()) {
            return Some(hit.clone());
        }
        let mut source = Vec::new();
        match open_regular(file).and_then(|mut f| f.read_to_end(&mut source)) {
            Ok(_) => return Some(Cached::new(file, &source)),
            Err(err) if err.kind() == io::ErrorKind::InvalidInput && refusal.is_none() => {
                *refusal = Some((file.clone(), err));
            }
            Err(_) => {}
        }
    }
    None
}

fn load_module(lua: &Lua, modules: &Modules, name: String, cached: Cached) -> mlua::Result<MultiValue> {
    let loader = cached.loader(lua, &name)?;
    modules.cache.borrow_mut().insert(name, cached);
    Ok(loader)
}

fn refused(lua: &Lua, name: &str, file: &str, err: mlua::Error) -> mlua::Error {
    let why = match err {
        mlua::Error::SyntaxError { message, .. } => message,
        other => other.to_string(),
    };
    error::raise(
        lua,
        ErrorKind::InvalidArgument,
        format!("error loading module '{name}' from file '{file}':\n\t{why}"),
    )
}

fn fetch(
    lua: Lua,
    (name, tried): (String, Vec<String>),
) -> impl std::future::Future<Output = mlua::Result<MultiValue>> {
    let setup = Shared::of(&lua).and_then(|shared| {
        let task = shared.running.task().filter(|_| !is_embedded(&name));
        Ok((task, Modules::of(&lua)?))
    });
    let message = not_found(&name, &tried);
    async move {
        let (task, modules) = setup?;
        let Some(task) = task else {
            return (mlua::Nil, message).into_lua_multi(&lua);
        };
        let vfs = Arc::clone(&task.core.services().vfs);
        let found = loop {
            let generation = modules.generation.get();
            let fills = modules.fills.get();
            let path = module_path(&lua)?;
            let read = Box::pin(read_first(Arc::clone(&vfs), candidates(&name, &path)));
            let found = match select(read, Box::pin(task.cancel.cancelled())).await {
                Either::Left((found, _)) => found,
                Either::Right(_) => return Err(error::cancelled()),
            };
            let invalidated = modules.generation.get() != generation
                && match &found {
                    Ok((file, _)) => modules.invalidated(file, generation),
                    Err(files) => files.iter().any(|file| modules.invalidated(file, generation)),
                };
            if (modules.fills.get() != fills || invalidated)
                && let Some(cached) = modules.cached(&name)
            {
                return cached.loader(&lua, &name);
            }
            if !invalidated {
                break found;
            }
        };
        match found {
            Ok((file, source)) => load_module(&lua, &modules, name, Cached::new(&file, &source)),
            Err(files) => {
                let mut tried = tried;
                tried.push(tried_files(&files));
                (mlua::Nil, not_found(&name, &tried)).into_lua_multi(&lua)
            }
        }
    }
}

fn not_found(name: &str, tried: &[String]) -> String {
    let mut message = format!("module '{name}' not found:");
    for line in tried {
        message.push_str("\n\t");
        message.push_str(line.trim_start_matches(['\n', '\t']));
    }
    message
}

async fn read_first(vfs: Arc<dyn Vfs>, files: Vec<PathBuf>) -> Result<(PathBuf, Vec<u8>), Vec<PathBuf>> {
    let mut tried = Vec::new();
    for file in files {
        match vfs.read(&file).await {
            Ok(bytes) => return Ok((file, bytes.to_vec())),
            Err(_) => tried.push(file),
        }
    }
    Err(tried)
}

pub(crate) fn forget_under(lua: &Lua, dir: &Path) -> mlua::Result<()> {
    let modules = Modules::of(lua)?;
    modules
        .cache
        .borrow_mut()
        .retain(|_, source| !source.file.starts_with(dir));
    unload(&modules, dir)
}

fn unload(modules: &Modules, dir: &Path) -> mlua::Result<()> {
    let generation = modules.generation.get() + 1;
    modules.generation.set(generation);
    modules.changed.borrow_mut().insert(dir.to_owned(), generation);
    let mut origins = modules.origins.borrow_mut();
    let names: Vec<_> = origins
        .iter()
        .filter(|(_, (file, _))| file.starts_with(dir))
        .map(|(n, _)| n.clone())
        .collect();
    for name in names {
        modules.loaded.raw_remove(name.as_str())?;
        origins.remove(&name);
    }
    Ok(())
}

/// A module loaded while a load unit runs belongs to the unit, whose rollback removes it from
/// `package.loaded`.
fn owned(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<Function> {
    let shared = Rc::clone(shared);
    lua.create_function(move |lua, (name, data, from_path): (String, mlua::Value, bool)| {
        let modules = Modules::of(lua)?;
        let mut origins = modules.origins.borrow_mut();
        let generation = if let Some(file) = modules.origin(&name, &data, from_path) {
            let generation = origins
                .get(&name)
                .filter(|(origin, _)| origin == &file)
                .map_or_else(|| modules.generation.get(), |(_, id)| *id);
            origins.insert(name.clone(), (file, generation));
            Some(generation)
        } else {
            origins.remove(&name);
            None
        };
        drop(origins);
        let Some(unit) = shared.units.recording() else {
            return Ok(generation);
        };
        let loaded = modules.loaded.clone();
        crate::api::update(lua, |cx, _| {
            cx.editor().units.record(
                unit,
                Box::new(move |_| {
                    // A raw store runs no Lua code, so it may happen under the editor's borrow.
                    if modules.origins.borrow().get(&name).map(|(_, id)| *id) != generation {
                        return;
                    }
                    modules.origins.borrow_mut().remove(&name);
                    if let Err(err) = loaded.raw_set(name, mlua::Nil) {
                        tracing::debug!(target: "ned_lua", "unloading a rolled-back module: {err}");
                    }
                }),
            );
        })?;
        Ok(generation)
    })
}

/// Queue eviction for the same core turn that publishes the new sources. A fill already
/// running may still be reading the old checkout.
pub(crate) async fn refresh_checkout(core: &AsyncCx, dir: PathBuf) {
    let Some(vm) = Vm::of(core) else { return };
    let Ok(modules) = Modules::of(vm.lua()) else {
        return;
    };
    modules
        .replacements
        .borrow_mut()
        .insert(dir, modules.started.get() + 1);
    refresh(core).await;
}

/// The walk must start after the refresh request so it sees all preceding writes.
/// If a fill is in progress, wait for a newer one or start it.
pub(crate) async fn refresh(core: &AsyncCx) -> usize {
    let Some(vm) = Vm::of(core) else {
        return 0;
    };
    let Ok(modules) = Modules::of(vm.lua()) else {
        return 0;
    };
    let fresh = modules.started.get() + 1;
    while modules.fills.get() < fresh {
        if modules.filling.get() {
            fill_ended(&modules).await;
        } else {
            fill(core, &vm, &modules).await;
        }
    }
    modules.cache.borrow().len()
}

async fn fill_ended(modules: &Modules) {
    let wait = modules.waiting.register();
    poll_fn(|cx| {
        if !modules.filling.get() {
            return Poll::Ready(());
        }
        wait.pending(cx)
    })
    .await;
}

async fn fill(core: &AsyncCx, vm: &Vm, modules: &Rc<Modules>) {
    let number = modules.started.get() + 1;
    modules.started.set(number);
    let _filling = Filling::start(Rc::clone(modules));
    // A fill started from Rust runs outside Lua, where `config_dir` cannot ask the editor; only
    // `run_startup` sets the directory, so take it here for the other startup paths.
    if modules.config.borrow().is_none() {
        let dir = core.read(|r| crate::unit::config_dir(r.editor())).ok().flatten();
        *modules.config.borrow_mut() = dir;
    }
    let path = module_path(vm.lua()).unwrap_or_default();
    let vfs = Arc::clone(&core.services().vfs);
    let files = index(&vfs, &roots(&path)).await;
    let cache = read_cache(files, |path| vfs.read(path)).await;
    if module_path(vm.lua()).unwrap_or_default() != path {
        return;
    }
    *modules.cache.borrow_mut() = cache;
    modules.replacements.borrow_mut().retain(|dir, first| {
        if *first > number {
            return true;
        }
        if let Err(err) = unload(modules, dir) {
            tracing::warn!(target: "ned_lua", "unloading {}: {err}", dir.display());
        }
        false
    });
    modules.fills.set(number);
}

/// Bound outstanding reads and keep the first successful entry in search path order.
async fn read_cache<F, B>(files: Vec<(String, PathBuf)>, read: impl Fn(&Path) -> F) -> HashMap<String, Cached>
where
    F: Future<Output = std::io::Result<B>>,
    B: AsRef<[u8]>,
{
    let mut cache = HashMap::with_capacity(files.len());
    let mut reads = stream::iter(files)
        .map(|(name, file)| {
            let source = read(&file);
            async move { (name, file, source.await) }
        })
        .buffered(16);
    while let Some((name, file, source)) = reads.next().await {
        let Ok(source) = source else { continue };
        cache
            .entry(name)
            .or_insert_with(|| Cached::new(&file, source.as_ref()));
    }
    cache
}

/// Wake waiters even if the task drops mid-fill so another waiter can retry.
struct Filling(Rc<Modules>);

impl Filling {
    fn start(modules: Rc<Modules>) -> Self {
        modules.filling.set(true);
        Filling(modules)
    }
}

impl Drop for Filling {
    fn drop(&mut self) {
        self.0.filling.set(false);
        self.0.waiting.wake();
    }
}

async fn index(vfs: &Arc<dyn Vfs>, roots: &[Root]) -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();
    for root in roots {
        let real = vfs
            .canonicalize(&root.dir)
            .await
            .unwrap_or_else(|_| root.dir.clone());
        let mut pending = vec![(root.dir.clone(), real, Vec::<PathBuf>::new())];
        while let Some((dir, real, mut ancestors)) = pending.pop() {
            if ancestors.contains(&real) {
                continue;
            }
            ancestors.push(real.clone());
            let Ok(entries) = vfs.list_dir(&dir).await else {
                continue;
            };
            for entry in entries {
                let path = dir.join(&entry.name);
                let link = entry.stat.kind == FileKind::Symlink;
                let stat = match entry.stat.kind {
                    FileKind::Symlink => match vfs.stat(&path).await {
                        Ok(stat) => stat,
                        Err(_) => continue,
                    },
                    _ => entry.stat,
                };
                match stat.kind {
                    FileKind::Dir if ancestors.len() <= MAX_DEPTH => {
                        let child = if link {
                            let Ok(target) = vfs.canonicalize(&path).await else {
                                continue;
                            };
                            target
                        } else {
                            real.join(&entry.name)
                        };
                        pending.push((path, child, ancestors.clone()));
                    }
                    FileKind::File if stat.len <= MAX_MODULE_BYTES => {
                        let relative = path.strip_prefix(&root.dir).unwrap_or(&path);
                        if let Some(name) = module_name(relative, root.layout).filter(|n| !is_embedded(n)) {
                            files.push((name, path));
                        }
                    }
                    _ => {}
                }
                if files.len() >= MAX_MODULES {
                    return files;
                }
            }
        }
    }
    files
}

pub(crate) fn fills(lua: &Lua) -> u64 {
    Modules::of(lua).map_or(0, |m| m.fills.get())
}

pub(crate) fn cached(lua: &Lua) -> usize {
    Modules::of(lua).map_or(0, |m| m.cache.borrow().len())
}

fn refill(cx: &mut ned_core::Cx<'_>, _args: &[Value]) -> Result<Value, ned_core::CmdError> {
    cx.spawn(TaskScope::Detached, "lua.modules", |core| {
        Box::pin(async move {
            refresh(&core).await;
        })
    });
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let triggers = [
        EventKind::StartupIdle,
        EventKind::Feature(Arc::from("pkg.changed")),
    ];
    for kind in triggers {
        let unit = reg.unit();
        reg.on(Subscription {
            id: SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(refill)),
            owner: unit,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_modules_keep_aliases_but_do_not_repeat_ancestors() {
        let mut h = ned_app::headless::Harness::new(ned_app::headless::HarnessOpts {
            files: vec![("lua/x/a.lua".into(), "return true".into())],
            ..Default::default()
        })
        .expect("editor");
        let dir = h.path("lua");
        if !ned_platform::test_tools::symlink_or_skip(&dir, dir.join("x/back")) {
            return;
        }
        if !ned_platform::test_tools::symlink_or_skip(dir.join("x"), dir.join("alias")) {
            return;
        }
        let mut names = h
            .run("index", move |core| async move {
                index(
                    &core.services().vfs,
                    &[Root {
                        dir,
                        layout: Layout::File,
                    }],
                )
                .await
                .into_iter()
                .map(|(n, _)| n)
                .collect::<Vec<_>>()
            })
            .expect("indexed");
        names.sort();
        assert_eq!(names, ["alias.a", "x.a"]);
    }

    #[test]
    fn a_stalled_first_read_bounds_the_work_behind_it_and_wins_the_name() {
        use std::task::Context;
        let started = Cell::new(0);
        let ready = Cell::new(false);
        let files = (0..128)
            .map(|n| ("name".to_owned(), PathBuf::from(n.to_string())))
            .collect();
        let mut fill = std::pin::pin!(read_cache(files, |path| {
            started.set(started.get() + 1);
            let first = path == Path::new("0");
            let ready = &ready;
            poll_fn(move |cx| {
                if first && !ready.get() {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                } else {
                    Poll::Ready(Ok([u8::from(first)]))
                }
            })
        }));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(fill.as_mut().poll(&mut cx).is_pending());
        assert!(started.get() <= 16);
        ready.set(true);
        let cache = (0..128)
            .find_map(|_| match fill.as_mut().poll(&mut cx) {
                Poll::Ready(cache) => Some(cache),
                Poll::Pending => None,
            })
            .expect("reads finished");
        assert_eq!(&*cache["name"].source, &[1]);
    }

    #[test]
    fn a_cancelled_refresh_unregisters_from_an_unfinished_fill() {
        let vm = Vm::new().expect("vm");
        let modules = Modules::of(vm.lua()).expect("modules");
        let _filling = Filling::start(Rc::clone(&modules));
        let mut wait = Box::pin(fill_ended(&modules));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for _ in 0..3 {
            assert!(wait.as_mut().poll(&mut cx).is_pending());
        }
        assert!(!modules.waiting.is_empty());
        drop(wait);
        assert!(modules.waiting.is_empty());
    }
}
