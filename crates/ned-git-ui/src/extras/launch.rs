// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use ned_base::{CancelToken, CpuPool, Prio};
use ned_core::command::Args;
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::class::Classes;
use ned_git::{NetworkOp, RepoHandle, Scopes};
use ned_platform::fs::ssh;
use ned_proc::{ChildContext, Owner, find_program};

use crate::menus::{args_of, read_git_bytes, read_git_bytes_with_cancel, repository};
use crate::remote;
use crate::sections;

/// The leading space rules out a remote name, so a long merge cannot block a fetch.
const MERGETOOL_LANE: &str = " mergetool";

const MERGETOOL_MENU: &str = "git.mergetool";

/// Windows may spell `PATH` as `Path`.
pub(crate) fn child_var(core: &AsyncCx, context: ChildContext, name: &str) -> Option<OsString> {
    ned_platform::env::var(&core.services().env.build(context, &[]), name).map(OsStr::to_owned)
}

/// Git searches its exec path before `PATH` for `git-<name>`.
async fn exec_path(repo: &RepoHandle, cancel: &CancelToken) -> Option<PathBuf> {
    cancel.check().ok()?;
    let read = GitInvocation::read(["--exec-path"]);
    let out = repo.run(read, cancel.clone()).await.ok()?;
    let path = out.complete_stdout("--exec-path").ok()?;
    let path = PathBuf::from(String::from_utf8_lossy(&path).trim());
    (!path.as_os_str().is_empty()).then_some(path)
}

pub(crate) async fn have_tool(
    core: &AsyncCx,
    repo: &RepoHandle,
    program: &str,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    let _search = core.keep_interruptible(cancel);
    let path = tool_dirs(
        exec_path(repo, cancel).await,
        child_var(core, ChildContext::Git, "PATH"),
    );
    cancel.check()?;
    if path.is_none() {
        return Ok(false);
    }
    let dir = repo.paths().worktree.clone();
    finds_program(&core.services().cpu, program.into(), path, dir, cancel).await
}

/// A missing search path must not introduce an empty entry.
fn tool_dirs(exec_path: Option<PathBuf>, path: Option<OsString>) -> Option<OsString> {
    let path = path.filter(|path| !path.is_empty());
    let dirs: Vec<PathBuf> = exec_path
        .into_iter()
        .chain(path.iter().flat_map(std::env::split_paths))
        .collect();
    if dirs.is_empty() {
        return None;
    }
    std::env::join_paths(dirs).ok().or(path)
}

/// Any directory on `PATH` may be on a slow disk.
#[expect(clippy::disallowed_methods, reason = "searches on the I/O pool")]
async fn finds_program(
    cpu: &CpuPool,
    program: OsString,
    path: Option<OsString>,
    dir: PathBuf,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    let found = cpu
        .run(Prio::Io, cancel.clone(), move |_| {
            find_program(&program, path.as_deref(), &dir).is_ok()
        })
        .await?;
    cancel.check()?;
    Ok(found)
}

async fn launch(
    cpu: &CpuPool,
    jobs: &ned_proc::Jobs,
    dir: PathBuf,
    program: &str,
    args: &[&str],
    cancel: &CancelToken,
) -> CmdResult {
    // The detached launcher checks the program on the host.
    if !ssh::is_remote(&dir) {
        let path = jobs.search_path(ChildContext::Git);
        let executable = jobs.program(OsStr::new(program));
        if !finds_program(cpu, executable, path, dir.clone(), cancel).await? {
            return Err(CmdError::user(format!("Cannot find {program} on PATH")));
        }
    }
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    cancel.check()?;
    jobs.launch_detached(
        OsStr::new(program),
        &args,
        dir,
        ChildContext::Git,
        Owner::Feature("git"),
    )
    .await
    .map_err(|err| CmdError::user(format!("Cannot run {program}: {err}")))
}

pub(super) async fn gitk(core: &AsyncCx, inv: &Invocation, args: &[&str]) -> CmdResult {
    let _search = core.keep_interruptible(&inv.cancel);
    let repo = repository(core, inv).await?;
    repo.require_trust(&inv.cancel)
        .await
        .map_err(sections::git_error)?;
    let services = core.services();
    launch(
        &services.cpu,
        &services.jobs,
        repo.paths().worktree.clone(),
        "gitk",
        args,
        &inv.cancel,
    )
    .await
}

pub(super) async fn run_git_gui(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let _search = core.keep_interruptible(&inv.cancel);
    let repo = repository(&core, &inv).await?;
    repo.require_trust(&inv.cancel)
        .await
        .map_err(sections::git_error)?;
    let top = repo.paths().worktree.clone();
    let services = core.services();
    let missing = if ssh::is_remote(&top) {
        // Ask the host's Git to search its exec directory and PATH before stderr goes away.
        let commands =
            read_git_bytes_with_cancel(&repo, &["--list-cmds=main,others"], inv.cancel.clone()).await?;
        !commands.split(|&b| b == b'\n').any(|name| name == b"gui")
    } else if let Some(exec_path) = exec_path(&repo, &inv.cancel).await {
        let path = tool_dirs(Some(exec_path), child_var(&core, ChildContext::Git, "PATH"));
        path.is_some()
            && !finds_program(&services.cpu, "git-gui".into(), path, top.clone(), &inv.cancel).await?
    } else {
        // Without Git's exec path, a PATH search alone could miss git-gui.
        false
    };
    if missing {
        return Err(CmdError::user("Cannot find git-gui: git has no gui command"));
    }
    launch(&services.cpu, &services.jobs, top, "git", &["gui"], &inv.cancel).await
}

async fn unmerged_files(repo: &RepoHandle) -> Result<Vec<RepoPath>, CmdError> {
    let out = read_git_bytes(repo, &["diff", "-z", "--name-only", "--diff-filter=U"]).await?;
    let mut files: Vec<_> = out
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(RepoPath::from_bytes)
        .collect();
    files.dedup();
    Ok(files)
}

pub(super) async fn mergetool(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let files = unmerged_files(&repo).await?;
    if files.is_empty() {
        return Err(CmdError::user("There are no unmerged files"));
    }
    let default = crate::point::AtPoint::read(&core, &inv)?.relative_file(&repo.paths().worktree);
    let file = crate::pickers::choose_file(&core, &inv, "Resolve", files, default.as_ref()).await?;
    let mut argv: Vec<OsString> = vec!["mergetool".into(), "--gui".into(), "--no-prompt".into()];
    argv.extend(
        args_of(&core, &inv, MERGETOOL_MENU)?
            .into_iter()
            .map(OsString::from),
    );
    argv.push("--".into());
    argv.push(file.to_os_string());
    // Leave the Write lane free. Its lock retry covers the tool's `git add`.
    let op = NetworkOp::raw(MERGETOOL_LANE, Classes::NETWORK, argv);
    let ran = remote::network(&core, &inv, &repo, op).await;
    core.update(|_| sections::rescan(&repo, Scopes::STATUS_BUFFER))?;
    ran
}

#[test]
#[allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "private launcher scripts and child environment"
)]
fn detached_git_tools_do_not_inherit_another_repository() {
    use ned_platform::test_tools::{Scratch, set_mode, unix_only};
    use std::sync::Arc;
    if !unix_only("the gitk and git-gui stand-ins are executable shell scripts") {
        return;
    }
    let dir = Scratch::new("git-launch").expect("scratch");
    for name in ["gitk", "git-gui"] {
        let script = dir.join(name);
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s %s\\n' \"$GIT_DIR\" \"$GIT_INDEX_FILE\" > {name}.env\n"),
        )
        .expect("stub");
        set_mode(&script, 0o755).expect("executable");
    }
    // Only the configured executable can run `git gui`.
    let git = find_program(OsStr::new("git"), std::env::var_os("PATH").as_deref(), &dir).expect("git");
    let mut vars: Vec<_> = std::env::vars_os().filter(|(name, _)| name != "PATH").collect();
    vars.extend([
        ("PATH".into(), dir.as_os_str().to_owned()),
        ("GIT_EXEC_PATH".into(), dir.as_os_str().to_owned()),
        ("GIT_DIR".into(), "other/.git".into()),
        ("GIT_INDEX_FILE".into(), "other/index".into()),
    ]);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let env = Arc::new(ned_proc::EnvPolicy::new(vars));
    env.set_program("git", Some(git.into_os_string()));
    let jobs = ned_proc::Jobs::start(rt.handle().clone(), env).expect("jobs");
    let cpu = CpuPool::new(ned_base::PoolConfig::small());
    rt.block_on(async {
        for (program, args, output) in [
            ("gitk", &[][..], "gitk.env"),
            ("git", &["gui"][..], "git-gui.env"),
        ] {
            launch(
                &cpu,
                &jobs,
                dir.to_path_buf(),
                program,
                args,
                &CancelToken::never(),
            )
            .await
            .expect("launch");
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Ok(vars) = std::fs::read_to_string(dir.join(output))
                        && vars.ends_with('\n')
                    {
                        assert!(!vars.contains("other/"), "{output}: {vars}");
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the detached tool reported its environment");
        }
    });
}

#[test]
#[allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a private launcher script; the test holds a pool worker"
)]
fn an_interrupted_launch_waits_for_no_disk_and_starts_nothing() {
    use ned_platform::test_tools::{Scratch, set_mode, unix_only};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;
    if !unix_only("the gitk stand-in is an executable shell script") {
        return;
    }
    let dir = Scratch::new("git-launch-interrupted").expect("scratch");
    let (gitk, started) = (dir.join("gitk"), dir.join("started"));
    std::fs::write(&gitk, "#!/bin/sh\n: > started\n").expect("stub");
    set_mode(&gitk, 0o755).expect("executable");
    let mut vars: Vec<_> = std::env::vars_os().filter(|(name, _)| name != "PATH").collect();
    vars.push(("PATH".into(), dir.as_os_str().to_owned()));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let env = Arc::new(ned_proc::EnvPolicy::new(vars));
    let jobs = ned_proc::Jobs::start(rt.handle().clone(), env).expect("jobs");
    let cpu = CpuPool::new(ned_base::PoolConfig {
        io_workers: 1,
        ..ned_base::PoolConfig::small()
    });
    let interrupted = |ended: CmdResult| assert!(matches!(ended, Err(CmdError::Cancelled)), "{ended:?}");
    rt.block_on(async {
        let (release, held) = mpsc::channel::<()>();
        let holding = cpu.run(Prio::Io, CancelToken::never(), move |_| {
            let _ = held.recv();
        });
        let cancel = CancelToken::detached();
        let launched = launch(&cpu, &jobs, dir.to_path_buf(), "gitk", &[], &cancel);
        let mut launched = std::pin::pin!(launched);
        assert!(futures_util::poll!(launched.as_mut()).is_pending());
        cancel.cancel();
        let ended = tokio::time::timeout(Duration::from_secs(10), launched).await;
        interrupted(ended.expect("the interrupt ends the wait for the disk"));

        // Let the worker finish the second lookup before the caller polls it again.
        let cancel = CancelToken::detached();
        let launched = launch(&cpu, &jobs, dir.to_path_buf(), "gitk", &[], &cancel);
        let mut launched = std::pin::pin!(launched);
        assert!(futures_util::poll!(launched.as_mut()).is_pending());
        drop(release);
        holding.await.expect("the worker is free again");
        cpu.run(Prio::Io, CancelToken::never(), |_| ())
            .await
            .expect("lookup finished");
        cancel.cancel();
        interrupted(launched.await);

        assert!(!started.exists());
        launch(&cpu, &jobs, dir.to_path_buf(), "gitk", &[], &CancelToken::never())
            .await
            .expect("launch");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the detached tool started");
    });
}

#[test]
fn git_tool_dirs_add_no_empty_directory() {
    let dirs = |exec: Option<&str>, path: &str| {
        tool_dirs(exec.map(PathBuf::from), Some(OsString::from(path)))
            .map(|joined| std::env::split_paths(&joined).collect::<Vec<_>>())
    };
    let sep = if ned_platform::RUNNING_ON_WINDOWS {
        ";"
    } else {
        ":"
    };
    let x = PathBuf::from("x");
    let a = PathBuf::from("a");
    assert_eq!(dirs(None, ""), None, "git named no exec path and PATH is empty");
    assert_eq!(dirs(None, "a"), Some(vec![a.clone()]), "no exec path: PATH alone");
    assert_eq!(
        dirs(Some("x"), ""),
        Some(vec![x.clone()]),
        "an empty PATH adds nothing"
    );
    let path = format!("a{sep}{sep}b");
    assert_eq!(
        dirs(Some("x"), &path),
        Some(vec![x, a, PathBuf::new(), PathBuf::from("b")]),
        "PATH's own entries stay as git reads them"
    );
}
