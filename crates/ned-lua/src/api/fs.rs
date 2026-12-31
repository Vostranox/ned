// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Async file operations run off the core thread through the Vfs. Watches are local only.
//! Restrict reads to regular files because devices and FIFOs can block indefinitely.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use futures_util::future::{Either, select};
use mlua::{Function, Lua, MultiValue, Table, UserData, UserDataMethods};
use ned_base::{CancelToken, ErrorKind, Kinded as _};
use ned_core::files::save;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::{AsyncCx, CmdError};
use ned_platform::fs::{Bytes, Expect, FileKind, SaveRequest, Stat, Vfs};
use ned_platform::watch::{ChangeKind, Depth, FsBatch, IgnoreFiles, WatchSpec, WatchSub};

use super::spawn::{Wakeup, run_reported};
use super::{calling_task, field};
use crate::callable::origin_of;
use crate::error;
use crate::unit;
use crate::vm::Shared;

pub const READ_LIMIT: u64 = 64 << 20;

/// Match the directory listings' debounce.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(200);

/// A suspended callback can fall behind. Collapse the backlog into a rescan.
pub const MAX_QUEUED: usize = 64;

struct Call {
    core: AsyncCx,
    vfs: Arc<dyn Vfs>,
    cancel: CancelToken,
    path: PathBuf,
}

impl Call {
    fn new(lua: &Lua, api: &str, path: &str) -> mlua::Result<Call> {
        let task = calling_task(lua)?;
        Ok(Call {
            vfs: Arc::clone(&task.core.services().vfs),
            core: task.core,
            cancel: task.cancel,
            path: resolve(lua, api, path)?,
        })
    }

    async fn run<T>(&self, io: impl Future<Output = io::Result<T>>) -> mlua::Result<io::Result<T>> {
        if self.cancel.is_cancelled() {
            return Err(error::cancelled());
        }
        let cancel = self.cancel.clone();
        let cancelled = Box::pin(async move { cancel.cancelled().await });
        match select(Box::pin(io), cancelled).await {
            Either::Left((result, _)) => Ok(result),
            Either::Right(_) => Err(error::cancelled()),
        }
    }
}

/// Windows paths to WSL shares become `/wsl:` paths when WSL is available.
fn resolve(lua: &Lua, api: &str, path: &str) -> mlua::Result<PathBuf> {
    let resolved = ned_platform::path::expand_tilde(Path::new(path));
    if !ned_platform::fs::ssh::is_absolute(&resolved) {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("{api}: {path:?} is not an absolute path"),
        ));
    }
    Ok(ned_platform::fs::ssh::as_remote(&resolved).into_owned())
}

fn io_error(api: &str, path: &Path, err: &io::Error) -> mlua::Error {
    mlua::Error::external(error::ApiError {
        kind: ErrorKind::of_io(err),
        message: format!("{api}: {}: {err}", ned_platform::path::shown(path)),
    })
}

fn kind_name(kind: FileKind) -> &'static str {
    match kind {
        FileKind::File => "file",
        FileKind::Dir => "dir",
        FileKind::Symlink => "symlink",
        FileKind::Other => "other",
    }
}

fn seconds(t: Option<SystemTime>) -> Option<f64> {
    t.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
}

fn stat_table(lua: &Lua, stat: &Stat) -> mlua::Result<Table> {
    let table = lua.create_table_with_capacity(0, 4)?;
    table.set("kind", kind_name(stat.kind))?;
    table.set("size", stat.len)?;
    table.set("mtime", seconds(stat.mtime))?;
    table.set("mode", stat.mode)?;
    Ok(table)
}

fn too_large(path: &Path, size: u64, max: u64) -> mlua::Error {
    mlua::Error::external(error::ApiError {
        kind: ErrorKind::TooLarge,
        message: format!(
            "ned.fs.read: {} holds {size} bytes, more than {max}",
            ned_platform::path::shown(path)
        ),
    })
}

fn grew_too_large(path: &Path, max: u64) -> mlua::Error {
    mlua::Error::external(error::ApiError {
        kind: ErrorKind::TooLarge,
        message: format!(
            "ned.fs.read: {} holds more than {max} bytes",
            ned_platform::path::shown(path)
        ),
    })
}

fn read(
    lua: Lua,
    (path, opts): (String, Option<Table>),
) -> impl Future<Output = mlua::Result<mlua::LuaString>> {
    let setup = Call::new(&lua, "ned.fs.read", &path)
        .and_then(|call| Ok((call, field::<u64>(opts.as_ref(), "max")?.unwrap_or(READ_LIMIT))));
    async move {
        let (call, max) = setup?;
        let stat = call
            .run(call.vfs.stat(&call.path))
            .await?
            .map_err(|err| io_error("ned.fs.read", &call.path, &err))?;
        if stat.kind != FileKind::File {
            return Err(mlua::Error::external(error::ApiError {
                kind: ErrorKind::InvalidArgument,
                message: format!(
                    "ned.fs.read: {} is a {}, not a regular file",
                    ned_platform::path::shown(&call.path),
                    kind_name(stat.kind)
                ),
            }));
        }
        if stat.len > max {
            return Err(too_large(&call.path, stat.len, max));
        }
        // The read also checks the limit in case `stat` missed the size (procfs) or the file grew.
        let bytes = call
            .run(call.vfs.read_max(&call.path, max))
            .await?
            .map_err(|err| match err.kind() {
                io::ErrorKind::FileTooLarge => grew_too_large(&call.path, max),
                _ => io_error("ned.fs.read", &call.path, &err),
            })?;
        lua.create_string(&bytes[..])
    }
}

fn write(
    lua: Lua,
    (path, data, opts): (String, mlua::LuaString, Option<Table>),
) -> impl Future<Output = mlua::Result<()>> {
    let setup = Call::new(&lua, "ned.fs.write", &path).and_then(|call| {
        let create_parents = field::<bool>(opts.as_ref(), "create_parents")?.unwrap_or(false);
        Ok((call, create_parents, Bytes::from(data.as_bytes().to_vec())))
    });
    async move {
        let (call, create_parents, bytes) = setup?;
        let stat = call.run(call.vfs.stat(&call.path)).await?.ok();
        let refused = |err: CmdError| match err {
            CmdError::Cancelled => error::cancelled(),
            err => mlua::Error::external(error::ApiError {
                kind: err.kind(),
                message: format!("ned.fs.write: {err}"),
            }),
        };
        // Hard links can require in-place writes, so wait for any save of the same file.
        let turn = save::write_turn(&call.core, &call.path, stat.as_ref(), &call.cancel);
        let turn = turn.await.map_err(refused)?;
        let request = SaveRequest {
            create_parents,
            ..save::request(&call.core, Expect::Any).map_err(refused)?
        };
        call.run(save::write_in_turn(&call.core, &call.path, turn, bytes, request))
            .await?
            .map(drop)
            .map_err(|err| io_error("ned.fs.write", &call.path, &err))
    }
}

fn stat(lua: Lua, path: String) -> impl Future<Output = mlua::Result<Option<Table>>> {
    let setup = Call::new(&lua, "ned.fs.stat", &path);
    async move {
        let call = setup?;
        match call.run(call.vfs.stat(&call.path)).await? {
            Ok(stat) => Ok(Some(stat_table(&lua, &stat)?)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(io_error("ned.fs.stat", &call.path, &err)),
        }
    }
}

fn list(lua: Lua, path: String) -> impl Future<Output = mlua::Result<Table>> {
    let setup = Call::new(&lua, "ned.fs.list", &path);
    async move {
        let call = setup?;
        let mut entries = call
            .run(call.vfs.list_dir(&call.path))
            .await?
            .map_err(|err| io_error("ned.fs.list", &call.path, &err))?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let list = lua.create_table_with_capacity(entries.len(), 0)?;
        for entry in entries {
            let table = stat_table(&lua, &entry.stat)?;
            table.set("name", entry.name.to_string_lossy().as_ref())?;
            list.push(table)?;
        }
        Ok(list)
    }
}

#[derive(Default)]
struct Watches {
    next: Cell<u64>,
    live: RefCell<HashMap<u64, Watched>>,
}

struct Watched {
    _sub: WatchSub,
    task: CancelToken,
}

impl Drop for Watched {
    /// Removal lets a running callback finish.
    fn drop(&mut self) {
        self.task.cancel();
    }
}

impl Watches {
    fn of(lua: &Lua) -> mlua::Result<Rc<Watches>> {
        lua.app_data_ref::<Rc<Watches>>()
            .map(|w| Rc::clone(&w))
            .ok_or_else(|| mlua::Error::runtime("ned.fs.watch is not installed"))
    }
}

struct Watch(u64);

impl UserData for Watch {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |lua, this, ()| {
            Watches::of(lua)?.live.borrow_mut().remove(&this.0);
            Ok(())
        });
    }
}

/// The hub thread queues batches for the watch's task.
#[derive(Default)]
struct Queue {
    batches: Mutex<VecDeque<FsBatch>>,
    ready: Wakeup,
}

impl Queue {
    fn push(&self, batch: FsBatch) {
        let mut batches = self.batches.lock().unwrap_or_else(PoisonError::into_inner);
        if batches.len() >= MAX_QUEUED {
            batches.clear();
            batches.push_back(FsBatch {
                changes: Vec::new(),
                rescan: true,
            });
        } else {
            batches.push_back(batch);
        }
        drop(batches);
        self.ready.wake();
    }

    fn pop(&self) -> Option<FsBatch> {
        self.batches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }
}

fn watch(lua: &Lua, (dir, func, opts): (String, Function, Option<Table>)) -> mlua::Result<Watch> {
    let shared = Shared::of(lua)?;
    let root = resolve(lua, "ned.fs.watch", &dir)?;
    if ned_platform::fs::ssh::is_remote(&root) {
        return Err(error::raise(
            lua,
            ErrorKind::Unsupported,
            "ned.fs.watch: cannot watch a remote directory",
        ));
    }
    let debounce = match field::<f64>(opts.as_ref(), "debounce_ms")? {
        Some(ms) => super::timer::millis(ms).ok_or_else(|| {
            error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("ned.fs.watch: debounce_ms {ms:?}"),
            )
        })?,
        None => WATCH_DEBOUNCE,
    };
    let depth = if field::<bool>(opts.as_ref(), "recursive")?.unwrap_or(false) {
        Depth::Tree {
            ignore: IgnoreFiles::None,
            exclude_git_dir: true,
        }
    } else {
        Depth::Dir
    };
    let core = shared.core()?;
    let watches = Watches::of(lua)?;
    let id = watches.next.get() + 1;
    watches.next.set(id);
    let spec = WatchSpec {
        root,
        depth,
        filter: None,
        debounce,
        max_latency: debounce.saturating_mul(5),
    };
    let queue = Arc::new(Queue::default());
    let sink = Arc::clone(&queue);
    let sub = core
        .services()
        .watch
        .subscribe(spec, Arc::new(move |batch| sink.push(batch)));
    let task = CancelToken::detached();
    let name = format!("ned.fs.watch {}", origin_of(&func));
    let deliveries = deliver(
        Rc::clone(&shared),
        core.clone(),
        func,
        name.clone(),
        queue,
        task.clone(),
    );
    let adoption = shared.units.adoption();
    core.spawn(
        TaskScope::Detached,
        &name,
        unit::adopted(Rc::clone(&shared), adoption, deliveries),
    );
    watches.live.borrow_mut().insert(id, Watched { _sub: sub, task });
    if let Some(unit) = shared.units.recording() {
        let owned = Rc::downgrade(&watches);
        super::update(lua, |cx, _| {
            cx.editor().units.record(
                unit,
                Box::new(move |_| {
                    if let Some(watches) = owned.upgrade() {
                        watches.live.borrow_mut().remove(&id);
                    }
                }),
            );
        })?;
        shared.units.count(|r| r.hooks += 1);
    }
    Ok(Watch(id))
}

async fn deliver(
    shared: Rc<Shared>,
    core: AsyncCx,
    func: Function,
    name: String,
    queue: Arc<Queue>,
    removed: CancelToken,
) {
    loop {
        if removed.is_cancelled() {
            return;
        }
        let Some(batch) = queue.pop() else {
            if let Either::Right(_) = select(pin!(queue.ready.wait()), pin!(removed.cancelled())).await {
                return;
            }
            continue;
        };
        let args = shared
            .lua()
            .and_then(|lua| changes(&lua, &batch))
            .map(|changes| MultiValue::from_vec(vec![mlua::Value::Table(changes)]));
        // Report the error and keep delivering batches.
        let _ = run_reported(&shared, &core, &func, args, CancelToken::detached(), &name).await;
    }
}

fn changes(lua: &Lua, batch: &FsBatch) -> mlua::Result<Table> {
    let table = lua.create_table_with_capacity(batch.changes.len(), 1)?;
    let mut rescan = batch.rescan;
    for change in &batch.changes {
        // Lua file calls take UTF-8 paths. A replacement character could name a different file.
        if change.path.to_str().is_none()
            || matches!(&change.kind, ChangeKind::Renamed { from } if from.to_str().is_none())
        {
            rescan = true;
            continue;
        }
        let entry = lua.create_table_with_capacity(0, 3)?;
        entry.set("path", ned_platform::path::shown(&change.path).as_ref())?;
        let (kind, from) = match &change.kind {
            ChangeKind::Created => ("created", None),
            ChangeKind::Modified => ("modified", None),
            ChangeKind::Removed => ("removed", None),
            ChangeKind::Renamed { from } => ("renamed", Some(super::path_string(from))),
            ChangeKind::Metadata => ("metadata", None),
        };
        entry.set("kind", kind)?;
        entry.set("from", from)?;
        table.push(entry)?;
    }
    table.set("rescan", rescan)?;
    Ok(table)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "fs", |vm| {
        let lua = vm.lua();
        lua.set_app_data(Rc::new(Watches::default()));
        let fs = vm.namespace("fs")?;
        fs.set("read", lua.create_async_function(read)?)?;
        fs.set("write", lua.create_async_function(write)?)?;
        fs.set("stat", lua.create_async_function(stat)?)?;
        fs.set("list", lua.create_async_function(list)?)?;
        fs.set("watch", lua.create_function(watch)?)
    })
}

#[cfg(test)]
mod tests {
    use ned_platform::watch::FsChange;

    use super::*;

    #[test]
    fn a_watch_rescans_instead_of_naming_a_different_file() {
        let vm = crate::Vm::new().unwrap();
        let raw = PathBuf::from(ned_platform::test_tools::not_unicode("dir/a", ".txt"));
        let valid = "dir/a\u{fffd}.txt";
        let renamed = FsChange {
            path: valid.into(),
            kind: ChangeKind::Renamed {
                from: "dir/old".into(),
            },
        };
        for invalid in [
            FsChange {
                path: raw.clone(),
                kind: ChangeKind::Modified,
            },
            FsChange {
                path: "dir/new".into(),
                kind: ChangeKind::Renamed { from: raw },
            },
        ] {
            let batch = FsBatch {
                changes: vec![invalid, renamed.clone()],
                rescan: false,
            };
            let seen = changes(vm.lua(), &batch).unwrap();
            assert!(seen.get::<bool>("rescan").unwrap());
            assert_eq!(seen.raw_len(), 1);
            let entry = seen.get::<Table>(1).unwrap();
            assert_eq!(entry.get::<String>("path").unwrap(), valid);
            assert_eq!(entry.get::<String>("from").unwrap(), "dir/old");
        }
    }
}
