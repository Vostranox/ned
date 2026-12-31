// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Zoxide directory picker and visit tracking. Skip remote paths for metadata
//! and tracking.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{LocalBoxFuture, join_all};
use ned_base::{BufferId, CancelToken, ErrorKind};
use ned_core::buffer::BufferKind;
use ned_core::command::dispatch::run_nested;
use ned_core::command::{ArgValue, Args, CmdResult, Invocation, Prefix, StaticPlace, look_up};
use ned_core::event::kinds::EventKind;
use ned_core::exec::program_applier;
use ned_core::list::index::Target;
use ned_core::prompt::annotation::{Field, cells};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, Cx};
use ned_platform::fs::{FileKind, Stat, Vfs};
use ned_platform::path::{self, Style};
use ned_proc::{Capture, ChildContext, JobError, JobIo, JobSpec, KillPolicy, Owner, Session};

use super::{buffer_dir, command, command_in, subscribe, visit};
use crate::session::{self, Choice, EmptyInput, PathForm, PickerContext, SessionSpec, SortOrder};
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest, deliver};

ned_core::declare_options! {
    /// The zoxide program. A path (`~` is your home directory), or a name looked up in `PATH`
    /// (`env.path_prepend` included). `dir.zoxide` (`\[dir.zoxide]`) queries it, and every visited file's directory and
    /// directory listing is added to its database with it; `zoxide` when empty. A change applies to the
    /// commands started from then on.
    pub PROGRAM: Arc<str> = "zoxide.program", default Arc::from("zoxide"), scopes GLOBAL,
        example Arc::from("~/.cargo/bin/zoxide"), apply program_applier("zoxide");
}

const LABEL: &str = "Directory: ";

const MAP: &str = "picker:frequent-dirs";
const ACCEPT_IN_TERMINAL: &str = "zoxide.accept_in_terminal";

const HISTORY: &str = "zoxide";

const NARROWING: [(char, &str); 3] = [('g', "Git"), ('w', "Worktree"), ('d', "Dead")];

const OUTPUT_LIMIT: usize = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Git,
    Worktree,
    Dead,
    Plain,
}

impl Kind {
    fn key(self) -> Option<char> {
        match self {
            Kind::Git => Some('g'),
            Kind::Worktree => Some('w'),
            Kind::Dead => Some('d'),
            Kind::Plain => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    dir: Arc<str>,
    score: f64,
    kind: Kind,
    branch: Option<String>,
}

/// `zoxide query --list --score` pads the score on the left. Paths can contain spaces.
/// Windows databases can contain both `C:\Users\me` and `C:/Users/me`.
/// Keep the best score across spellings.
fn parse(output: &str, style: Style) -> Vec<(f64, String)> {
    let mut rows: Vec<(f64, String)> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    let scored = output.lines().filter_map(|line| {
        let (score, dir) = line.trim_start().split_once(' ')?;
        Some((score.parse::<f64>().ok()?, dir.trim_start()))
    });
    for (score, dir) in scored.filter(|(_, dir)| !dir.is_empty()) {
        let dir = path::shown_in(dir, style);
        let key = path::comparison_key_in(&dir, style);
        if let Some(&index) = positions.get(&key) {
            if score > rows[index].0 {
                rows[index] = (score, dir.into_owned());
            }
        } else {
            positions.insert(key, rows.len());
            rows.push((score, dir.into_owned()));
        }
    }
    rows
}

/// Remote paths use TRAMP syntax (`/ssh:host:/path`).
fn is_remote(dir: &str) -> bool {
    ned_platform::fs::ssh::is_remote(Path::new(dir))
}

fn head_name(head: &str) -> Option<String> {
    let head = head.trim();
    match head.strip_prefix("ref: ") {
        Some(reference) => reference.strip_prefix("refs/heads/").map(str::to_owned),
        None if head.len() >= 7 && head.bytes().take(7).all(|b| b.is_ascii_hexdigit()) => {
            Some(format!("@{}", &head[..7]))
        }
        None => None,
    }
}

async fn look_at(
    vfs: &dyn Vfs,
    dir: &Path,
    stat: Option<&Stat>,
    git_stat: Option<&Stat>,
) -> (Kind, Option<String>) {
    if stat.is_none_or(|stat| stat.kind != FileKind::Dir) {
        return (Kind::Dead, None);
    }
    let git = dir.join(".git");
    let (kind, gitdir) = match git_stat.map(|stat| stat.kind) {
        Some(FileKind::Dir) => (Kind::Git, git),
        // Submodules also use a `.git` file. `commondir` identifies a linked worktree.
        Some(FileKind::File) => {
            let text = vfs.read_max(&git, 4096).await.unwrap_or_default();
            let text = String::from_utf8_lossy(&text);
            let Some(target) = text.trim().strip_prefix("gitdir: ") else {
                return (Kind::Plain, None);
            };
            let target = dir.join(target);
            let kind = if vfs
                .stat(&target.join("commondir"))
                .await
                .is_ok_and(|s| s.kind == FileKind::File)
            {
                Kind::Worktree
            } else {
                Kind::Git
            };
            (kind, target)
        }
        _ => return (Kind::Plain, None),
    };
    let name = dir.file_name().and_then(OsStr::to_str);
    let head = vfs.read_max(&gitdir.join("HEAD"), 4096).await.unwrap_or_default();
    let branch = head_name(&String::from_utf8_lossy(&head)).filter(|branch| Some(branch.as_str()) != name);
    (kind, branch)
}

/// Remote paths consume no pair of stat results.
async fn entries(vfs: &dyn Vfs, output: &str) -> Vec<Entry> {
    let rows = parse(output, Style::HOST);
    let paths = rows
        .iter()
        .filter(|(_, dir)| !is_remote(dir))
        .flat_map(|(_, dir)| [PathBuf::from(dir), Path::new(dir).join(".git")])
        .collect();
    let stats = vfs.stat_many(paths).await;
    let mut stats = stats.chunks(2);
    let looks = rows.iter().map(|(_, dir)| {
        let local = if is_remote(dir) { None } else { stats.next() };
        async move {
            match local {
                Some(pair) => {
                    let stat = |i: usize| pair.get(i).and_then(Option::as_ref);
                    look_at(vfs, Path::new(dir), stat(0), stat(1)).await
                }
                None => (Kind::Plain, None),
            }
        }
    });
    let looked = join_all(looks).await;
    rows.into_iter()
        .zip(looked)
        .map(|((score, dir), (kind, branch))| Entry {
            dir: Arc::from(dir),
            score,
            kind,
            branch,
        })
        .collect()
}

/// Branch and score are separate columns. An empty branch keeps its column when another entry has one.
fn candidates(entries: &[Entry]) -> Vec<Candidate> {
    let labels: Vec<_> = entries
        .iter()
        .map(|entry| match (&entry.branch, entry.kind) {
            (Some(branch), _) => branch.as_str(),
            (None, Kind::Dead) => "dead",
            _ => "",
        })
        .collect();
    let width = labels.iter().map(|name| cells(name)).max().unwrap_or(0);
    entries
        .iter()
        .zip(labels)
        .map(|(entry, branch)| {
            let fields = [
                Field::value(branch, width),
                Field::value(format!("{:6.1}", entry.score), 0),
            ];
            let mut candidate = Candidate::new(Arc::clone(&entry.dir))
                .with_fields(Arc::from(fields))
                .with_target(Target::Dir(PathBuf::from(&*entry.dir)));
            candidate.narrow = entry.kind.key();
            candidate
        })
        .collect()
}

fn switch_rows(cx: &mut Cx<'_>, inv: &Invocation, mut rows: Vec<Entry>) -> Vec<Entry> {
    let ed = cx.editor();
    let key = |dir: &Path| path::comparison_key_in(&path::shown(dir), Style::HOST);
    if let Some(held) = ned_core::space::filter(ed, inv.frame) {
        let excluded: HashSet<_> = ed
            .buffers
            .iter()
            .filter(|(id, _)| !held.contains(id))
            .filter_map(|(id, b)| {
                super::dirs::listing_dir(ed, id).map(key).or_else(|| {
                    ned_core::session::restore::placeholder_listing(b)
                        .as_deref()
                        .map(key)
                })
            })
            .collect();
        rows.retain(|row| !excluded.contains(&path::comparison_key_in(&row.dir, Style::HOST)));
    }
    let current = ned_core::view::directory_of(ed, inv.view, inv.buffer).map(key);
    let positions: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| (path::comparison_key_in(&row.dir, Style::HOST), i))
        .collect();
    let other = |dir: String| {
        positions
            .get(&dir)
            .copied()
            .filter(|_| Some(&dir) != current.as_ref())
    };
    let visited = ned_core::view::history::visited_directories(ed).find_map(|dir| other(key(dir)));
    let previous = visited.or_else(|| {
        ned_core::prompt::history::entries(cx, HISTORY)
            .iter()
            .find_map(|dir| other(key(Path::new(&**dir))))
    });
    let previous = previous.map(|i| Arc::clone(&rows[i].dir));
    let current = current.and_then(|dir| positions.get(&dir).map(|&i| Arc::clone(&rows[i].dir)));
    rows.sort_by_key(|row| {
        (
            Some(&row.dir) == current.as_ref(),
            Some(&row.dir) != previous.as_ref(),
        )
    });
    rows
}

struct Rows {
    candidates: Vec<Candidate>,
}

impl Source for Rows {
    fn name(&self) -> &str {
        "zoxide"
    }

    fn category(&self) -> Category {
        Category::Directory
    }

    fn narrowing(&self) -> Vec<(char, Arc<str>)> {
        NARROWING.iter().map(|(k, n)| (*k, Arc::from(*n))).collect()
    }

    fn start(&self, cx: &mut Cx<'_>, _req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let narrow = session::starting_narrow(cx.editor());
        // The Git filter includes worktrees.
        let shown = self
            .candidates
            .iter()
            .filter(|c| {
                narrow.is_none() || c.narrow == narrow || (narrow == Some('g') && c.narrow == Some('w'))
            })
            .cloned()
            .collect();
        deliver(cx, sink, CandidateBatch(shown));
        Ok(())
    }
}

fn job(
    program: OsString,
    args: Vec<OsString>,
    cwd: PathBuf,
    owner: Owner,
    cancel: CancelToken,
    collect: bool,
) -> JobSpec {
    let stdout = if collect {
        Capture::Collect { limit: OUTPUT_LIMIT }
    } else {
        Capture::Discard
    };
    let label = std::iter::once(program.to_string_lossy().into_owned())
        .chain(args.iter().map(|a| a.to_string_lossy().into_owned()))
        .collect::<Vec<_>>()
        .join(" ");
    JobSpec {
        program,
        args,
        cwd,
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io: JobIo::Pipes {
            stdin: false,
            stdout,
            stderr: Capture::Discard,
        },
        input: None,
        label,
        session: Session::Group,
        owner,
        kill: KillPolicy::immediate(),
        cancel,
        query_on_exit: false,
    }
}

async fn query(core: &AsyncCx, inv: &Invocation, all: bool) -> Result<Vec<Entry>, CmdError> {
    let dir = buffer_dir(core, inv)?;
    query_in(core, &dir, inv.cancel.clone(), all).await
}

async fn query_in(
    core: &AsyncCx,
    dir: &Path,
    cancel: CancelToken,
    all: bool,
) -> Result<Vec<Entry>, CmdError> {
    let mut args: Vec<OsString> = ["query", "--list", "--score"].map(OsString::from).to_vec();
    if all {
        args.push(OsString::from("--all"));
    }
    // Zoxide can exclude the working directory. Fall back to the root if spawning there would fail.
    let cwd = if !is_remote(&dir.to_string_lossy())
        && core
            .services()
            .vfs
            .stat(dir)
            .await
            .is_ok_and(|s| s.kind == FileKind::Dir)
    {
        dir.to_path_buf()
    } else {
        PathBuf::from("/")
    };
    let program = core.services().jobs.program(OsStr::new("zoxide"));
    let name = program.to_string_lossy().into_owned();
    let spec = job(program, args, cwd, Owner::Feature("zoxide"), cancel, true);
    let finished = match core.services().jobs.run(spec).await {
        Ok(finished) => finished,
        Err(JobError::Spawn {
            kind: ErrorKind::NotFound,
            ..
        }) => {
            return Err(CmdError::user(format!(
                "Cannot find the \u{2018}{name}\u{2019} executable"
            )));
        }
        Err(JobError::Cancelled) => return Err(CmdError::Cancelled),
        Err(err) => return Err(CmdError::user(format!("zoxide: {err}"))),
    };
    check_query(finished.exit.status, finished.truncated)?;
    let output = String::from_utf8_lossy(&finished.stdout).into_owned();
    let vfs = Arc::clone(&core.services().vfs);
    let rows = entries(&*vfs, &output).await;
    if rows.is_empty() {
        return Err(CmdError::user("No zoxide entries"));
    }
    Ok(rows)
}

fn check_query(status: ned_proc::ExitStatus, truncated: bool) -> CmdResult {
    use ned_proc::ExitStatus::{Code, NotStarted, Signal};
    match status {
        Code(1) => Err(CmdError::user("No zoxide entries")),
        Code(0) if !truncated => Ok(()),
        Code(0) => Err(CmdError::user("zoxide returned an incomplete listing")),
        Code(code) => Err(CmdError::user(format!("zoxide: exited with {code}"))),
        Signal(signal) => Err(CmdError::user(format!("zoxide: killed by signal {signal}"))),
        NotStarted => Err(CmdError::user("zoxide: could not start")),
    }
}

fn zoxide(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let all = matches!(inv.prefix, Prefix::Universal(_));
        let (rows, asker) = super::working(
            &core,
            &inv,
            ("dir.zoxide", "Zoxide"),
            "Querying zoxide directories",
            look_up(&core, &inv, query(&core, &inv, all)),
        )
        .await?;
        let rows = core.update(|cx| switch_rows(cx, &inv, rows))?;
        let candidates = candidates(&rows);
        let terminal = Rc::new(Cell::new(false));
        let spec = SessionSpec {
            sort: SortOrder::Store,
            empty_input: EmptyInput::First,
            history: Some(Arc::from(HISTORY)),
            paths: Some(PathForm::Absolute),
            keymap: Some(Arc::from(MAP)),
            alternate_accept: Some(Rc::clone(&terminal)),
            ..SessionSpec::new(LABEL, Rc::new(Rows { candidates }))
        };
        let choice = session::pick(&core, asker, spec).await?;
        let dir = buffer_dir(&core, &inv)?;
        let path = match choice {
            Choice::Candidate(chosen) => visit::path_of(&chosen, &dir),
            Choice::Input(text) if !text.is_empty() => {
                ned_core::files::visit::resolve_path(&dir, Path::new(&*text))
            }
            Choice::Input(_) => return Ok(()),
        };
        if terminal.get() {
            super::working(
                &core,
                &inv,
                ("dir.zoxide", "Zoxide"),
                "Opening directory in terminal",
                open_in_terminal(&core, &inv, path),
            )
            .await
        } else {
            visit::find_file(&core, &inv, &path).await
        }
    })
}

/// Opens a fresh shell in the origin window, or changes directory in that window's original terminal.
async fn open_in_terminal(core: &AsyncCx, inv: &Invocation, path: PathBuf) -> CmdResult {
    let cd = core.update(|cx| {
        let ed = cx.editor();
        let buffer = ed
            .buffers
            .get(inv.buffer)
            .ok_or_else(|| CmdError::user("The original buffer was killed"))?;
        if matches!(buffer.kind, BufferKind::Terminal(_)) {
            let cd = ed
                .reg
                .commands
                .id("terminal.cd")
                .ok_or_else(|| CmdError::user("No terminal.cd"))?;
            return Ok(Some(cd));
        }
        let starter = ed
            .reg
            .hooks
            .term_starter
            .clone()
            .ok_or_else(|| CmdError::user("This editor has no terminals"))?;
        starter.start(cx, &[], &path, inv.view)?;
        Ok::<_, CmdError>(None)
    })??;
    if let Some(cd) = cd {
        let args = Args(smallvec::smallvec![
            ArgValue::Path(path),
            ArgValue::Buffer(inv.buffer)
        ]);
        run_nested(core, inv, cd, inv.origin, Some(args)).await?;
    }
    Ok(())
}

pub const PICKER: &str = "zoxide";

/// Joined prompts still work without zoxide, so suppress missing program and empty database errors.
struct Queried;

impl Source for Queried {
    fn name(&self) -> &str {
        "zoxide"
    }

    fn category(&self) -> Category {
        Category::Directory
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        cx.spawn(TaskScope::Detached, "zoxide.rows", move |core| {
            Box::pin(async move {
                let Ok(rows) = query_in(&core, &req.dir, req.cancel.clone(), false).await else {
                    return;
                };
                let _ = sink.push(CandidateBatch(candidates(&rows))).await;
            })
        });
        Ok(())
    }
}

fn picker(_cx: &mut Cx<'_>, _ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    Ok(SessionSpec {
        sort: SortOrder::Store,
        require_match: false,
        paths: Some(PathForm::Absolute),
        ..SessionSpec::new(LABEL, Rc::new(Queried))
    })
}

/// Tests must never add to the user's default database.
fn may_track(cx: &mut Cx<'_>) -> bool {
    if !ned_platform::dirs::test_guard_armed() {
        return true;
    }
    let env = &cx.services().env;
    let name = OsStr::new("_ZO_DATA_DIR");
    match env.user_value(name) {
        Some(value) => value.is_some(),
        None => env.base().iter().any(|(k, _)| k == name),
    }
}

/// Upstream zoxide stores native paths. The Windows fork converts them to forward slashes on add.
fn add_args(dir: &Path, style: Style) -> Vec<OsString> {
    let text = dir.to_string_lossy();
    let shown = path::shown_in(&text, style);
    vec!["add".into(), path::native_in(&shown, style).into_owned().into()]
}

fn track(cx: &mut Cx<'_>, buffer: BufferId, dir: PathBuf) {
    let local = dir.to_str().is_some_and(|d| dir.is_absolute() && !is_remote(d));
    if !local || !may_track(cx) {
        return;
    }
    let vfs = Arc::clone(&cx.services().vfs);
    let jobs = cx.services().jobs.clone();
    cx.spawn(TaskScope::Detached, "complete.zoxide", move |core| {
        Box::pin(async move {
            // Read bits only approximate whether the directory is readable.
            let readable = vfs.stat(&dir).await.is_ok_and(|stat| stat.mode & 0o444 != 0);
            if !readable
                || !core
                    .read(|r| r.editor().buffers.get(buffer).is_some())
                    .unwrap_or(false)
            {
                return;
            }
            let program = jobs.program(OsStr::new("zoxide"));
            let args = add_args(&dir, Style::HOST);
            let spec = job(
                program,
                args,
                dir,
                Owner::Buffer(buffer),
                CancelToken::detached(),
                false,
            );
            if let Err(err) = jobs.run(spec).await {
                tracing::debug!(target: "ned_complete", "zoxide add: {err}");
            }
        })
    });
}

fn visited_dir(args: &[Value]) -> Option<PathBuf> {
    let Some(Value::Map(data)) = args.get(1) else {
        return None;
    };
    let path = data.get("path")?.as_str()?;
    Path::new(path).parent().map(Path::to_path_buf)
}

fn on_visit(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(buffer) = args.first().and_then(Value::as_buffer)
        && let Some(dir) = visited_dir(args)
    {
        track(cx, buffer, dir);
    }
    Ok(Value::Nil)
}

/// A reused buffer can still have its previous directory when the visit fires.
fn on_listing(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(buffer) = args.first().and_then(Value::as_buffer)
        && let Some(dir) = args.last().and_then(Value::as_str)
    {
        track(cx, buffer, PathBuf::from(dir));
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    command(
        reg,
        "dir.zoxide",
        "Pick a zoxide directory to list or open in a terminal.\n\
         Empty input selects the previously visited other directory, falling back to zoxide’s scores.\n\
         Use \\<picker:frequent-dirs>\\[prompt.submit_input] to open its directory buffer or \
         \\[zoxide.accept_in_terminal] to open a new terminal there. From a terminal, that key changes its directory \
         at the shell prompt. If the terminal is busy, the message names the running program.\nWith \\[prefix.universal], include vanished directories.",
        zoxide,
    )?;
    session::child_map(reg, MAP, session::SESSION_MAP);
    command_in(
        reg,
        StaticPlace::States(&[MAP]),
        ACCEPT_IN_TERMINAL,
        "In the zoxide picker of `dir.zoxide`: open the selected directory in a new terminal; called from a \
         terminal, change that terminal's directory at its shell prompt.",
        |core, inv, _| crate::act::submit_input(core, inv, true),
    )?;
    session::define_picker(
        reg,
        session::PickerDef {
            name: Arc::from(PICKER),
            build: Rc::new(picker),
        },
    )?;
    subscribe(
        reg,
        EventKind::Feature(Arc::from(ned_core::files::visit::VISITED)),
        on_visit,
    );
    subscribe(reg, EventKind::Feature(Arc::from("dir.visited")), on_listing);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_query_rows_share_the_best_score_across_path_spellings() {
        let output = [
            "  1.0 c:/users/me/src/ned",
            r"  6.0 \\?\UNC\server\share\my docs",
            r"  9.0 C:\Users\me\src\ned",
            r"  3.0 \\?\C:\Users\me\src\ned",
            "  6.0 //SERVER/share/my docs",
        ]
        .join("\r\n");
        assert_eq!(
            parse(&output, Style::Windows),
            [
                (9.0, "C:/Users/me/src/ned".into()),
                (6.0, "//server/share/my docs".into())
            ]
        );
    }

    #[test]
    fn unix_query_rows_keep_case_and_literal_backslashes() {
        let rows = parse("2 /a/b\n1 /a/b\n3 /A/b\n4 /a\\b\n", Style::Unix);
        assert_eq!(
            rows,
            [(2.0, "/a/b".into()), (3.0, "/A/b".into()), (4.0, r"/a\b".into())]
        );
    }

    #[test]
    fn tracking_passes_one_native_directory_argument() {
        for (style, dir, expected) in [
            (Style::Windows, "C:/Users/me/my docs", r"C:\Users\me\my docs"),
            (Style::Windows, r"\\?\C:\Users\me", r"C:\Users\me"),
            (Style::Windows, "//server/share/x", r"\\server\share\x"),
            (Style::Unix, r"/home/me/a\b", r"/home/me/a\b"),
        ] {
            assert_eq!(
                add_args(Path::new(dir), style),
                ["add", expected].map(OsString::from)
            );
        }
    }

    #[test]
    fn remote_paths_are_never_looked_at() {
        assert!(is_remote("/ssh:host:/home/u"));
        assert!(!is_remote("/home/u:x"));
        assert!(!is_remote("/data:archive/src"));
    }
}
