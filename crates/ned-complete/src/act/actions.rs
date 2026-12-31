// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Actions for the target of `act.at_point`.

use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::PromptId;
use ned_core::command::dispatch::run_nested;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation, StaticPlace,
    cancellable, look_up,
};
use ned_core::files::visit;
use ned_core::keymap::{KeySeq, places};
use ned_core::kill::{KillEntry, kill_new};
use ned_core::link::{self, Destination, Writer};
use ned_core::list::index::{FileRef, Target};
use ned_core::prompt::{self, Asker, launch};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::restore;
use ned_core::{AsyncCx, Cx, Editor};
use ned_platform::fs::{EntryId, FileKind, REPLACED, ssh, transfer};
use ned_platform::remote::wsl;
use ned_text::{Assoc, SelectionSet};

use super::things::{Kind, Thing, entry_id, into_file, things_of};
use crate::session;

pub(crate) const CYCLE: &str = "act.cycle";

pub(crate) const MULTIPLE: &str = "several targets";

pub(crate) const HELP: &str = "act.help";

const SHELL_HISTORY: &str = "shell-command";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Copy,
    Insert,
    OpenExternally,
    DiredJump,
    Jump,
    Extract,
    ShellCommand,
    AsyncShellCommand,
    FindHere,
    SearchHere,
    InsertRelativePath,
    CopyRelativePath,
    RenameFile,
    CopyFile,
    DeleteFile,
    KillBuffer,
    DescribeBuffer,
    RenameBuffer,
    BufferVisibility,
    Run,
    NextSymbol,
    PreviousSymbol,
}

const ACTIONS: [(&str, &str, Action); 22] = [
    (
        "act.copy",
        "copy the thing it acts on to the kill ring.",
        Action::Copy,
    ),
    (
        "act.insert",
        "insert the thing it acts on at point.",
        Action::Insert,
    ),
    (
        "act.open_externally",
        "open the file or URL it acts on in the system's application for \
         it.",
        Action::OpenExternally,
    ),
    (
        "act.dir_jump",
        "list the directory of the file it acts on in a directory listing, point on the \
         file.",
        Action::DiredJump,
    ),
    (
        "act.jump",
        "go to the place, buffer or directory it acts on, or open the URL: a `file:` address in ned, another \
         in the system's application for it.",
        Action::Jump,
    ),
    (
        "act.extract",
        "extract the archive it acts on where it is, with the directory listing's guess \
         for its kind.",
        Action::Extract,
    ),
    (
        "act.shell_command",
        "run a shell command on the file it acts on, in its directory.",
        Action::ShellCommand,
    ),
    (
        "act.async_shell_command",
        "run a shell command on the file it acts on in the async shell's \
         terminal, in its directory.",
        Action::AsyncShellCommand,
    ),
    (
        "act.find_here",
        "find a file in the directory it acts on, with fd.",
        Action::FindHere,
    ),
    (
        "act.search_here",
        "search the directory it acts on, with rg.",
        Action::SearchHere,
    ),
    (
        "act.insert_relative_path",
        "insert the path of the file it acts on, relative to the buffer's \
         directory.",
        Action::InsertRelativePath,
    ),
    (
        "act.copy_relative_path",
        "copy the path of the file it acts on, relative to the buffer's \
         directory.\nAn active region in that file adds its lines as `PATH:N` or `PATH:N-M`.",
        Action::CopyRelativePath,
    ),
    (
        "act.rename_file",
        "rename the file it acts on; the buffers visiting it \
         follow it.",
        Action::RenameFile,
    ),
    (
        "act.copy_file",
        "copy the file it acts on to another name.",
        Action::CopyFile,
    ),
    (
        "act.delete_file",
        "delete the file it acts on, asking first.",
        Action::DeleteFile,
    ),
    (
        "act.kill_buffer",
        "kill the buffer it acts on, asking first.",
        Action::KillBuffer,
    ),
    (
        "act.describe_buffer",
        "describe the buffer it acts on: its title, role, kind and \
         visibility.",
        Action::DescribeBuffer,
    ),
    (
        "act.rename_buffer",
        "rename the buffer it acts on, keeping its properties.",
        Action::RenameBuffer,
    ),
    (
        "act.buffer_visibility",
        "make the buffer listed or hidden, or restore its default visibility.",
        Action::BufferVisibility,
    ),
    ("act.run", "run the command it acts on.", Action::Run),
    (
        "act.next_symbol",
        "go to the next occurrence of the identifier it acts on.",
        Action::NextSymbol,
    ),
    (
        "act.previous_symbol",
        "go to the previous occurrence of the identifier it acts on.",
        Action::PreviousSymbol,
    ),
];

/// The command palette and the action must agree on which targets qualify.
struct TargetRequirement {
    state: &'static str,
    accepts: fn(&Thing) -> bool,
}

fn regular_file(thing: &Thing) -> bool {
    thing.kind == Kind::File && thing.path.is_some()
}

impl Action {
    fn target(self) -> TargetRequirement {
        fn file(t: &Thing) -> bool {
            t.path.is_some() && matches!(t.kind, Kind::File | Kind::Directory | Kind::Buffer)
        }
        let (state, accepts): (_, fn(&Thing) -> bool) = match self {
            Self::Copy => ("a target", |_| true),
            Self::Insert => ("a candidate target", |t| t.candidate_origin.is_some()),
            Self::InsertRelativePath => ("a file candidate target", |t| {
                file(t) && t.candidate_origin.is_some()
            }),
            Self::OpenExternally => ("a file or URL target", |t| file(t) || t.kind == Kind::Url),
            Self::DiredJump | Self::CopyRelativePath => ("a target with a file path", file),
            Self::Jump => ("a jump target", |t| {
                t.kind == Kind::Url
                    || t.target.as_ref().is_some_and(crate::pickers::visit::visitable)
                    || t.path.is_some()
            }),
            Self::Extract => ("an archive target", |t| {
                t.kind == Kind::File
                    && t.path
                        .as_deref()
                        .and_then(Path::file_name)
                        .is_some_and(|name| extract_command(&name.to_string_lossy()).is_some())
            }),
            Self::CopyFile | Self::DeleteFile => ("a regular file target", regular_file),
            Self::ShellCommand | Self::AsyncShellCommand | Self::RenameFile => {
                ("a file or directory target", |t| {
                    file(t) && t.kind != Kind::Buffer
                })
            }
            Self::FindHere | Self::SearchHere => ("a directory target", |t| t.kind == Kind::Directory),
            Self::KillBuffer | Self::DescribeBuffer | Self::RenameBuffer | Self::BufferVisibility => {
                ("a buffer target", |t| matches!(t.target, Some(Target::Buffer(_))))
            }
            Self::Run => ("a command target", |t| t.kind == Kind::Command),
            Self::NextSymbol | Self::PreviousSymbol => {
                ("an identifier target", |t| t.kind == Kind::Identifier)
            }
        };
        TargetRequirement { state, accepts }
    }

    fn inserts(self) -> bool {
        matches!(self, Self::Insert | Self::InsertRelativePath)
    }

    fn takes(self, thing: &Thing) -> bool {
        (self.target().accepts)(thing)
    }
}

pub(crate) fn target_states(things: &[Thing]) -> Vec<&'static str> {
    let mut states = Vec::new();
    for (_, _, action) in ACTIONS {
        let target = action.target();
        if !states.contains(&target.state) && things.iter().any(target.accepts) {
            states.push(target.state);
        }
    }
    states
}

pub fn is_target_state(state: &str) -> bool {
    state == MULTIPLE
        || ACTIONS
            .iter()
            .any(|(_, _, action)| action.target().state == state)
}

/// `compare.files` reads its own arguments, so its definition has no file prompt to check.
pub(crate) fn takes_argument(command: &str, thing: &Thing) -> bool {
    match command {
        "compare.files" => regular_file(thing),
        _ => true,
    }
}

pub(crate) fn acts_on(command: &str, thing: &Thing) -> bool {
    ACTIONS.iter().find(|(name, ..)| *name == command).map_or_else(
        || takes_argument(command, thing),
        |(.., action)| action.takes(thing),
    )
}

tokio::task_local! {
    /// Only the selected action can take this target. Other prompts may run actions of their own.
    static TARGET: Cell<Option<Thing>>;
}

/// Only Act's own handlers take a whole thing. Other commands get their declared arguments.
pub(crate) async fn acting(name: &str, thing: Thing, run: impl Future<Output = CmdResult>) -> CmdResult {
    if ACTIONS.iter().any(|(command, ..)| *command == name) {
        TARGET.scope(Cell::new(Some(thing)), run).await
    } else {
        run.await
    }
}

/// Insert a picker's candidate in the window behind it.
async fn thing_for(core: &AsyncCx, inv: Invocation, action: Action) -> Result<(Thing, Invocation), CmdError> {
    if let Ok(Some(thing)) = TARGET.try_with(Cell::take) {
        return Ok((thing, inv));
    }
    let thing = things_of(core, &inv)
        .await?
        .into_iter()
        .find(|thing| action.takes(thing))
        .ok_or_else(|| CmdError::user("Nothing here to act on that way"))?;
    let at = if action.inserts() {
        core.update(|cx| match behind(cx, &inv) {
            Some((_, behind)) => launch::placed(cx, &behind, inv.command),
            None => Ok(inv),
        })??
    } else {
        inv
    };
    Ok((thing, at))
}

/// Return the current prompt's ID and the invocation in its originating window.
fn behind(cx: &mut Cx<'_>, inv: &Invocation) -> Option<(PromptId, Invocation)> {
    let ed = cx.editor();
    let id = session::prompt_of(ed, inv)?;
    let view = ed.prompts.get(id)?.origin;
    let buffer = ed.views.get(view)?.buffer;
    let behind = Invocation {
        view,
        buffer,
        prompt: launch::asked_from(cx, id),
        ..inv.clone()
    };
    Some((id, behind))
}

/// Leave the picker without a quit message that would cover the action's result.
pub(crate) fn leave_prompt(cx: &mut Cx<'_>, inv: &Invocation) -> Invocation {
    let Some((id, behind)) = behind(cx, inv) else {
        return inv.clone();
    };
    prompt::buffer::dismiss(cx, id);
    behind
}

/// Run compressors directly with `-dk` because Windows cannot launch wrappers such as `gunzip`.
fn extract_command(name: &str) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    const GUESSES: [(&str, &str); 12] = [
        (".tar.gz", "tar xkzf"),
        (".tgz", "tar xkzf"),
        (".tar.bz2", "tar xkjf"),
        (".tar.xz", "tar xkJf"),
        (".tar.zst", "tar --zstd -xkf"),
        (".tar", "tar xkf"),
        (".zip", "unzip"),
        (".7z", "7z x"),
        (".rar", "unrar x"),
        (".gz", "gzip -dk"),
        (".bz2", "bzip2 -dk"),
        (".xz", "xz -dk"),
    ];
    GUESSES
        .iter()
        .find(|(suffix, _)| name.ends_with(suffix))
        .map(|(_, command)| *command)
}

fn relative(path: &Path, dir: &Path) -> PathBuf {
    let ours: Vec<Component<'_>> = path.components().collect();
    let theirs: Vec<Component<'_>> = dir.components().collect();
    let common = ours.iter().zip(&theirs).take_while(|(a, b)| a == b).count();
    let mut out: PathBuf = theirs[common..].iter().map(|_| Component::ParentDir).collect();
    out.extend(&ours[common..]);
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn dir_of(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

/// The job translates its working directory, but a command can change directories
/// before it uses the operand. Give it the absolute name on that host.
async fn job_target(
    core: &AsyncCx,
    inv: &Invocation,
    path: &Path,
    directory: bool,
) -> Result<(PathBuf, PathBuf), CmdError> {
    let dir = if directory {
        path.to_owned()
    } else {
        ssh::parent(path).unwrap_or_else(|| path.to_owned())
    };
    if !ssh::is_remote(path) {
        return Ok((dir, path.to_owned()));
    }
    let remote = ssh::RemoteName::operand(path).map_err(|err| CmdError::user(err.to_string()))?;
    let arg = if remote.path().as_os_str().is_empty() || ned_platform::path::is_posix_absolute(remote.path())
    {
        remote.host_path(Path::new("/"))
    } else {
        let hosts = ned_platform::remote::hosts()
            .ok_or_else(|| CmdError::user("The remote home directory is unknown"))?;
        let conn = hosts.connection(&remote);
        let activity =
            ned_core::redisplay::modeline::RunningActivity::begin(core, "act", "Checking target".into())?;
        let probe = activity
            .wait(inv, conn.open())
            .await?
            .map_err(|err| CmdError::user(err.to_string()))?;
        remote.host_path(&probe.home)
    };
    Ok((dir, arg))
}

/// Both shell commands take a UTF-8 command line. A replacement character can name another file.
fn shell_path(path: &Path) -> Result<&str, CmdError> {
    path.to_str()
        .ok_or_else(|| CmdError::user("The file's name is not UTF-8"))
}

async fn open_externally(core: &AsyncCx, what: &OsStr, dir: PathBuf) -> CmdResult {
    let opener = [OsString::from(ned_platform::url_opener())];
    let shown = ned_platform::path::shown(Path::new(what)).into_owned();
    core.update(|cx| cx.editor().message(format!("Opening ‘{shown}’ externally...")))?;
    ned_core::jobs_ui::open_detached(core, &opener, what, dir, "act").await
}

/// Let `link` ask before following an application scheme or visiting a file on another host.
async fn follow_url(core: &AsyncCx, inv: &Invocation, url: &str) -> CmdResult {
    let dir = core.read(|r| inv.directory(r.editor()))?;
    let dir = dir.unwrap_or_default();
    let writer = Writer::learn(core, &dir).await;
    if let Destination::File(path) = writer.destination(url) {
        let path = visit::resolve_path(&dir, &path);
        link::check_host(core, &path, &[&dir]).await?;
        return crate::pickers::visit::find_file(core, inv, &path).await;
    }
    let opener = [OsString::from(ned_platform::url_opener())];
    link::open_address(core, &writer, &opener, url, dir, "act").await?;
    core.update(|cx| {
        cx.editor()
            .message_literal(format!("Opening ‘{url}’ externally..."))
    })?;
    Ok(())
}

async fn run_named_program(
    core: &AsyncCx,
    inv: &Invocation,
    dir: &Path,
    name: &str,
    args: Vec<OsString>,
) -> CmdResult {
    let program = core.services().jobs.program(OsStr::new(name));
    let label = std::iter::once(name.into())
        .chain(args.iter().map(|a| a.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ");
    let finished = run_program(core, inv, dir, (program, args), name, &label).await?;
    core.update(|cx| cx.editor().message(program_status(&label, &finished)))?;
    Ok(())
}

async fn run_program(
    core: &AsyncCx,
    inv: &Invocation,
    dir: &Path,
    (program, args): (OsString, Vec<OsString>),
    command: &str,
    label: &str,
) -> Result<ned_proc::Finished, CmdError> {
    use ned_proc::{Capture, ChildContext, JobIo, JobSpec, KillPolicy, Owner, Session};
    const OUTPUT_LIMIT: usize = 64 << 10;
    let spec = JobSpec {
        program,
        args,
        cwd: dir.to_path_buf(),
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: OUTPUT_LIMIT },
            stderr: Capture::Collect { limit: OUTPUT_LIMIT },
        },
        input: None,
        label: label.to_owned(),
        session: Session::Group,
        owner: Owner::Feature("act"),
        kill: KillPolicy::terminal(),
        cancel: inv.cancel.clone(),
        query_on_exit: false,
    };
    let activity = ned_core::redisplay::modeline::RunningActivity::begin(core, "act", command.to_owned())?;
    activity
        .wait(inv, core.services().jobs.run(spec))
        .await?
        .map_err(|err| match err {
            ned_proc::JobError::Cancelled => CmdError::Cancelled,
            other => CmdError::user(format!("{label}: {other}")),
        })
}

fn program_status(label: &str, finished: &ned_proc::Finished) -> String {
    match finished.exit.status {
        ned_proc::ExitStatus::Code(0) => format!("{label}: done"),
        ned_proc::ExitStatus::Code(code) => {
            let said = String::from_utf8_lossy(if finished.stderr.is_empty() {
                &finished.stdout
            } else {
                &finished.stderr
            });
            let reason = said.lines().next().unwrap_or_default();
            format!("{label}: exited with {code}: {reason}")
        }
        ned_proc::ExitStatus::Signal(signal) => format!("{label}: killed by signal {signal}"),
        ned_proc::ExitStatus::NotStarted => format!("{label}: could not start"),
    }
}

fn shell_output(label: &str, finished: &ned_proc::Finished) -> String {
    if finished.exit.status == ned_proc::ExitStatus::Code(0) {
        let stdout = String::from_utf8_lossy(&finished.stdout);
        let stderr = String::from_utf8_lossy(&finished.stderr);
        let lines: Vec<_> = [&*stdout, &*stderr]
            .into_iter()
            .map(|s| s.trim_end_matches(['\r', '\n']))
            .filter(|s| !s.is_empty())
            .collect();
        if !lines.is_empty() {
            return lines.join("\n");
        }
    }
    program_status(label, finished)
}

async fn confirm(core: &AsyncCx, asker: Asker, question: String) -> CmdResult {
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(question),
    };
    match prompt::ask(core, asker, &spec, None).await? {
        ArgValue::Bool(true) => Ok(()),
        _ => Err(CmdError::user("Canceled")),
    }
}

/// Ask about the entry itself, including when it is a link. A stale file row must never
/// let `remove_entry` delete a directory and its contents.
async fn delete_file(core: &AsyncCx, inv: &Invocation, path: &Path, selected: &EntryId) -> CmdResult {
    let vfs = &*core.services().vfs;
    let name = visit::abbreviate(path);
    let trash = core.read(|r| session::option::<bool>(r.editor(), "dir.delete_by_moving_to_trash"))?;
    let trash = trash.unwrap_or(false);
    let verb = if trash { "Trash" } else { "Delete" };
    let failed = |err: std::io::Error| CmdError::user(format!("{verb} {name}: {err}"));
    if trash && !ned_platform::fs::ssh::is_remote(path) {
        ned_platform::trash::check_supported().map_err(failed)?;
    }
    let check = async {
        let entry = entry_id(vfs, path).await.map_err(failed)?;
        if entry.kind() == FileKind::Dir {
            return Err(CmdError::user("Not a file"));
        }
        if &entry != selected {
            return Err(CmdError::user(REPLACED));
        }
        Ok(entry)
    };
    let (entry, asker) = look_up(core, inv, check).await?;
    confirm(core, asker, format!("{verb} {name}?")).await?;
    inv.cancel.check()?;
    if trash {
        vfs.trash_entry(path, &entry).await
    } else {
        vfs.remove_entry(path, &entry, inv.cancel.clone()).await
    }
    .map_err(failed)
}

fn file_verb(action: Action) -> &'static str {
    if action == Action::RenameFile {
        "Rename"
    } else {
        "Copy"
    }
}

/// If the user names a directory, check for overwrites at the file's final path inside it.
async fn read_destination(
    core: &AsyncCx,
    inv: &Invocation,
    path: &Path,
    action: Action,
) -> Result<(transfer::Destination, visit::moves::MoveVisits), CmdError> {
    let verb = file_verb(action);
    let spec = ArgSpec::File {
        prompt: Arc::from(format!("{verb} {} to file: ", visit::abbreviate(path))),
        must_exist: false,
        dir_only: false,
    };
    let read = match prompt::ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Path(read) => read,
        ArgValue::Text(read) if !read.is_empty() => PathBuf::from(&*read),
        _ => return Err(CmdError::user("No file name")),
    };
    let dir = core.read(|r| inv.directory(r.editor()))?;
    let to = visit::resolve_path(&dir.unwrap_or_default(), &read);
    let vfs = &*core.services().vfs;
    let inspect = |to| transfer::Destination::inspect(vfs, to);
    let failed = |err: std::io::Error| CmdError::user(err.to_string());
    let mut destination = inspect(to).await.map_err(failed)?;
    let directory = match destination.kind() {
        Some(FileKind::Dir) => true,
        Some(FileKind::Symlink) => destination_stat(vfs.stat(destination.path()).await)?
            .is_some_and(|stat| stat.kind == FileKind::Dir),
        _ => false,
    };
    if directory && let Some(name) = path.file_name() {
        destination = inspect(destination.path().join(name)).await.map_err(failed)?;
    }
    let mut visits = if action == Action::RenameFile {
        cancellable(&inv.cancel, visit::moves::MoveVisits::new(core, [path])).await?
    } else {
        visit::moves::MoveVisits::default()
    };
    if destination.kind().is_some() {
        if action == Action::RenameFile {
            visits.check(core, path, destination.path(), &inv.cancel).await?;
        }
        let question = format!(
            "File {} already exists; {} to it anyway?",
            visit::abbreviate(destination.path()),
            verb.to_lowercase()
        );
        confirm(core, Asker::of(inv), question).await?;
    }
    Ok((destination, visits))
}

fn destination_stat(
    result: std::io::Result<ned_platform::fs::Stat>,
) -> Result<Option<ned_platform::fs::Stat>, CmdError> {
    ned_platform::fs::if_present(result).map_err(|err| CmdError::user(err.to_string()))
}

fn point_at_entry(ed: &mut Editor, view: ned_base::ViewId, buffer: ned_base::BufferId, path: &Path) {
    ed.flush(buffer);
    let Some(b) = ed.buffers.get(buffer) else {
        return;
    };
    let at = b.items.iter().find_map(|(_, range, item)| {
        let listed = match item.target.as_ref()? {
            Target::Dir(dir) => dir.clone(),
            Target::Location {
                file: FileRef::Path(file),
                ..
            } => visit::resolve_path(&b.dir, file),
            _ => return None,
        };
        let name = item.mouse.as_ref().map_or(0, |name| name.start);
        (listed == path).then_some(range.start + name)
    });
    if let (Some(at), Some(v)) = (at, ed.views.get_mut(view)) {
        v.sels = SelectionSet::new(at);
        ned_core::view::view::recenter(ed, view);
    }
}

fn insert_at_point(core: &AsyncCx, inv: &Invocation, thing: &Thing, text: &str) -> CmdResult {
    core.update(|cx| {
        let ed = cx.editor();
        let buffer = ned_core::view::flushed_buffer_of(ed, inv.view)?;
        let same_origin = thing
            .candidate_origin
            .is_some_and(|(view, id)| view == inv.view && restore::live(ed, id) == Some(buffer));
        // A nested picker can insert into its parent prompt instead of the window.
        if !ned_core::view::ops::is_shown(ed, inv.view)
            || buffer != inv.buffer
            || (prompt::buffer::of_view(ed, inv.view).is_none() && !same_origin)
        {
            return Err(CmdError::Cancelled);
        }
        let at = ed.views[inv.view].sels.primary().head;
        cx.edit(buffer)
            .and_then(|mut tx| tx.insert(at, text))
            .map_err(|err| CmdError::user(err.to_string()))?;
        let ed = cx.editor();
        ed.flush(buffer);
        let sels = &mut ed.views[inv.view].sels;
        let mut point = *sels.primary();
        point.head = at + text.len();
        point.goal = None;
        sels.set(sels.primary_index(), point);
        Ok(())
    })?
}

fn to_symbol(cx: &mut Cx<'_>, inv: &Invocation, thing: &Thing, back: bool) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let b = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    let text = b.text();
    let text = text.slice(0..text.len()).to_cow().into_owned();
    let point = ed
        .views
        .get(inv.view)
        .filter(|v| v.buffer == inv.buffer)
        .ok_or(CmdError::Cancelled)?
        .sels
        .primary()
        .head;
    let symbol = &*thing.text;
    let symbolic = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let whole = |at: &usize| {
        !symbolic(text[..*at].chars().next_back()) && !symbolic(text[*at + symbol.len()..].chars().next())
    };
    let (start, end) = match &thing.bounds {
        Some((buffer, version, range)) if *buffer == inv.buffer => {
            let changed = || CmdError::user("The symbol changed");
            let changes = b.changes();
            // A freshly loaded buffer has no log yet. Keep insertions at either edge outside the symbol.
            let (start, end) = if changes.oldest().is_none() {
                (range.start, range.end)
            } else {
                let start = changes
                    .map(*version, range.start, Assoc::After)
                    .ok_or_else(changed)?;
                let end = changes
                    .map(*version, range.end, Assoc::Before)
                    .ok_or_else(changed)?;
                (start, end)
            };
            if text.get(start..end) != Some(symbol) || !whole(&start) {
                return Err(changed());
            }
            (start, end)
        }
        _ => (point, point),
    };
    let found = if back {
        text[..start].rmatch_indices(symbol).map(|(i, _)| i).find(whole)
    } else {
        text[end..]
            .match_indices(symbol)
            .map(|(i, _)| end + i)
            .find(whole)
            .map(|i| i + symbol.len())
    };
    let at = found.ok_or_else(|| CmdError::user(format!("Symbol ‘{symbol}’ not found")))?;
    if let Some(v) = ed.views.get_mut(inv.view) {
        v.sels = SelectionSet::new(at);
    }
    Ok(())
}

async fn perform(core: &AsyncCx, inv: &Invocation, action: Action, thing: Thing) -> CmdResult {
    let path = thing.path.clone().filter(|_| action.takes(&thing));
    let file = || path.clone().ok_or_else(|| CmdError::user("Not a file"));
    match action {
        Action::Copy => {
            core.update(|cx| kill_new(cx, KillEntry::text(thing.value())))?;
            Ok(())
        }
        Action::Insert => insert_at_point(core, inv, &thing, &thing.value()),
        Action::OpenExternally => match path {
            Some(path) if ssh::is_remote(&path) => {
                Err(CmdError::user("Cannot open a remote path in a local application"))
            }
            Some(path) => {
                let native = ned_platform::path::native(&path);
                open_externally(core, native.as_os_str(), dir_of(&path)).await
            }
            None if thing.kind == Kind::Url => {
                let dir = core.read(|r| inv.directory(r.editor()))?;
                open_externally(core, OsStr::new(&*thing.text), dir.unwrap_or_default()).await
            }
            None => Err(CmdError::user("Neither a file nor a URL")),
        },
        Action::DiredJump => {
            let path = file()?;
            let dir_buffer = visit::find(core, inv.view, &dir_of(&path), &inv.cancel).await?;
            core.update(|cx| point_at_entry(cx.editor(), inv.view, dir_buffer, &path))?;
            Ok(())
        }
        Action::Jump if thing.kind == Kind::Url => follow_url(core, inv, &thing.text).await,
        Action::Jump => match (
            into_file(
                thing.target.as_ref(),
                thing.path.as_deref().unwrap_or(Path::new("")),
            ),
            thing
                .target
                .as_ref()
                .filter(|target| crate::pickers::visit::visitable(target)),
            &thing.path,
        ) {
            (Some(place), _, Some(_)) => crate::pickers::visit::jump(core, inv, &place).await,
            (_, Some(target), _) => crate::pickers::visit::jump(core, inv, target).await,
            (_, None, Some(path)) => crate::pickers::visit::find_file(core, inv, path).await,
            _ => Err(CmdError::user("Nothing to go to")),
        },
        Action::Extract => {
            let path = file()?;
            if let Some(extract) =
                core.read(|r| r.editor().ext.get::<super::ArchiveExtractor>().map(|e| e.0))?
                && let Some(work) = extract(core.clone(), inv.clone(), path.clone())
            {
                return work.await;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let guess =
                extract_command(&name).ok_or_else(|| CmdError::user(format!("No extractor for {name}")))?;
            let mut words = guess.split(' ');
            let program = words.next().unwrap_or("tar");
            let mut args: Vec<OsString> = words.map(OsString::from).collect();
            let (dir, arg) = job_target(core, inv, &path, false).await?;
            args.push(arg.into_os_string());
            run_named_program(core, inv, &dir, program, args).await
        }
        Action::ShellCommand | Action::AsyncShellCommand => {
            let path = file()?;
            shell_path(&path)?;
            let (dir, arg) = job_target(core, inv, &path, thing.kind == Kind::Directory).await?;
            let guess = path
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(extract_command)
                .unwrap_or_default();
            let asked = if action == Action::AsyncShellCommand {
                "Async shell command"
            } else {
                "Shell command"
            };
            let spec = ArgSpec::Text {
                prompt: Arc::from(format!("{asked} on {}: ", visit::abbreviate(&path))),
                history: Some(Arc::from(SHELL_HISTORY)),
                initial: Initial::Text(Arc::from(guess)),
            };
            let command = match prompt::ask(core, Asker::of(inv), &spec, None).await? {
                ArgValue::Text(command) if !command.trim().is_empty() => command,
                _ => return Err(CmdError::user("No shell command")),
            };
            // A WSL path still uses the Windows shell unless `wsl.run_inside` includes shell.
            let job_dir = wsl::job_dir(wsl::Feature::Shell, &dir);
            let arg = match wsl::distro_of(&dir) {
                Some(distro) if !ssh::is_remote(&job_dir) => {
                    // The resolved home can add bytes before share_path converts the name to text.
                    shell_path(&arg)?;
                    wsl::share_path(&distro, &arg)
                }
                _ => arg,
            };
            let kind =
                core.read(|r| ned_core::shell::kind(r.editor(), &r.services().env, inv.buffer, &job_dir))?;
            let line = format!("{command} {}", kind.quote(shell_path(&arg)?));
            if action == Action::AsyncShellCommand {
                return ned_core::shell::run_async(core, inv, &line, &dir).await;
            }
            let shell = core
                .read(|r| ned_core::shell::command_line(r.editor(), &r.services().env, inv.buffer, &line))?;
            ned_core::files::wsl::shell_hint(core, &job_dir, &line).await?;
            let finished = run_program(core, inv, &job_dir, shell, &command, &line).await?;
            let output = shell_output(&line, &finished);
            core.update(|cx| cx.editor().message_literal(output))?;
            Ok(())
        }
        Action::FindHere => crate::pickers::fd::find_in(core, inv, Asker::of(inv), file()?).await,
        Action::SearchHere => crate::pickers::rg::grep_in(core, inv, Asker::of(inv), file()?).await,
        Action::InsertRelativePath | Action::CopyRelativePath => {
            let path = file()?;
            let dir = core.read(|r| inv.directory(r.editor()))?;
            let relative = relative(&path, &dir.unwrap_or_default());
            let relative = ned_platform::path::shown(&relative);
            if action == Action::InsertRelativePath {
                insert_at_point(core, inv, &thing, &relative)
            } else {
                core.update(|cx| {
                    let ed = cx.editor();
                    ed.flush(inv.buffer);
                    let mut copied = relative.into_owned();
                    if ed.buffers.visiting(&path) == Some(inv.buffer)
                        && let Some(suffix) =
                            ned_core::files::location::selected_suffix(ed, inv.view, inv.buffer)
                    {
                        copied.push_str(&suffix);
                    }
                    kill_new(cx, KillEntry::text(copied));
                })?;
                Ok(())
            }
        }
        Action::RenameFile | Action::CopyFile => {
            let path = file()?;
            let verb = file_verb(action);
            let source = thing.source.ok_or(CmdError::Cancelled)??;
            if source.entry.kind() != FileKind::Symlink
                && (source.entry.kind() == FileKind::Dir) != (thing.kind == Kind::Directory)
            {
                return Err(CmdError::user(REPLACED));
            }
            let (to, mut visits) = read_destination(core, inv, &path, action).await?;
            inv.cancel.check()?;
            let task = core.clone();
            let cancel = inv.cancel.clone();
            ned_core::files::save::uncut(core, async move {
                let vfs = &*task.services().vfs;
                if action == Action::RenameFile {
                    if to.kind().is_some() {
                        visits.check(&task, &path, to.path(), &cancel).await?;
                    } else {
                        visits.check_free(&task, &path, to.path(), &cancel).await?;
                    }
                }
                let failed = |err: std::io::Error| {
                    CmdError::user(format!("{verb} {}: {err}", visit::abbreviate(&path)))
                };
                let from = source
                    .checked_path(vfs, &path, action == Action::CopyFile)
                    .await
                    .map_err(failed)?;
                cancel.check()?;
                let done = if action == Action::RenameFile {
                    to.move_from(vfs, &from).await
                } else if path.as_path() == to.path() {
                    // The resolved source passed to copy_from can hide a copy onto the link itself.
                    Err(std::io::ErrorKind::InvalidInput.into())
                } else {
                    to.copy_from(vfs, &from).await
                };
                done.map_err(failed)?;
                if action == Action::RenameFile {
                    task.update(|cx| visits.moved(cx, &path, to.path()))?;
                }
                Ok(())
            })
            .await?
        }
        Action::DeleteFile => {
            let source = thing.source.ok_or(CmdError::Cancelled)??;
            delete_file(core, inv, &file()?, &source.entry).await
        }
        Action::KillBuffer | Action::DescribeBuffer | Action::RenameBuffer | Action::BufferVisibility => {
            let Some(Target::Buffer(id)) = thing.target else {
                return Err(CmdError::user("No buffer selected"));
            };
            let name = match action {
                Action::KillBuffer => {
                    if prompt::ask_about_buffer(core, Asker::of(inv), id, |name| {
                        format!("Kill buffer {name}?")
                    })
                    .await?
                        != ArgValue::Bool(true)
                    {
                        return Err(CmdError::user("Canceled"));
                    }
                    "buffer.kill"
                }
                Action::DescribeBuffer => "buffer.describe",
                Action::RenameBuffer => "buffer.rename",
                _ => "buffer.set_visibility",
            };
            let command = core
                .read(|r| r.editor().reg.commands.id(name))?
                .ok_or_else(|| CmdError::user(format!("No command {name}")))?;
            let args = Args(smallvec::smallvec![ArgValue::Buffer(id)]);
            run_nested(core, inv, command, inv.origin, Some(args)).await
        }
        Action::Run => {
            let command = core
                .read(|r| r.editor().reg.commands.id(&thing.text))?
                .ok_or_else(|| CmdError::user(format!("No command {}", thing.text)))?;
            let at = Invocation {
                // The keys invoked the action.
                keys: KeySeq::Keys(Default::default()),
                ..core.update(|cx| launch::placed(cx, inv, command))??
            };
            run_nested(core, &at, command, inv.origin, None).await
        }
        Action::NextSymbol | Action::PreviousSymbol => {
            core.update(|cx| to_symbol(cx, inv, &thing, action == Action::PreviousSymbol))?
        }
    }
}

fn act(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = core.read(|r| {
            r.editor()
                .reg
                .commands
                .get(inv.command)
                .map(|d| Arc::clone(&d.name))
        })?;
        let action = ACTIONS
            .iter()
            .find(|(n, ..)| Some(*n) == name.as_deref())
            .map(|(.., action)| *action)
            .ok_or_else(|| CmdError::user("Not an action"))?;
        let (thing, inv) = thing_for(&core, inv, action).await?;
        if !action.takes(&thing) {
            return Err(CmdError::user(format!(
                "Cannot act that way on {}",
                thing.shown()
            )));
        }
        perform(&core, &inv, action, thing).await
    })
}

fn prompter_key(_: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    Err(CmdError::user(
        "Not meant to be called directly: a key of act.at_point's maps",
    ))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    places::define_situation(reg, MULTIPLE);
    reg.command(CommandDef::at(
        StaticPlace::States(&[MULTIPLE]),
        CYCLE,
        "With several targets at point in `act.at_point`'s maps (`\\[act.at_point]`): act on the next thing at point instead.",
        Handler::Sync(prompter_key),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["actions"]),
        HELP,
        "In `act.at_point`'s maps (`\\[act.at_point]`): choose the action from a list of the map's keys and actions.",
        Handler::Sync(prompter_key),
    ))?;
    for (name, doc, action) in ACTIONS {
        let state = action.target().state;
        places::define_situation(reg, state);
        let place = ned_core::command::CommandPlace::States(Arc::from([state.to_owned()]));
        let doc = format!(r"With {state} at point or in `act.at_point` (`\[act.at_point]`): {doc}");
        let def = CommandDef::documented(place, name, doc.into(), Handler::Async(act));
        reg.command(if action.inserts() { def.on_text() } else { def })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_unicode_shell_target_cannot_select_its_printed_sibling() {
        let raw = PathBuf::from(ned_platform::test_tools::not_unicode("/ssh:h:/srv/a", ".txt"));
        let sibling = PathBuf::from(raw.to_string_lossy().into_owned());
        assert_ne!(raw, sibling);
        assert!(shell_path(&raw).is_err());
        assert_eq!(shell_path(&sibling).unwrap(), "/ssh:h:/srv/a\u{fffd}.txt");
    }

    #[test]
    fn only_a_missing_destination_allows_copy_without_confirmation() {
        use std::io::ErrorKind;
        assert!(destination_stat(Err(ErrorKind::PermissionDenied.into())).is_err());
        assert!(matches!(
            destination_stat(Err(ErrorKind::NotFound.into())),
            Ok(None)
        ));
    }

    fn thing(kind: Kind, path: Option<&str>) -> Thing {
        Thing {
            kind,
            text: Arc::from("x"),
            target: None,
            path: path.map(PathBuf::from),
            source: None,
            bounds: None,
            candidate_origin: None,
        }
    }

    #[test]
    fn quitting_stops_the_lookup_that_a_plain_wsl_line_waits_for() {
        use ned_app::headless::Harness;
        use ned_platform::test_tools::{FakeWsl, in_own_process};

        const NAME: &str = "act::actions::tests::quitting_stops_the_lookup_that_a_plain_wsl_line_waits_for";
        in_own_process(NAME, || {
            let limit = std::time::Duration::from_secs(20);
            let hung = FakeWsl::hanging("wsl-act").unwrap();
            let mut h = Harness::new(Default::default()).unwrap();
            let ended = std::rc::Rc::new(std::cell::Cell::new(None));
            let result = std::rc::Rc::clone(&ended);
            h.update(|cx| {
                let cancel = ned_base::CancelToken::quit_scoped(&cx.services().interrupt.quit);
                let ed = cx.editor();
                let frame = ed.focused_frame().unwrap();
                let view = ed.focused_view(frame).unwrap();
                let inv = Invocation {
                    id: Default::default(),
                    command: ed.reg.commands.id("act.shell_command").unwrap(),
                    frame,
                    view,
                    buffer: ed.views[view].buffer,
                    prompt: None,
                    prefix: Default::default(),
                    keys: ned_display::KeySeq::Keys(Default::default()),
                    origin: ned_core::command::InvokeOrigin::MetaX,
                    last: None,
                    shift_translated: false,
                    cancel,
                    press: None,
                    typed: false,
                };
                let file = thing(Kind::File, Some("/wsl:ned-test-none:/work/a.txt"));
                cx.spawn(ned_core::TaskScope::Detached, "test.act", move |core| {
                    Box::pin(async move {
                        let ran = perform(&core, &inv, Action::ShellCommand, file).await;
                        result.set(Some(matches!(ran, Err(CmdError::Cancelled))));
                    })
                });
            });
            h.type_text("wsl cat").keys("RET");
            h.wait_for(|_| hung.is_running(), limit).expect("wsl.exe runs");
            assert_eq!(ended.get(), None);
            h.interrupt();
            h.wait_for(|_| ended.get() == Some(true) && !hung.is_running(), limit)
                .expect("the command and wsl.exe end");
        });
    }
}
