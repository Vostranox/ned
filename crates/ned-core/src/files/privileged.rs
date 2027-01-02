// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Privilege belongs to a local file. Writing to another path starts as the user.
//! Each operation runs a fresh helper off the core. Recheck the expected revision after
//! authorization and never allow a partial read to become a writable buffer.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, CpuPool, ErrorKind, KeymapId, Kinded, ModeId, Prio, ViewId};
use ned_platform::fs::privileged::macos::{self as osascript, Refusal, Staged};
use ned_platform::fs::privileged::{self as helper, ASKPASS_VAR, Method, RUN_DIR, RootSave, SavedAsRoot};
use ned_platform::fs::ssh::is_remote;
use ned_platform::fs::{Bytes, Expect, SaveRequest, SavedFile, Stat, ops, save_copies};
use ned_proc::{
    Capture, ChildContext, Collector, EnvPolicy, ExitStatus, JobIo, JobSpec, KillPolicy, Owner, Session,
};
use ned_text::Text;
use smallvec::SmallVec;
use xxhash_rust::xxh3::xxh3_128;

use super::context;
use super::encoding::{FileForm, decode, encode};
use super::save::{self, WriteError};
use super::sync::{self, Synced};
use super::visit::{self, shown};
use crate::buffer::{Buffer, BufferFlags};
use crate::command::args::{ArgSpec, ArgValue, Args, cancellable};
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::{Invocation, Prefix};
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::event::hooks::HookErrors;
use crate::mode::activate::{self, set_minor};
use crate::mode::{Detect, ModeDef, ModeKind};
use crate::option::opt;
use crate::prompt::{Asker, ask};
use crate::registry::{RegisterError, Registrar};

pub const SUDO_EDIT: &str = "file.sudo_edit";

pub const SUDO_MODE: &str = "sudo-edit";

pub const OUTPUT_LIMIT: usize = (visit::MAX_TEXT_BYTES - 1) as usize;

/// Limit helper diagnostics and save output separately from file contents.
const WORDS_LIMIT: usize = 64 << 10;

const HELPERS: [&str; 4] = ["auto", "sudo", "osascript", "uac"];

crate::declare_options! {
    /// How `file.sudo_edit` reads and saves files as root: `sudo` runs `sudo -A`, which asks for the
    /// password in the echo area; `osascript` asks in macOS's administrator dialog (Touch ID included);
    /// `uac` asks in Windows' consent prompt (UAC) and copies as the administrator; `auto` is `osascript`
    /// on macOS, `uac` on Windows and `sudo` elsewhere. `sudo` serves a Mac reached over SSH, where no
    /// dialog can show.
    pub ROOT_HELPER: Arc<str> = "files.root_helper", default Arc::from("auto"), scopes GLOBAL,
        flags PERSIST, type crate::option::OptType::Enum(HELPERS.map(Arc::from).into()),
        example Arc::from("sudo");
}

fn method(ed: &Editor) -> Method {
    let name = opt(ed, ROOT_HELPER, BufferId::default(), ViewId::default());
    Method::named(&name).unwrap_or_else(Method::native)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Privileged {
    pub host: Arc<str>,
    pub path: PathBuf,
}

impl Privileged {
    pub fn of(buffer: &Buffer) -> Option<&Privileged> {
        let mark = buffer.ext.get::<Privileged>()?;
        buffer
            .file
            .as_ref()
            .is_some_and(|file| file.path == mark.path)
            .then_some(mark)
    }
}

pub fn is_privileged(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers.get(buffer).and_then(Privileged::of).is_some()
}

/// Reuse the API server's askpass helper only if the user hasn't set `SUDO_ASKPASS`.
/// With no terminal, `sudo -A` needs askpass. Never log the password or keep it in history.
fn askpass_env(env: &EnvPolicy) -> Vec<(OsString, Option<OsString>)> {
    let built = env.build(ChildContext::Job, &[]);
    let var = |name: &str| built.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    if var(ASKPASS_VAR).is_some() {
        return Vec::new();
    }
    var("GIT_ASKPASS")
        .or_else(|| var("SSH_ASKPASS"))
        .cloned()
        .map(|helper| vec![(OsString::from(ASKPASS_VAR), Some(helper))])
        .unwrap_or_default()
}

/// After stdout reached EOF, `truncated` can still refer to stderr alone.
fn check_read_size(path: &Path, len: u64, truncated: bool) -> CmdResult {
    if len >= visit::MAX_TEXT_BYTES || (truncated && len == OUTPUT_LIMIT as u64) {
        return Err(visit::too_large(path));
    }
    Ok(())
}

fn runnable_method(core: &AsyncCx) -> Result<Method, CmdError> {
    let method = core.read(|r| method(r.editor()))?;
    method
        .runs_here()
        .map_err(|err| CmdError::failed(ErrorKind::Unsupported, &err.to_string()))?;
    Ok(method)
}

fn command_error(err: &std::io::Error) -> CmdError {
    CmdError::failed(ErrorKind::of_io(err), &err.to_string())
}

fn last_words(said: &str) -> &str {
    said.trim().lines().last().unwrap_or("sudo failed")
}

/// A consent prompt can block workers needed by other files.
async fn blocking<T: Send + 'static>(
    core: &AsyncCx,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CmdError> {
    let rt = core.services().rt.clone();
    rt.spawn_blocking(work)
        .await
        .map_err(|e| CmdError::failed(ErrorKind::Io, &e.to_string()))
}

/// Prepare a helper on the I/O pool. It can need the disk for both its program and its arguments.
pub(super) async fn prepare<T: Send + 'static>(
    core: &AsyncCx,
    cancel: &CancelToken,
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, CmdError> {
    let result = core
        .services()
        .cpu
        .run(Prio::Io, cancel.clone(), move |_| work())
        .await?;
    cancel.check()?;
    result.map_err(|err| command_error(&err))
}

#[expect(
    clippy::disallowed_methods,
    reason = "`run` builds the arguments on the I/O pool"
)]
async fn read_through_helper(
    core: &AsyncCx,
    path: &Path,
    cancel: &CancelToken,
) -> Result<(Bytes, bool), CmdError> {
    match runnable_method(core)? {
        Method::SudoAskpass => {
            let output = Capture::Collect { limit: OUTPUT_LIMIT };
            let target = path.to_owned();
            let args = move || Ok((helper::read_args(&target), output));
            let mut finished = run(core, Method::SudoAskpass, args, None, cancel, cancel).await?;
            if let Err(said) = &finished
                && let Some(args) = helper::read_retry(path, said)
            {
                let retry = move || Ok((args, output));
                finished = run(core, Method::SudoAskpass, retry, None, cancel, cancel).await?;
            }
            finished.map_err(|said| read_failure(last_words(&said)))
        }
        Method::Osascript => {
            let (owner, staged) = Staging::new(core, None, cancel).await?;
            let target = path.to_owned();
            let args = move || {
                let args = helper::osascript_read_args(&target, &staged, OUTPUT_LIMIT as u64)?;
                Ok((args, Capture::Discard))
            };
            let finished = run(core, Method::Osascript, args, None, cancel, cancel).await?;
            if let Err(said) = finished {
                return Err(match osascript::refusal(&said) {
                    Refusal::Cancelled => CmdError::Cancelled,
                    Refusal::Failed(reason) => read_failure(&reason),
                });
            }
            owner.read(core, cancel).await
        }
        Method::UacHelper => {
            let program = prepare(core, cancel, helper::helper_program).await?;
            let (target, limit) = (path.to_path_buf(), OUTPUT_LIMIT as u64);
            let stop = cancel.clone();
            let read = blocking(core, move || {
                helper::read_elevated(&program, &target, limit, &stop)
            })
            .await?;
            cancel.check()?;
            match read {
                Ok(bytes) => Ok((Bytes::from(bytes), false)),
                Err(err) if err.kind() == std::io::ErrorKind::FileTooLarge => Err(visit::too_large(path)),
                Err(err) => {
                    let missing = matches!(
                        err.kind(),
                        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidFilename
                    );
                    let kind = if missing {
                        ErrorKind::NotFound
                    } else if helper::is_refusal(&err) {
                        ErrorKind::PermissionDenied
                    } else {
                        ErrorKind::of_io(&err)
                    };
                    Err(CmdError::failed(kind, &err.to_string()))
                }
            }
        }
    }
}

fn read_failure(reason: &str) -> CmdError {
    let kind = if helper::read_error_kind(reason) == std::io::ErrorKind::NotFound {
        ErrorKind::NotFound
    } else {
        ErrorKind::PermissionDenied
    };
    CmdError::failed(kind, &reason)
}

/// The owner transfers the file to the I/O pool for reading or cleanup, even on a cancelled lookup.
struct Staging {
    file: Option<Staged>,
    cpu: CpuPool,
    rt: tokio::runtime::Handle,
}

impl Staging {
    /// Leave only the name with the argument builder. The file must outlive the helper.
    async fn new(
        core: &AsyncCx,
        text: Option<Bytes>,
        cancel: &CancelToken,
    ) -> Result<(Self, PathBuf), CmdError> {
        let services = core.services();
        let (cpu, rt) = (services.cpu.clone(), services.rt.clone());
        prepare(core, cancel, move || {
            let file = Staged::new().map_err(staging)?;
            if let Some(text) = text {
                file.fill(&text).map_err(staging)?;
            }
            let path = file.path().to_path_buf();
            let owner = Self {
                file: Some(file),
                cpu,
                rt,
            };
            Ok((owner, path))
        })
        .await
    }

    async fn read(mut self, core: &AsyncCx, cancel: &CancelToken) -> Result<(Bytes, bool), CmdError> {
        let file = self.file.take().ok_or(CmdError::Cancelled)?;
        let (bytes, truncated) =
            prepare(core, cancel, move || file.read(OUTPUT_LIMIT).map_err(staging)).await?;
        Ok((Bytes::from(bytes), truncated))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let cleanup = self.cpu.run(Prio::Io, CancelToken::never(), move |_| drop(file));
            self.rt.spawn(cleanup);
        }
    }
}

fn staging(err: std::io::Error) -> std::io::Error {
    std::io::Error::new(err.kind(), format!("Cannot stage the file: {err}"))
}

#[expect(
    clippy::disallowed_methods,
    reason = "`run` builds the arguments on the I/O pool"
)]
async fn save_through_helper(
    core: &AsyncCx,
    path: &Path,
    bytes: Bytes,
    save: RootSave,
    cancel: &CancelToken,
) -> Result<Option<SavedAsRoot>, WriteError> {
    let never = CancelToken::never();
    let words = Capture::Collect { limit: WORDS_LIMIT };
    // The helper's own words are the whole message, as `sudo`'s are for a wrong password.
    let refused = |reason: &str| {
        let err = helper::save_error(reason);
        if ned_platform::fs::not_as_expected(&err) {
            WriteError::NotExpected
        } else {
            CmdError::failed(ErrorKind::PermissionDenied, &reason).into()
        }
    };
    let printed = match runnable_method(core)? {
        Method::SudoAskpass => {
            let (target, len) = (path.to_owned(), bytes.len());
            let args = move || Ok((helper::write_args(&target, &save, len)?, words));
            let finished = run(core, Method::SudoAskpass, args, Some(bytes), cancel, &never).await?;
            finished.map_err(|said| refused(last_words(&said)))?.0
        }
        Method::Osascript => {
            let len = bytes.len();
            let (_owner, staged) = Staging::new(core, Some(bytes), cancel).await?;
            let target = path.to_owned();
            let args = move || {
                let args = helper::osascript_write_args(&target, &staged, &save, len)?;
                Ok((args, words))
            };
            let finished = run(core, Method::Osascript, args, None, cancel, &never).await?;
            finished
                .map_err(|said| match osascript::refusal(&said) {
                    Refusal::Cancelled => CmdError::Cancelled.into(),
                    Refusal::Failed(reason) => refused(&reason),
                })?
                .0
        }
        Method::UacHelper => {
            let program = prepare(core, cancel, helper::helper_program).await?;
            let target = path.to_path_buf();
            let stop = cancel.clone();
            return blocking(core, move || {
                helper::write_elevated(&program, &target, &bytes, &save, &stop)
            })
            .await?
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::Interrupted && cancel.is_cancelled() {
                    return CmdError::Cancelled.into();
                }
                if ned_platform::fs::not_as_expected(&err) {
                    return WriteError::NotExpected;
                }
                let kind = if helper::is_refusal(&err) {
                    ErrorKind::PermissionDenied
                } else {
                    ErrorKind::of_io(&err)
                };
                CmdError::failed(kind, &err.to_string()).into()
            });
        }
    };
    helper::saved_file(path, &printed).map_err(|err| WriteError::of(path, &err))
}

/// Reads stay cancellable after launch. Writes pass a never-cancelled `running` token
/// because interruption could leave a partial file.
async fn run(
    core: &AsyncCx,
    method: Method,
    build: impl FnOnce() -> std::io::Result<(Vec<OsString>, Capture)> + Send + 'static,
    input: Option<Bytes>,
    cancel: &CancelToken,
    running: &CancelToken,
) -> Result<Result<(Bytes, bool), String>, CmdError> {
    let name = method.program().unwrap_or("the helper");
    let env = Arc::clone(&core.services().env);
    let (program, args, stdout, extra_env) = prepare(core, cancel, move || {
        let (args, stdout) = build()?;
        let extra_env = match method {
            Method::SudoAskpass => askpass_env(&env),
            _ => Vec::new(),
        };
        let vars = env.build(ChildContext::Job, &extra_env);
        let path = ned_platform::env::var(&vars, "PATH");
        let program = resolve(env.program(OsStr::new(name)), path);
        if method == Method::Osascript {
            osascript::guard(Path::new(&program))?;
        }
        Ok((program, args, stdout, extra_env))
    })
    .await?;
    let spec = JobSpec {
        program,
        args,
        cwd: PathBuf::from(RUN_DIR),
        context: ChildContext::Job,
        extra_env,
        io: JobIo::Pipes {
            stdin: input.is_some(),
            stdout,
            stderr: Capture::Collect { limit: WORDS_LIMIT },
        },
        input: None,
        label: name.to_owned(),
        session: Session::New,
        owner: Owner::Feature("files"),
        kill: KillPolicy::immediate(),
        cancel: running.clone(),
        query_on_exit: false,
    };
    let cannot = |e: ned_proc::JobError| CmdError::failed(ErrorKind::Io, &format!("Cannot run {name}: {e}"));
    let collector = Collector::new(&spec.io);
    cancel.check()?;
    let handle = core.services().jobs.spawn(spec, collector.sink());
    if let Some(bytes) = input {
        handle.write(bytes).map_err(cannot)?;
    }
    handle.close_stdin();
    let guard = handle.terminate_on_drop();
    handle.started().await.map_err(cannot)?;
    let exit = handle.exited().await;
    guard.disarm();
    running.check()?;
    let finished = collector.finish(exit);
    if finished.exit.status == ExitStatus::Code(0) {
        // A wrapper may have exited while a child still held the output pipe.
        if matches!(stdout, Capture::Collect { .. }) && (handle.was_stopped() || !collector.stdout_ended()) {
            return Err(CmdError::failed(
                ErrorKind::Io,
                &format!("{name} returned incomplete output"),
            ));
        }
        return Ok(Ok((finished.stdout, finished.truncated)));
    }
    Ok(Err(String::from_utf8_lossy(&finished.stderr).into_owned()))
}

/// Resolve as spawn would so the test guard sees which `osascript` would run.
#[expect(clippy::disallowed_methods, reason = "called on the I/O pool")]
fn resolve(program: OsString, path: Option<&OsStr>) -> OsString {
    match ned_platform::proc::find_program(&program, path, Path::new(RUN_DIR)) {
        Ok(found) => found.into_os_string(),
        Err(_) => program,
    }
}

pub(crate) fn mark(cx: &mut Cx<'_>, buffer: BufferId) -> CmdResult {
    let host = Arc::from(ned_platform::host_name());
    let Some(b) = cx.editor().buffers.get_mut(buffer) else {
        return Err(CmdError::user("No such buffer"));
    };
    let path = b
        .file
        .as_ref()
        .map(|file| file.path.clone())
        .ok_or_else(|| CmdError::user("Buffer is not visiting a file"))?;
    b.ext.insert(Privileged { host, path });
    if !b
        .ext
        .get::<super::sync::FileSync>()
        .is_some_and(super::sync::FileSync::is_raw)
    {
        b.flags.remove(BufferFlags::READ_ONLY);
    }
    let mode = cx
        .editor()
        .reg
        .modes
        .id(SUDO_MODE)
        .ok_or_else(|| CmdError::user("The sudo-edit mode is not defined"))?;
    set_minor(cx, buffer, mode, true, HookErrors::Report).map_err(|e| CmdError::user(e.to_string()))
}

struct Read {
    text: Text,
    form: FileForm,
    stat: Option<Stat>,
    real: Option<PathBuf>,
    hash: u128,
}

fn fill(cx: &mut Cx<'_>, buffer: BufferId, path: &Path, read: Read) -> CmdResult {
    let Read {
        text,
        form,
        stat,
        real,
        hash,
    } = read;
    let ed = cx.editor();
    let Some(b) = ed.buffers.get_mut(buffer) else {
        ned_base::defer_drop(text);
        return Err(CmdError::Cancelled);
    };
    b.load(text.clone(), form);
    b.flags.remove(BufferFlags::LOADING | BufferFlags::READ_ONLY);
    if let Some(file) = b.file.as_mut() {
        file.stat.clone_from(&stat);
        if real.is_some() {
            file.set_canonical(real);
        }
    }
    visit::complete_load(ed, buffer, Ok(()));
    context::start(cx, buffer, path);
    let synced = Synced {
        text,
        form,
        stat,
        hash: Some(hash),
    };
    sync::loaded(cx, buffer, synced, false);
    activate::visited(cx, buffer);
    visit::visited(cx, buffer, path);
    Ok(())
}

/// Match by id alone only for single-link files. A cached real name may refer to a
/// symlink that now points elsewhere.
async fn lookup(
    core: &AsyncCx,
    path: &Path,
    stat: Option<&Stat>,
    cancel: &CancelToken,
) -> Result<(Option<BufferId>, Option<PathBuf>), CmdError> {
    let single = stat.filter(|s| s.nlink == 1);
    let mut buffer = visit::showing(core, path, single, cancel).await?;
    let mut real = None;
    if buffer.is_none() {
        real = cancellable(cancel, core.services().vfs.canonicalize(path))
            .await?
            .ok();
        buffer = core.read(|r| {
            let buffers = &r.editor().buffers;
            buffers
                .visiting(path)
                .or_else(|| buffers.visiting(real.as_deref()?))
        })?;
    }
    if let Some(id) = buffer {
        let bound = core
            .read(|r| visit::bound_path(r.editor(), id).map(Path::to_owned))?
            .ok_or(CmdError::Cancelled)?;
        visit::check_binding(core, id, &bound, path, cancel).await?;
    }
    Ok((buffer, real))
}

/// Keep the edits and undo history of an existing visit. An empty buffer left by a refused
/// visit still needs the helper's text.
fn reuse(
    cx: &mut Cx<'_>,
    view: ViewId,
    buffer: Option<BufferId>,
) -> Result<Option<(BufferId, ViewId)>, CmdError> {
    let ed = cx.editor();
    let Some(buffer) = buffer else {
        return Ok(None);
    };
    ed.flush(buffer);
    let (privileged, reusable) = ed.buffers.get(buffer).map_or((false, false), |b| {
        (
            Privileged::of(b).is_some(),
            b.modified() || b.ext.get::<sync::FileSync>().is_some(),
        )
    });
    if !privileged && !reusable {
        return Ok(None);
    }
    let shown = ed.show_buffer(view, buffer);
    if !privileged {
        mark(cx, buffer)?;
    }
    Ok(Some((buffer, shown)))
}

pub(super) async fn read_as_root(
    core: &AsyncCx,
    path: &Path,
    cancel: &CancelToken,
) -> Result<Bytes, CmdError> {
    let _interrupt = core.keep_interruptible(cancel);
    let (out, truncated) = read_through_helper(core, path, cancel).await?;
    check_read_size(path, out.len() as u64, truncated)?;
    Ok(out)
}

/// When the user can read the file, only saves need elevation.
async fn open(
    core: &AsyncCx,
    view: ViewId,
    path: &Path,
    cancel: &CancelToken,
) -> Result<(BufferId, ViewId), CmdError> {
    // A helper that cannot run here would only fail at the first save.
    runnable_method(core)?;
    let vfs = core.services().vfs.clone();
    let stat = vfs.stat(path).await.ok();
    if stat
        .as_ref()
        .is_some_and(|s| s.kind != ned_platform::fs::FileKind::File)
    {
        return Err(CmdError::user(format!(
            "Cannot read {}: not a regular file",
            shown(path)
        )));
    }
    let readable = match vfs.read_head(path, 1).await {
        Ok(_) => true,
        Err(err) if helper::is_refusal(&err) => false,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => return Err(CmdError::user(format!("Cannot read {}: {err}", shown(path)))),
    };
    if readable {
        let (buffer, shown) = visit::find_shown(core, view, path, cancel).await?;
        core.update(|cx| mark(cx, buffer))??;
        return Ok((buffer, shown));
    }
    open_protected(core, view, path, stat, cancel).await
}

async fn open_protected(
    core: &AsyncCx,
    view: ViewId,
    path: &Path,
    stat: Option<Stat>,
    cancel: &CancelToken,
) -> Result<(BufferId, ViewId), CmdError> {
    let (buffer, real) = lookup(core, path, stat.as_ref(), cancel).await?;
    if let Some(shown) = core.update(|cx| reuse(cx, view, buffer))?? {
        return Ok(shown);
    }
    // A file in a directory closed to the user has no size to ask about: the limit still holds.
    if let Some(stat) = &stat {
        check_read_size(path, stat.len, false)?;
    }
    let bytes = read_as_root(core, path, cancel).await?;
    open_read(core, view, path, (stat, real), bytes, cancel).await
}

async fn open_read(
    core: &AsyncCx,
    view: ViewId,
    path: &Path,
    before: (Option<Stat>, Option<PathBuf>),
    bytes: Bytes,
    cancel: &CancelToken,
) -> Result<(BufferId, ViewId), CmdError> {
    let decoded = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            let hash = xxh3_128(&bytes);
            decode(&bytes).map(|(text, meta)| {
                let form = FileForm::read(&text, meta);
                (text, form, hash)
            })
        })
        .await?
        .map_err(|err| CmdError::failed(err.kind(), &format!("{} is {err}", shown(path))))?;
    let stat = cancellable(cancel, core.services().vfs.stat(path)).await?.ok();
    let (existing, real) = lookup(core, path, stat.as_ref(), cancel).await?;
    core.update(|cx| {
        if let Some(shown) = reuse(cx, view, existing)? {
            // The buffer may have been edited or made privileged while the helper ran.
            return Ok(shown);
        }
        // A closed directory can hide both stamps. Never bind old bytes to a new target.
        let (old, old_name) = before;
        if old_name != real || Expect::of(old.as_ref()) != Expect::of(stat.as_ref()) {
            return Err(save::changed_on_disk(path));
        }
        let (buffer, _) = visit::visit(cx, path);
        let shown = cx.editor().show_buffer(view, buffer);
        let (text, form, hash) = decoded;
        let read = Read {
            text,
            form,
            stat,
            real,
            hash,
        };
        fill(cx, buffer, path, read)?;
        mark(cx, buffer)?;
        Ok((buffer, shown))
    })?
}

/// Inside a closed directory, only the helper can distinguish a literal name from a location.
async fn open_named(
    core: &AsyncCx,
    view: ViewId,
    name: &Path,
    cancel: &CancelToken,
) -> Result<((BufferId, ViewId), Option<ned_base::FileLocation>), CmdError> {
    match super::location::resolve(core, name, cancel).await {
        Ok((path, at)) => Ok((open(core, view, path, cancel).await?, at)),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            for (path, at) in super::location::interpretations(name) {
                cancel.check()?;
                let stat = cancellable(cancel, core.services().vfs.stat(path)).await?.ok();
                match open_protected(core, view, path, stat, cancel).await {
                    Ok(shown) => return Ok((shown, at)),
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    Err(err) => return Err(err),
                }
            }
            Err(super::location::missing(name))
        }
        Err(err) => Err(err),
    }
}

/// Attach the hint where the error is shown, after the visit put the previous buffer back.
/// A read for a different window can fail before that window even exists.
pub(crate) fn offer(ed: &mut Editor, path: &Arc<Path>, message: &mut String) {
    if let Some(view) = crate::list::target::selected_window(ed)
        && let Some(window) = ed.views.get_mut(view)
    {
        window.refused_file = Some(Arc::clone(path));
        message.push_str(&format!("; \\[{SUDO_EDIT}] opens it as {}", helper::SUPERUSER));
    }
}

fn sudo_edit(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (current, refused) = core.update(|cx| {
            let ed = cx.editor();
            let refused = ed
                .views
                .get_mut(inv.view)
                .filter(|v| inv.origin.is_interactive() && v.buffer == inv.buffer)
                .and_then(|v| v.refused_file.take());
            let current = ed
                .buffers
                .get(inv.buffer)
                .and_then(|b| b.file.as_ref())
                .map(|f| f.path.clone());
            (current, refused)
        })?;
        let (path, typed) =
            match current.filter(|_| refused.is_none() && !matches!(inv.prefix, Prefix::Universal(_))) {
                Some(path) => (path, false),
                None => {
                    let spec = ArgSpec::VisitFile {
                        prompt: Arc::from("Find file: "),
                        must_exist: false,
                    };
                    let answer = match refused {
                        Some(file) => {
                            crate::prompt::ask_file_with_input(&core, Asker::of(&inv), &spec, &file).await?
                        }
                        None => ask(&core, Asker::of(&inv), &spec, None).await?,
                    };
                    match answer {
                        ArgValue::Path(p) if !p.as_os_str().is_empty() => (p, true),
                        _ => return Err(CmdError::user("No file name given")),
                    }
                }
            };
        if is_remote(&path) {
            return Err(on_another_host(&path));
        }
        let ((buffer, view), location) = if typed {
            open_named(&core, inv.view, &path, &inv.cancel).await?
        } else {
            (open(&core, inv.view, &path, &inv.cancel).await?, None)
        };
        if let Some(location) = location {
            visit::wait_loaded(&core, buffer, &inv.cancel).await?;
            core.update(|cx| crate::files::location::apply(location, cx.editor(), view, buffer))?;
        }
        if !typed && inv.origin.is_interactive() {
            core.update(|cx| {
                let ed = cx.editor();
                if ed.focused_view(inv.frame) == Some(view)
                    && ed.views.get(view).is_some_and(|v| v.buffer == buffer)
                    && is_privileged(ed, buffer)
                {
                    ed.message("Saving this file will use administrator privileges");
                }
            })?;
        }
        Ok(())
    })
}

fn on_another_host(path: &Path) -> CmdError {
    CmdError::user(format!(
        "{} is on another host: root here cannot write it",
        shown(path)
    ))
}

/// A privileged save can succeed even when the user cannot read the file's metadata.
pub(crate) struct Written {
    pub(crate) stat: Option<Stat>,
    /// The xxh3-128 of the bytes written.
    pub(crate) hash: u128,
    pub(crate) referent: Option<PathBuf>,
}

impl From<SavedFile> for Written {
    fn from(saved: SavedFile) -> Self {
        Self {
            stat: Some(saved.stat),
            hash: saved.hash,
            referent: saved.referent,
        }
    }
}

/// Quit can stop preparation. Once the helper starts, cancelling authorization is the
/// last chance to stop before writing.
/// The helper writes in place to preserve ownership, permissions and links.
pub(super) async fn write_as_root(
    core: &AsyncCx,
    path: &Path,
    buffer: BufferId,
    bytes: Bytes,
    request: &SaveRequest,
    cancel: &CancelToken,
) -> Result<Written, WriteError> {
    if is_remote(path) {
        return Err(on_another_host(path).into());
    }
    let preparing = core.keep_interruptible(cancel);
    // A password prompt can outlive any check here. Send the helper the exact old bytes too.
    // Where only root may read the file, reconstruct them from the sync and verify their fingerprint.
    let expect = request.expect;
    let prior = if request.expected_hash.is_some() {
        match crate::command::cancellable(
            cancel,
            core.services().vfs.read_max(path, visit::MAX_TEXT_BYTES - 1),
        )
        .await?
        {
            Ok(bytes) => Some(Ok(bytes)),
            Err(err) if helper::is_refusal(&err) => {
                let base = core
                    .read(|r| {
                        let sync = sync::state(r.editor(), buffer).filter(|s| s.follows(path))?;
                        Some(match sync.conflict() {
                            Some(c) => (c.theirs.clone(), c.form.written_meta()),
                            None => (sync.base().clone(), sync.disk.written_meta()),
                        })
                    })
                    .map_err(CmdError::from)?
                    .ok_or(WriteError::NotExpected)?;
                Some(Err(base))
            }
            Err(_) => return Err(WriteError::NotExpected),
        }
    } else {
        None
    };
    let guard = request.clone();
    let (bytes, prior_len, hash) = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            let old = match prior {
                Some(Ok(old)) => Some(old),
                Some(Err((text, meta))) => Some(encode(&text, &meta).ok()?),
                None => None,
            };
            guard.helper_input(bytes, old)
        })
        .await
        .map_err(CmdError::from)?
        .ok_or(WriteError::NotExpected)?;
    let copies = core.read(|r| save::copies(r.editor())).map_err(CmdError::from)?;
    if let Some(copies) = copies.clone() {
        // Made as the user, whose directory it is. The helper says what is wrong with it.
        let _ = core
            .services()
            .cpu
            .run(Prio::Io, cancel.clone(), move |_| {
                ops::create_dir_all_mode(&copies, 0o700)
            })
            .await
            .map_err(CmdError::from)?;
    }
    let begun = SystemTime::now();
    let save = RootSave {
        expect,
        prior_len,
        copies: copies.clone(),
    };
    let result = save_through_helper(core, path, bytes, save, cancel)
        .await
        .and_then(|written| {
            // All three helpers report the revision they wrote, even for a file we cannot stat.
            written.ok_or_else(|| CmdError::user("The helper did not confirm the save as root").into())
        });
    drop(preparing);
    let written = match result {
        Err(err @ WriteError::Failed(CmdError::Cancelled)) => return Err(err),
        Err(WriteError::Failed(err)) => {
            return Err(naming_copy(core, err, copies, path, expect, begun).await.into());
        }
        result => result?,
    };
    let vfs = &core.services().vfs;
    // Only the file as the helper left it: another writer can have changed or replaced it by now.
    let stat = vfs.stat(path).await.ok().filter(|stat| written.is(stat));
    let referent = match &stat {
        Some(_) => vfs.canonicalize(path).await.ok(),
        None => None,
    };
    Ok(Written { stat, hash, referent })
}

/// A helper killed during a write cannot report where it left the old copy.
async fn naming_copy(
    core: &AsyncCx,
    err: CmdError,
    copies: Option<PathBuf>,
    path: &Path,
    expect: Expect,
    begun: SystemTime,
) -> CmdError {
    let id = match expect {
        Expect::Present(revision) => revision.id,
        Expect::Absent | Expect::Any => None,
    };
    let path = path.to_owned();
    let left = blocking(core, move || save_copies::left_since(&copies?, &path, id, begun));
    let Ok(Some(copy)) = left.await else {
        return err;
    };
    let said = err.to_string();
    let name = copy.file_name().unwrap_or_default().to_string_lossy();
    if said.contains(&*name) {
        return err;
    }
    CmdError::failed(
        err.kind(),
        &format!("{said}; the old text is at {}", shown(&copy)),
    )
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        SUDO_EDIT,
        "Open the current file as root (\\[prefix.universal]: a file read), through files.root_helper: sudo -A and ned's masked password prompt, macOS's administrator dialog, or Windows' consent prompt (as the administrator).\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.",
        Handler::Async(sudo_edit),
    ))?;
    install_options(reg)?;
    let owner = reg.unit();
    reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(SUDO_MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: None,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from(
            "A buffer opened as root (`file.sudo_edit`): its saves run as root (`files.root_helper`).",
        ),
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_privileged_read_through_another_name_keeps_edits() {
        visit::tests::with_file("privileged-alias", async |t, b, path, cancel| {
            let alias = path.with_file_name("alias.txt");
            if !ned_platform::test_tools::symlink_or_skip(path, &alias) {
                return;
            }
            let view = t.read(|ed| ed.focused_view(ed.focused_frame().unwrap()).unwrap());
            assert_eq!(lookup(&t.core, &alias, None, cancel).await.unwrap().0, Some(b));
            t.update(|cx| cx.edit(b).unwrap().insert(0, "mine ").unwrap());
            let stat = t.core.services().vfs.stat(&alias).await.unwrap();
            let bytes = Bytes::from_static(b"saved\n");
            let (shown, _) = open_read(&t.core, view, &alias, (Some(stat), None), bytes, cancel)
                .await
                .unwrap();
            assert_eq!(shown, b);
            t.read(|ed| {
                let buffer = ed.buffers.get(b).unwrap();
                assert!(Privileged::of(buffer).is_some());
                assert_eq!(buffer.text(), &Text::from("mine saved\n"));
            });
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "change a file and a link in the test's private directory"
    )]
    fn a_privileged_read_cannot_load_bytes_from_an_old_target() {
        visit::tests::with_file("privileged-relink", async |t, _, path, cancel| {
            let alias = path.with_file_name("link");
            let other = path.with_file_name("other");
            let view = t.read(|ed| ed.focused_view(ed.focused_frame().unwrap()).unwrap());
            let vfs = &t.core.services().vfs;
            let bytes = Bytes::from_static(b"saved\n");
            std::fs::write(&other, &bytes).unwrap();
            let before = (vfs.stat(&other).await.ok(), vfs.canonicalize(&other).await.ok());
            std::fs::write(&other, "a later revision\n").unwrap();
            let err = open_read(&t.core, view, &other, before, bytes.clone(), cancel)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), save::changed_on_disk(&other).to_string());
            assert!(t.read(|ed| ed.buffers.visiting(&other).is_none()));

            if !ned_platform::test_tools::symlink_or_skip(path, &alias) {
                return;
            }
            let before = (vfs.stat(&alias).await.ok(), vfs.canonicalize(&alias).await.ok());
            std::fs::write(&other, "other\n").unwrap();
            std::fs::remove_file(&alias).unwrap();
            assert!(ned_platform::test_tools::symlink_or_skip(&other, &alias));
            let err = open_read(&t.core, view, &alias, before, bytes, cancel)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), save::changed_on_disk(&alias).to_string());
            t.read(|ed| {
                assert!(ed.buffers.visiting(&alias).is_none());
                assert!(ed.buffers.visiting(&other).is_none());
            });
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "checks a private staged file on the test thread"
    )]
    fn dropping_a_staged_file_queues_cleanup_on_io() {
        visit::tests::with_file("privileged-cleanup", async |t, _, _, cancel| {
            let (owner, path) = Staging::new(&t.core, None, cancel).await.unwrap();
            let held = t.hold(Prio::Io);
            drop(owner);
            assert!(path.is_file(), "cleanup waited for the worker");
            drop(held);
            t.core
                .services()
                .cpu
                .run(Prio::Io, CancelToken::never(), |_| ())
                .await
                .unwrap();
            assert!(!path.parent().unwrap().exists(), "the folder was removed");
        });
    }

    #[test]
    fn an_interrupt_ends_a_save_as_root_until_the_helper_starts() {
        if !ned_platform::test_tools::unix_only("the helper is sudo, looked for on PATH") {
            return;
        }
        visit::tests::with_file("privileged-interrupted", async |t, _, path, cancel| {
            t.update(|cx| {
                let option = cx.editor().reg.options.id(ROOT_HELPER.name).unwrap();
                let request = crate::option::SetRequest {
                    option,
                    scope: crate::option::OptScope::Global,
                    value: Some(crate::value::Value::from("sudo")),
                    source: crate::option::Source::Session,
                };
                crate::option::store::set_now(cx, request).unwrap();
            });
            let _held = t.hold(Prio::Io);
            let save = RootSave {
                prior_len: None,
                expect: Expect::Any,
                copies: None,
            };
            let bytes = Bytes::from_static(b"new\n");
            let mut write = std::pin::pin!(save_through_helper(&t.core, path, bytes, save, cancel));
            assert!(futures_util::poll!(write.as_mut()).is_pending());
            cancel.cancel();
            assert!(
                matches!(
                    futures_util::poll!(write.as_mut()),
                    std::task::Poll::Ready(Err(WriteError::Failed(CmdError::Cancelled)))
                ),
                "the save still waits"
            );
        });
    }

    #[test]
    fn a_read_the_limit_cut_short_is_refused() {
        let path = Path::new("/etc/big");
        let last = visit::MAX_TEXT_BYTES - 1;
        assert!(check_read_size(path, 300 << 20, false).is_ok());
        let err = check_read_size(path, last, true).expect_err("a part of a file is never a buffer");
        assert_eq!(err.kind(), ErrorKind::TooLarge);
        assert!(
            check_read_size(path, 10, true).is_ok(),
            "sudo's own words past their limit cut nothing of the file"
        );
        assert!(check_read_size(path, last, false).is_ok());
        assert!(check_read_size(path, visit::MAX_TEXT_BYTES, false).is_err());
    }
}
