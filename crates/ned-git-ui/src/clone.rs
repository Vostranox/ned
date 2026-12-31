// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Init and clone run outside repository lanes until the repository exists.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_core::command::{ArgSpec, ArgValue, Args};
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::cli::{GitOutput, Invocation as GitInvocation, Watcher};
use ned_git::parse::progress::{ProgressEvent, ProgressParser};
use ned_git::repo::class::Classes;
use ned_git::{GitError, RepoHandle, Scopes};
use ned_platform::fs::FileKind;
use ned_proc::OutputStream;
use tokio::sync::watch;

use crate::menus::{self, args_of, config_in, confirm, read_text, run_git};
use crate::process_buffer::LoggedJob;
use crate::suffixes::{arg_value, directory_args, git_path, read_path, register};
use crate::{remote, sections, status};

const MENU: &str = "git.clone";

const SOURCE_QUESTION: &str = "Clone from [u]rl or name, [p]ath, [l]ocal url, or [b]undle ";

/// Sourcehut URLs omit the `.git` suffix.
const HOSTS: [(&[&str], &str, &str, &str); 3] = [
    (&["github:", "gh:", ""], "github.com", "github.user", ".git"),
    (&["gitlab:", "gl:"], "gitlab.com", "gitlab.user", ".git"),
    (&["sourcehut:", "sh:"], "git.sr.ht", "sourcehut.user", ""),
];

fn name_to_url(name: &str, user_of: impl Fn(&str) -> Option<String>) -> Option<String> {
    HOSTS.iter().find_map(|(prefixes, host, variable, suffix)| {
        let rest = prefixes.iter().find_map(|p| name.strip_prefix(p))?;
        if rest.is_empty() || rest.contains(':') {
            return None;
        }
        let path = if rest.contains('/') {
            rest.to_owned()
        } else {
            format!("{}/{rest}", user_of(variable)?)
        };
        Some(format!("git@{host}:{path}{suffix}"))
    })
}

fn url_to_name(url: &str) -> Option<String> {
    let trimmed = url.trim_end_matches('/');
    let trimmed = trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    let name = trimmed.rsplit(['/', ':']).next()?;
    (!name.is_empty()).then(|| name.to_owned())
}

async fn read_source(core: &AsyncCx, inv: &Invocation, dir: &Path) -> Result<String, CmdError> {
    let kind = ask(core, Asker::of(inv), &ArgSpec::Char, Some(SOURCE_QUESTION)).await?;
    match kind {
        ArgValue::Char(kind @ ('p' | 'l' | 'b')) => {
            let prompt = match kind {
                'l' => "Clone repository: file://",
                'b' => "Clone from bundle: ",
                _ => "Clone repository: ",
            };
            let path = read_path(core, inv, prompt, true, kind != 'b').await?;
            let path = git_path(dir, &path)?;
            let prefix = if kind == 'l' { "file://" } else { "" };
            Ok(format!("{prefix}{}", path.to_string_lossy()))
        }
        ArgValue::Char('u') => {
            let read = read_text(core, inv, "Clone from url or name: ", "", None).await?;
            let read = read.trim();
            if read.contains("://") || read.contains('@') {
                return Ok(read.to_owned());
            }
            let mut users = Vec::new();
            for (_, _, variable, _) in &HOSTS {
                users.push((
                    *variable,
                    config_in(core, dir, variable, inv.cancel.clone()).await?,
                ));
            }
            name_to_url(read, |variable| {
                users
                    .iter()
                    .find_map(|(v, user)| (*v == variable).then(|| user.clone()).flatten())
            })
            .ok_or_else(|| CmdError::user("Not an url and no matching name of GitHub, GitLab or sourcehut"))
        }
        _ => Err(CmdError::user("Abort")),
    }
}

async fn target_dir(core: &AsyncCx, source: &str, chosen: PathBuf) -> Result<PathBuf, CmdError> {
    let vfs = Arc::clone(&core.services().vfs);
    let Ok(stat) = vfs.stat(&chosen).await else {
        return Ok(chosen);
    };
    if stat.kind != FileKind::Dir {
        return Err(CmdError::user(format!(
            "{} already exists and is not a directory",
            chosen.display()
        )));
    }
    // A failed listing doesn't prove the destination is empty.
    let empty = vfs
        .list_dir(&chosen)
        .await
        .is_ok_and(|entries| entries.is_empty());
    if empty {
        return Ok(chosen);
    }
    let below = url_to_name(source).map(|name| chosen.join(name));
    match below {
        Some(dir) if vfs.stat(&dir).await.is_err() => Ok(dir),
        Some(dir) => Err(CmdError::user(format!("{} already exists", dir.display()))),
        None => Err(CmdError::user(format!("{} already exists", chosen.display()))),
    }
}

fn work_dir(core: &AsyncCx, inv: &Invocation) -> Result<PathBuf, CmdError> {
    core.read(|r| sections::buffer_dir(r.editor(), inv))?
        .ok_or_else(|| CmdError::user("No directory to work in"))
}

fn progress_line(parser: &mut ProgressParser, chunk: &[u8]) -> Option<String> {
    parser
        .push(chunk)
        .into_iter()
        .rev()
        .find_map(|event| match event {
            ProgressEvent::Progress(p) => Some(remote::progress_text("", &p)),
            ProgressEvent::Url(_) | ProgressEvent::Message(_) => None,
        })
}

fn progress_watcher(progress: watch::Sender<String>) -> Watcher {
    let mut parser = ProgressParser::default();
    Box::new(move |stream, chunk| {
        if stream != OutputStream::Stderr {
            return;
        }
        if let Some(line) = progress_line(&mut parser, chunk) {
            progress.send_replace(line);
        }
    })
}

async fn git_in(
    core: &AsyncCx,
    inv: &Invocation,
    dir: &Path,
    git: &GitInvocation,
) -> Result<GitOutput, GitError> {
    let runner = core
        .update(sections::service)
        .map_err(|_| GitError::Closed)?
        .runner(dir);
    remote::with_progress(core, async |updates| {
        runner
            .run_watching(git, inv.cancel.clone(), Some(progress_watcher(updates)))
            .await
    })
    .await
    .and_then(|out| out.checked(&git.command()))
}

/// Canonicalize first or `REPO/../new` can open the repository it passes through.
async fn repo_at(core: &AsyncCx, dir: &Path) -> Result<RepoHandle, CmdError> {
    let vfs = Arc::clone(&core.services().vfs);
    let dir = vfs.canonicalize(dir).await.unwrap_or_else(|_| dir.to_path_buf());
    sections::repo(core, &dir).await
}

async fn clone_with(core: &AsyncCx, inv: &Invocation, first: Vec<String>) -> CmdResult {
    let cwd = work_dir(core, inv)?;
    let source = read_source(core, inv, &cwd).await?;
    let chosen = read_path(core, inv, "Clone to: ", false, true).await?;
    let mut args = first;
    args.extend(args_of(core, inv, MENU)?);
    // Git ignores --recurse-submodules without a checkout.
    let defer_checkout = args.first().is_some_and(|arg| arg == "--sparse")
        && !args.iter().any(|arg| arg == "--recurse-submodules");
    if defer_checkout {
        args[0] = "--no-checkout".to_owned();
    }
    // Git's local copy optimization ignores both history limits and object filters.
    if Path::new(&source).has_root()
        && !args.iter().any(|a| a == "--no-local")
        && ["--depth=", "--shallow-since=", "--shallow-exclude=", "--filter="]
            .iter()
            .any(|flag| arg_value(&args, flag).is_some())
    {
        args.push("--no-local".to_owned());
    }
    directory_args(&cwd, &mut args, &["--template=", "--separate-git-dir="])?;
    let checkout = !matches!(args.first().map(String::as_str), Some("--bare" | "--mirror"));
    let remote = match arg_value(&args, "--origin=") {
        Some(remote) => remote.to_owned(),
        None => match config_in(core, &cwd, "clone.defaultRemoteName", inv.cancel.clone()).await? {
            Some(name) => {
                // The destination can have different config from the directory where we ask.
                args.push(format!("--origin={name}"));
                name
            }
            None => "origin".to_owned(),
        },
    };
    let push_default =
        checkout && confirm(core, inv, &format!("Set `remote.pushDefault' to \"{remote}\"? ")).await?;
    let dir = target_dir(core, &source, chosen).await?;
    let mut argv = vec!["clone".to_owned(), "--progress".to_owned()];
    argv.extend(args);
    argv.push("--".to_owned());
    argv.push(source.clone());
    argv.push(git_path(&cwd, &dir)?.to_string_lossy().into_owned());
    core.update(|cx| {
        cx.editor()
            .message_literal(format!("Cloning {}...", ned_git::cli::display::operand(&source)))
    })?;
    let git = GitInvocation::new(Classes::NETWORK | Classes::REFS, argv).new_session();
    let mut job = core.update(|cx| LoggedJob::clone_from(cx, inv.buffer, &git, inv.cancel.clone()))??;
    // Discovery may fail before the clone has written HEAD.
    let git_dir = if checkout { dir.join(".git") } else { dir.clone() };
    let paths = ned_git::RepoPaths {
        worktree: dir.clone(),
        common_dir: git_dir.clone(),
        git_dir,
    };
    let before = paths.lock_snapshot(&core.services().cpu).await;
    let mut result = job.monitor(core, git_in(core, inv, &cwd, &git)).await;
    if let Err(GitError::Stopped { locks, .. }) = &mut result {
        *locks = paths.leftover_locks(&core.services().cpu, before).await;
    }
    let closing = core.update(|cx| job.finish(cx, result.as_ref(), None))?;
    result.map_err(|err| {
        crate::process_buffer::job_error(&err, closing, |err| sections::git_error(err.clone()))
    })?;
    // A bare repository or a mirror has no work tree, so no status to show.
    if !checkout {
        return Ok(());
    }
    let repo = repo_at(core, &dir).await?;
    if push_default {
        run_git(
            core,
            &repo,
            Classes::CONFIG,
            &["config", "remote.pushDefault", &remote],
        )
        .await?;
    }
    if defer_checkout {
        // The template may already select directories. Clone --sparse replaces those patterns.
        let classes = Classes::CONFIG | Classes::INDEX | Classes::WORKTREE;
        run_git(core, &repo, classes, &["sparse-checkout", "init", "--cone"]).await?;
        let current = repo
            .live_rows(Scopes::HEAD, &inv.cancel)
            .await
            .map_err(sections::git_error)?;
        if !current.head.unborn {
            run_git(core, &repo, classes, &["checkout"]).await?;
        }
    }
    core.update(|cx| job.record_in(cx.editor(), &repo))?;
    status::open_status(core.clone(), repo, false).await.map(drop)
}

async fn clone(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    menus::open(&core, &inv, MENU).await
}

async fn clone_shallow(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let given = arg_value(&args_of(&core, &inv, MENU)?, "--depth=").is_some();
    let first = if given {
        Vec::new()
    } else {
        vec!["--depth=1".to_owned()]
    };
    clone_with(&core, &inv, first).await
}

async fn clone_shallow_since(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let date = read_text(&core, &inv, "Exclude commits before: ", "", None).await?;
    clone_with(&core, &inv, vec![format!("--shallow-since={}", date.trim())]).await
}

async fn clone_shallow_exclude(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let point = crate::point::AtPoint::read(&core, &inv)?;
    let exclude = menus::read_literal(
        &core,
        &inv,
        "Exclude commits reachable from: ",
        point.revision().map(Into::into),
        None,
    )
    .await?;
    clone_with(&core, &inv, vec![format!("--shallow-exclude={}", exclude.trim())]).await
}

async fn init(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let dir = read_path(&core, &inv, "Create repository in: ", false, true).await?;
    let vfs = Arc::clone(&core.services().vfs);
    // Even a new directory can be inside an existing worktree.
    let mut existing = dir.clone();
    while vfs.stat(&existing).await.is_err() {
        existing = ned_platform::fs::ssh::parent(&existing)
            .ok_or_else(|| CmdError::user(format!("No directory above {}", dir.display())))?;
    }
    let target = git_path(&existing, &dir)?;
    let runner = core.update(sections::service)?.runner(&existing);
    let top = GitInvocation::read(["rev-parse", "--show-toplevel"]);
    let toplevel = runner
        .run(&top, inv.cancel.clone())
        .await
        .map_err(sections::git_error)?;
    let toplevel = toplevel
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&toplevel.stdout).trim()));
    if let Some(toplevel) = toplevel {
        let question = if toplevel == Path::new(&target) {
            format!("Reinitialize existing repository {}? ", dir.display())
        } else {
            format!(
                "{} is a repository.  Create another in {}? ",
                toplevel.display(),
                dir.display()
            )
        };
        if !confirm(&core, &inv, &question).await? {
            return Err(CmdError::user("Abort"));
        }
    }
    let argv = ["init".into(), target];
    let git = GitInvocation::new(Classes::REFS | Classes::CONFIG, argv).new_session();
    git_in(&core, &inv, &existing, &git)
        .await
        .map_err(sections::git_error)?;
    let repo = repo_at(&core, &dir).await?;
    status::open_status(core, repo, false).await.map(drop)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[
            (
                "git.init",
                "Create a repository (git init) in a directory read and show its status.",
                |c, i, a| Box::pin(init(c, i, a)),
            ),
            (
                "git.clone",
                "Show the clone menu: clone a repository, whole, shallow, sparse, bare or as a mirror.",
                |c, i, a| Box::pin(clone(c, i, a)),
            ),
            (
                "git.clone_regular",
                "Clone a repository and show its status.",
                |c, i, _| Box::pin(async move { clone_with(&c, &i, Vec::new()).await }),
            ),
            (
                "git.clone_shallow",
                "Clone a repository's last commits: as many as the clone menu's `--depth=` says, one by \
                 default.",
                |c, i, a| Box::pin(clone_shallow(c, i, a)),
            ),
            (
                "git.clone_shallow_since",
                "Clone a repository without the commits before a date.",
                |c, i, a| Box::pin(clone_shallow_since(c, i, a)),
            ),
            (
                "git.clone_shallow_exclude",
                "Clone a repository without the commits reachable from a branch or tag. The revision \
                 defaults to the ref or commit at point.",
                |c, i, a| Box::pin(clone_shallow_exclude(c, i, a)),
            ),
            (
                "git.clone_sparse",
                "Clone a repository with a cone sparse checkout of its branch.",
                |c, i, _| Box::pin(async move { clone_with(&c, &i, vec!["--sparse".to_owned()]).await }),
            ),
            (
                "git.clone_bare",
                "Clone a repository as a bare repository.",
                |c, i, _| Box::pin(async move { clone_with(&c, &i, vec!["--bare".to_owned()]).await }),
            ),
            (
                "git.clone_mirror",
                "Clone a repository as a mirror.",
                |c, i, _| Box::pin(async move { clone_with(&c, &i, vec!["--mirror".to_owned()]).await }),
            ),
        ],
    )
}
