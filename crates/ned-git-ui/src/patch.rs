// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Creating and applying patches and mailboxes.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::CancelToken;
use ned_core::command::{Args, StaticPlace};
use ned_core::files::save;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::SectionState;
use ned_core::{AsyncCx, CmdError, CmdResult, Editor, Invocation};
use ned_git::RepoHandle;
use ned_git::cli::Invocation as GitInvocation;
use ned_git::diff_model::DiffSource;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::class::Classes;
use ned_platform::fs::{Expect, FileKind, if_present};
use tokio_util::bytes::Bytes;

use crate::diff_buffer::DIFF_MODE;
use crate::menus::{self, args_of, from_menu, read_config, read_git, repository, run_git};
use crate::revision::REVISION_MODE;
use crate::sections::{self, Change, SectionKind, What};
use crate::suffixes::{active_region, read_path, read_remote, region_lines, region_newest_first, register};
use crate::{marks, rebase, revision, safety, status};

const CREATE_MENU: &str = "git.patch_create";

const APPLY_MENU: &str = "git.patch_apply";

const AM_MENU: &str = "git.am";

const AM: Classes = Classes::INDEX
    .union(Classes::WORKTREE)
    .union(Classes::REFS)
    .union(Classes::SEQUENCER);

/// A bare revision means "since this commit" to `format-patch`. A root has no `REV^`.
fn patch_range(read: &str, root: bool) -> Vec<String> {
    if read.contains("..") {
        vec![read.to_owned()]
    } else if root {
        vec!["--root".to_owned(), read.to_owned()]
    } else {
        vec![format!("{read}^..{read}")]
    }
}

/// A filtered log can hide commits between selected rows. Give format-patch the exact list, newest
/// first since it reverses the walk. `--root` keeps a single selection from meaning "since this commit".
async fn patch_selection(repo: &RepoHandle, region: &[Arc<str>]) -> Result<Vec<String>, CmdError> {
    let mut args = vec![
        "rev-list",
        "--no-walk=unsorted",
        "--no-merges",
        "--parents",
        "--end-of-options",
    ];
    args.extend(region.iter().map(|rev| rev.as_ref()));
    args.push("--");
    let rows = read_git(repo, &args).await?;
    if rows.lines().count() != region.len() {
        return Err(CmdError::user(
            "Select distinct commits without merges for a patch series",
        ));
    }
    // Keep a mail for every selected commit, even one with an empty diff.
    let mut selected = vec![
        "--no-walk=unsorted".to_owned(),
        "--root".to_owned(),
        "--always".to_owned(),
    ];
    for line in rows.lines() {
        let oid = match line.split_once(' ') {
            Some((oid, _)) => oid,
            None => {
                // A shallow boundary looks like a root. Do not export its whole tree as a patch.
                rebase::first_parent(repo, line, line).await?;
                line
            }
        };
        selected.push(oid.to_owned());
    }
    Ok(selected)
}

/// Treat an unreadable parent as an error so a range can't widen to the whole history.
async fn is_root(repo: &RepoHandle, rev: &str) -> Result<bool, CmdError> {
    let oid = safety::chosen_commit(repo, rev).await?;
    Ok(rebase::first_parent(repo, &oid, rev).await?.is_none())
}

async fn patch_create(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    if !from_menu(&inv, CREATE_MENU) {
        return menus::open(&core, &inv, CREATE_MENU).await;
    }
    let repo = repository(&core, &inv).await?;
    let args = args_of(&core, &inv, CREATE_MENU)?;
    let region = core.update(|cx| region_newest_first(cx, &inv, revision::is_commit))?;
    let range = if region.is_empty() {
        let prompt = "Create patches for range or commit: ";
        let read = revision::read_rev(&core, &inv, &repo, prompt, None).await?;
        let root = !read.contains("..") && is_root(&repo, &read).await?;
        patch_range(&read, root)
    } else {
        safety::checking(&core, &inv, patch_selection(&repo, &region)).await?
    };
    let top = &repo.paths().worktree;
    let mut argv = vec!["format-patch".to_owned()];
    argv.extend(range);
    let given = argv.len();
    let (options, files) = ned_core::menu::spec::split_files(&args);
    argv.extend_from_slice(options);
    crate::suffixes::directory_args(top, &mut argv[given..], &["--output-directory="])?;
    argv.push("--".to_owned());
    let mut argv: Vec<_> = argv.into_iter().map(std::ffi::OsString::from).collect();
    argv.extend(menus::file_operands(files));
    let result = run_git(&core, &repo, Classes::WORKTREE, &argv).await?;
    if !options.iter().any(|a| a == "--cover-letter") {
        return Ok(());
    }
    // Git prints the cover first, with the configured directory, reroll prefix and suffix.
    let Some(end) = result.output.stdout.iter().position(|&b| b == b'\n') else {
        return Ok(());
    };
    let name = &result.output.stdout[..end];
    let path = RepoPath::from_bytes(name.strip_suffix(b"\r").unwrap_or(name)).relative_in(top);
    let letter = ned_core::files::visit::resolve_in_text(top, &path);
    ned_core::files::visit::find(&core, inv.view, &letter, &inv.cancel)
        .await
        .map(drop)
}

fn apply_classes(args: &[String]) -> Classes {
    if args.iter().any(|a| a == "--cached") {
        Classes::INDEX
    } else if args.iter().any(|a| a == "--index" || a == "--3way") {
        Classes::INDEX | Classes::WORKTREE
    } else {
        Classes::WORKTREE
    }
}

/// The patch or mailbox must be readable by Git on the worktree's host.
fn patch_args(top: &Path, command: &str, options: &[String], file: &Path) -> Result<Vec<OsString>, CmdError> {
    let mut args = vec![OsString::from(command)];
    args.extend(options.iter().map(OsString::from));
    if command == "apply" {
        args.push("--".into());
    }
    args.push(crate::suffixes::git_path(top, file)?);
    Ok(args)
}

async fn patch_apply(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    if !from_menu(&inv, APPLY_MENU) {
        return menus::open(&core, &inv, APPLY_MENU).await;
    }
    let repo = repository(&core, &inv).await?;
    let args = args_of(&core, &inv, APPLY_MENU)?;
    let file = read_path(&core, &inv, "Apply patch: ", true, false).await?;
    let argv = patch_args(&repo.paths().worktree, "apply", &args, &file)?;
    run_git(&core, &repo, apply_classes(&args), &argv).await.map(drop)
}

pub(crate) fn shown_source(ed: &Editor, inv: &Invocation) -> Option<DiffSource> {
    let b = ed.views.get(inv.view)?.buffer;
    let buffer = ed.buffers.get(b)?;
    // The revision mode derives from the diff mode, so a revision's diff saves too.
    let diffs = [DIFF_MODE, REVISION_MODE].map(|m| ned_core::mode::named(ed, m));
    if !diffs.contains(&Some(buffer.major)) {
        return None;
    }
    let state = buffer.ext.get::<SectionState>()?;
    if let Some(model) = crate::diff_buffer::shown_model(ed, b) {
        return Some(model.source().clone());
    }
    state.table().iter().find_map(|(node, _)| {
        let item = buffer.items.get(state.item_of(node)?)?;
        match What::of(item)? {
            What::File { change, .. } | What::Hunk { change, .. } => Some(match change {
                Change::Staged => DiffSource::Staged,
                Change::Unstaged | Change::Untracked => DiffSource::Unstaged,
            }),
            _ => None,
        }
    })
}

/// Keep the displayed files and revisions, but use the files' original lines so the patch applies.
fn patch_argv(source: &DiffSource, configured: Option<u32>) -> Vec<OsString> {
    let mut argv = match source {
        DiffSource::Unstaged => vec!["diff".into(), "--".into()],
        DiffSource::Staged => vec!["diff".into(), "--cached".into(), "--".into()],
        DiffSource::Query { args, .. } => args.to_vec(),
    };
    ned_git::cli::args::plain_diffs(&mut argv);
    let mut paths = false;
    argv.retain(|arg| {
        paths |= arg == "--";
        paths
            || !matches!(
                arg.to_str(),
                Some(
                    "-w" | "-b"
                        | "--ignore-all-space"
                        | "--ignore-space-change"
                        | "--ignore-space-at-eol"
                        | "--ignore-cr-at-eol"
                        | "--ignore-blank-lines"
                )
            )
    });
    let at = argv.iter().position(|arg| arg == "--").unwrap_or(argv.len());
    // Plain apply rejects an interior hunk without context, including one from diff.context=0.
    let context = crate::extras::diff_context(&argv);
    if context.is_none_or(|n| n == 0) {
        let lines = context.or(configured).filter(|&n| n > 0).unwrap_or(3);
        argv.insert(at, format!("--unified={lines}").into());
    }
    argv.insert(at, "--binary".into());
    argv
}

async fn patch_save(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let source = core
        .read(|r| shown_source(r.editor(), &inv))?
        .ok_or_else(|| CmdError::user("Only diff and revision buffers can be saved as patches"))?;
    let shown = core.read(|r| menus::pressed_context(r.editor(), &inv))?;
    let repo = repository(&core, &inv).await?;
    // The patch menu already read Git's settings. Direct commands can read them during the prompt.
    let configured = async {
        if let DiffSource::Query { args, .. } = &source
            && crate::extras::diff_context(args).is_some()
        {
            return Ok::<_, CmdError>(None);
        }
        let lines = |cfg: &menus::RepoConfig| cfg.get("diff.context")?.parse::<u32>().ok();
        Ok(match shown {
            Some(ctx) => lines(&ctx.config),
            None => read_config(&repo).await.ok().as_ref().and_then(lines),
        })
    };
    let path = read_path(&core, &inv, "Write patch file: ", false, false);
    let (file, configured) = futures_util::try_join!(path, configured)?;
    // The destination can be outside the worktree, even on a different host.
    let vfs = &core.services().vfs;
    let name = ned_platform::path::shown(&file);
    let cannot_write = |err: std::io::Error| CmdError::user(format!("Cannot write {name}: {err}"));
    let before = if_present(vfs.lstat(&file).await).map_err(cannot_write)?;
    let mut request = save::request(&core, Expect::of(before.as_ref()))?;
    request.no_follow = true;
    if let Some(stat) = &before {
        if stat.kind != FileKind::File {
            return Err(CmdError::user(format!("{name} exists and is not a regular file")));
        }
        let read = ned_core::files::sync::fingerprint_of(&core, &file);
        let hash = ned_core::command::cancellable(&inv.cancel, read)
            .await?
            .map_err(cannot_write)?;
        request.expected_hash = Some(hash);
        if !menus::confirm(&core, &inv, &format!("{name} exists; replace it? ")).await? {
            return Err(CmdError::user("Abort"));
        }
    }
    let read = GitInvocation::read(patch_argv(&source, configured)).limit(ned_git::cli::BULK_LIMIT);
    let diff = repo
        .run(read, inv.cancel.clone())
        .await
        .and_then(|out| out.complete_stdout("diff"))
        .map_err(sections::git_error)?;
    inv.cancel.check()?;
    let turn = save::write_turn(&core, &file, before.as_ref(), &inv.cancel).await?;
    if let Some(stat) = before
        && vfs.lstat(&file).await.map_err(cannot_write)? != stat
    {
        return Err(cannot_write(ned_platform::fs::ChangedOnDisk.into()));
    }
    inv.cancel.check()?;
    save::write_in_turn(&core, &file, turn, diff, request)
        .await
        .map_err(cannot_write)?;
    core.update(|cx| sections::request_renders(cx.editor(), &repo))?;
    Ok(())
}

async fn request_pull(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let remote = read_remote(&core, &inv, &repo, "Remote").await?;
    let config = read_config(&repo).await?;
    let url = config
        .get(&format!("remote.{remote}.url"))
        .ok_or_else(|| CmdError::user(format!("Remote {remote} has no url")))?
        .to_owned();
    let upstream = read_git(&repo, &["rev-parse", "--abbrev-ref", "@{upstream}"])
        .await
        .ok()
        .map(|u| u.trim().to_owned())
        .filter(|u| !u.is_empty());
    let start = revision::read_rev(&core, &inv, &repo, "Start: ", upstream.as_deref()).await?;
    let end = revision::read_rev(&core, &inv, &repo, "End: ", None).await?;
    let op = ned_git::NetworkOp::request_pull(&remote, &start, &url, &end);
    let ran = crate::remote::network_outcome(&core, &inv, &repo, op)
        .await?
        .output;
    let message = String::from_utf8_lossy(&ran.stdout).into_owned();
    let warning = String::from_utf8_lossy(&ran.stderr).trim().to_owned();
    if message.trim().is_empty() {
        ran.checked("request-pull").map_err(sections::git_error)?;
        return Err(CmdError::user("git request-pull printed no message"));
    }
    let name = format!("request-pull: {}", status::repo_name(&repo));
    let dir = repo.paths().worktree.clone();
    core.update(|cx| {
        sections::show_report(cx, &name, &dir, &message, true)?;
        if !warning.is_empty() {
            cx.editor().message(warning);
        }
        Ok(())
    })?
}

fn selected_files(cx: &mut ned_core::Cx<'_>, inv: &Invocation, top: &Path) -> (Vec<PathBuf>, Vec<u64>) {
    let ed = cx.editor();
    let b = inv.buffer;
    ed.flush(b);
    let Some(buffer) = ed.buffers.get(b) else {
        return Default::default();
    };
    let file_at = |pos| {
        let value = sections::value_at(ed, b, pos).filter(|v| v.kind == SectionKind::File)?;
        Some(sections::file_in(top, &value.file?))
    };
    let (files, ids): (Vec<_>, Vec<_>) = marks::marked(ed, b)
        .into_iter()
        .filter_map(|key| {
            let file = file_at(buffer.items.range(key)?.start)?;
            Some((file, sections::identity(buffer, key)?))
        })
        .unzip();
    if !files.is_empty() {
        return (files, ids);
    }
    let Some((_, region)) = active_region(ed, inv).filter(|(id, _)| *id == b) else {
        return Default::default();
    };
    let text = buffer.text();
    let (first, last) = region_lines(text, &region);
    let mut files: Vec<_> = (first..=last)
        .filter_map(|line| file_at(text.line_range(line).start))
        .collect();
    files.dedup();
    (files, Vec::new())
}

async fn am_apply_patches(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let top = repo.paths().worktree.clone();
    let (mut files, ids) = core.update(|cx| selected_files(cx, &inv, &top))?;
    if files.is_empty() {
        files.push(read_path(&core, &inv, "Apply patch: ", true, false).await?);
    }
    let mut argv = vec!["am".to_owned()];
    argv.extend(args_of(&core, &inv, AM_MENU)?);
    let op = crate::process_buffer::GitRun::Mail(GitInvocation::new(AM, argv), files, inv.cancel.clone());
    crate::process_buffer::run(&core, &repo, op).await?;
    if !ids.is_empty() {
        core.update(|cx| {
            if let Some(buffer) = cx.editor().buffers.get_mut(inv.buffer) {
                marks::unmark_ids(buffer, &ids);
            }
        })?;
    }
    Ok(())
}

/// Joins the files into one mailbox so `git am --abort` and `git am --continue` cover the whole series.
/// Limit each read to the remaining space in case files grow. Count added envelopes and newlines too.
pub(super) async fn mailbox(
    vfs: &dyn ned_platform::fs::Vfs,
    files: &[PathBuf],
    limit: usize,
    cancel: &CancelToken,
) -> Result<Bytes, ned_git::GitError> {
    const ENVELOPE: &[u8] = b"From nobody Mon Sep 17 00:00:00 2001\n";
    let too_large =
        || ned_git::GitError::Repository(format!("Patch series exceeds {} MiB", limit >> 20).into());
    let mut mailbox = Vec::new();
    for path in files {
        let remaining = limit - mailbox.len();
        let mail = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ned_git::GitError::Cancelled),
            read = vfs.read_max(path, remaining as u64) => read.map_err(|err| {
                if err.kind() == std::io::ErrorKind::FileTooLarge {
                    too_large()
                } else {
                    ned_git::GitError::Repository(format!("Cannot read {}: {err}", path.display()).into())
                }
            })?,
        };
        if mail.is_empty() {
            return Err(ned_git::GitError::Repository(
                format!("Empty patch: {}", path.display()).into(),
            ));
        }
        let envelope = !mail.starts_with(b"From ");
        let newline = !mail.ends_with(b"\n");
        if mail.len() + usize::from(envelope) * ENVELOPE.len() + usize::from(newline) > remaining {
            return Err(too_large());
        }
        if files.len() == 1 && !envelope && !newline {
            return Ok(mail);
        }
        if envelope {
            mailbox.extend_from_slice(ENVELOPE);
        }
        mailbox.extend_from_slice(&mail);
        if newline {
            mailbox.push(b'\n');
        }
    }
    Ok(mailbox.into())
}

async fn am_apply_maildir(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let maildir = read_path(&core, &inv, "Apply mbox or Maildir: ", true, false).await?;
    let args = args_of(&core, &inv, AM_MENU)?;
    let argv = patch_args(&repo.paths().worktree, "am", &args, &maildir)?;
    run_git(&core, &repo, AM, &argv).await.map(drop)
}

async fn am_stopped(core: &AsyncCx, repo: &RepoHandle) -> bool {
    let vfs = Arc::clone(&core.services().vfs);
    let applying = repo.paths().git_dir.join("rebase-apply").join("applying");
    vfs.stat(&applying).await.is_ok()
}

async fn stopped_repo(core: &AsyncCx, inv: &Invocation) -> Result<RepoHandle, CmdError> {
    let repo = repository(core, inv).await?;
    if !am_stopped(core, &repo).await {
        return Err(CmdError::user("Not applying any patches"));
    }
    Ok(repo)
}

async fn am_continue(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = stopped_repo(&core, &inv).await?;
    run_git(&core, &repo, AM, &["am", "--continue"]).await.map(drop)
}

async fn am_skip(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = stopped_repo(&core, &inv).await?;
    run_git(&core, &repo, AM, &["am", "--skip"]).await.map(drop)
}

async fn am_abort(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = stopped_repo(&core, &inv).await?;
    let plan = safety::Plan::to_abort(&core, &repo, "ORIG_HEAD")
        .await?
        .sequence(Some(ned_git::parse::sequencer::SequenceKind::Am));
    if !menus::confirm(&core, &inv, "Abort this patch series? ").await? {
        return Err(CmdError::user("Abort"));
    }
    safety::run_git_if(&core, &repo, AM, &["am", "--abort"], plan)
        .await
        .map(drop)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[
            (
                "git.patch",
                "Show the patch menu: create, apply and save patches, request a pull.",
                |c, i, _| Box::pin(async move { menus::open(&c, &i, "git.patch").await }),
            ),
            (
                "git.am",
                "Show the menu of applying patch mails (git am).",
                |c, i, _| Box::pin(async move { menus::open(&c, &i, AM_MENU).await }),
            ),
            (
                "git.patch_create",
                "Write the patches of a range or commit (git format-patch); outside its menu, show the menu. The \
             revision defaults to the ref or commit at point.",
                |c, i, a| Box::pin(patch_create(c, i, a)),
            ),
            (
                "git.patch_apply",
                "Apply a patch file (git apply); outside its menu, show the menu. The file defaults to the file at point.",
                |c, i, a| Box::pin(patch_apply(c, i, a)),
            ),
        ],
    )?;
    crate::suffixes::register_in(
        reg,
        StaticPlace::Modes(&["git-diff", "git-revision"]),
        &[(
            "git.patch_save",
            "In a diff buffer or a revision buffer (`git.diff_dwim`, `git.show_commit`): write its diff \
                 to a patch file.",
            |c, i, a| Box::pin(patch_save(c, i, a)),
        )],
    )?;
    register(
        reg,
        &[
            (
                "git.request_pull",
                "Show the message asking a remote's maintainers to pull from a range (git request-pull). The \
             remote and revision prompts default to the remote, ref or commit at point.",
                |c, i, a| Box::pin(request_pull(c, i, a)),
            ),
            (
                "git.am_apply_patches",
                "Apply patch files as commits (git am). The file defaults to the file at point.",
                |c, i, a| Box::pin(am_apply_patches(c, i, a)),
            ),
            (
                "git.am_apply_maildir",
                "Apply the patches of an mbox or Maildir as commits (git am). The file defaults to the file at point.",
                |c, i, a| Box::pin(am_apply_maildir(c, i, a)),
            ),
            (
                "git.am_continue",
                "Continue applying patches after resolving the stopped one.",
                |c, i, a| Box::pin(am_continue(c, i, a)),
            ),
            ("git.am_skip", "Skip the patch git am stopped at.", |c, i, a| {
                Box::pin(am_skip(c, i, a))
            }),
            (
                "git.am_abort",
                "Abort applying patches, discarding what the am changed.",
                |c, i, a| Box::pin(am_abort(c, i, a)),
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_reads_patches_and_mail_on_the_repository_host() {
        let top = Path::new("/ssh:h:/repo");
        let file = Path::new("/ssh:h:/in/a patch");
        assert_eq!(
            patch_args(top, "apply", &["--index".into()], file).unwrap(),
            ["apply", "--index", "--", "/in/a patch"]
        );
        assert_eq!(patch_args(top, "am", &[], file).unwrap(), ["am", "/in/a patch"]);
        assert!(patch_args(top, "am", &[], Path::new("/ssh:g:/mail")).is_err());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test thread writes the mail and holds the only I/O worker until cancellation"
    )]
    fn mail_preparation_bounds_the_series_and_cancels_a_pending_read() {
        use ned_base::{CpuPool, PoolConfig, Prio};
        use ned_platform::fs::LocalVfs;
        use std::time::Duration;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = ned_platform::test_tools::Scratch::new("mail-limit").unwrap();
        let path = dir.join("letter");
        let pool = CpuPool::new(PoolConfig {
            io_workers: 1,
            ..PoolConfig::small()
        });
        let vfs = LocalVfs::new(pool.clone());
        let files = [path.clone(), path.clone()];
        let cancel = CancelToken::detached();
        std::fs::write(&path, "Subject: letter\n").unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let held = pool.run(Prio::Io, CancelToken::detached(), move |_| {
            wait.recv_timeout(Duration::from_secs(10))
        });
        runtime.block_on(async {
            let mut read = std::pin::pin!(mailbox(&vfs, &files, 1024, &cancel));
            assert!(futures_util::poll!(&mut read).is_pending());
            cancel.cancel();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), read).await.unwrap(),
                Err(ned_git::GitError::Cancelled)
            );
            release.send(()).unwrap();
            held.await.unwrap().unwrap();
            assert!(
                mailbox(&vfs, &files, 1024, &CancelToken::detached())
                    .await
                    .unwrap()
                    .starts_with(b"From nobody ")
            );
            // Two mails fit by themselves, but their envelopes count too.
            let err = mailbox(&vfs, &files, 80, &CancelToken::detached())
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Patch series exceeds"), "{err}");
            let complete = b"From sender\nSubject: letter\n";
            std::fs::write(&path, complete).unwrap();
            let mail = mailbox(&vfs, &files[..1], complete.len(), &CancelToken::detached())
                .await
                .unwrap();
            assert_eq!(mail.as_ref(), complete);
        });
    }

    #[test]
    fn a_saved_patch_includes_binary_and_whitespace_changes() {
        let query = DiffSource::Query {
            args: ["diff", "-w", "HEAD", "--ignore-space-change", "--", "-b"]
                .map(OsString::from)
                .into(),
            worktree: true,
        };
        assert_eq!(
            patch_argv(&query, None),
            [
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "HEAD",
                "--binary",
                "--unified=3",
                "--",
                "-b"
            ]
        );
    }

    #[test]
    fn zero_context_is_only_for_display() {
        let query = DiffSource::Query {
            args: ["diff", "-U0", "HEAD", "--", "--unified=0"]
                .map(OsString::from)
                .into(),
            worktree: true,
        };
        let args = patch_argv(&query, Some(7));
        assert!(args.ends_with(&["--unified=3".into(), "--".into(), "--unified=0".into()]));
    }

    #[test]
    fn a_saved_patch_keeps_explicit_positive_context() {
        let query = DiffSource::Query {
            args: ["diff", "--unified=7", "--", "-U0"].map(OsString::from).into(),
            worktree: true,
        };
        let args = patch_argv(&query, Some(0));
        assert!(args.ends_with(&["--unified=7".into(), "--binary".into(), "--".into(), "-U0".into()]));
        let configured = patch_argv(&DiffSource::Unstaged, Some(5));
        assert!(configured.ends_with(&["--unified=5".into(), "--".into()]));
    }

    #[test]
    fn a_saved_patch_keeps_the_native_file_argument() {
        let raw = ned_git::parse::quoted_path::RepoPath::from_bytes(b"name-\xff").to_os_string();
        let similar = OsString::from("name-\u{fffd}");
        if raw == similar {
            return;
        }
        let query = DiffSource::Query {
            args: [
                "diff".into(),
                "--textconv".into(),
                "HEAD".into(),
                "--".into(),
                raw.clone(),
            ]
            .into(),
            worktree: true,
        };
        let argv = patch_argv(&query, None);
        assert_eq!(argv.last(), Some(&raw));
        assert!(!argv.contains(&similar));
        assert!(!argv.iter().any(|a| a == "--textconv"));
    }
}
