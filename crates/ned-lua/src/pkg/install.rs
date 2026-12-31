// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git package checkouts. A build receipt lets startup verify the source and revision without running git.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ned_base::{CancelToken, Prio};
use ned_core::cx::AsyncCx;
use ned_core::registry::{RegisterError, Registrar};
use ned_git::parse::sequencer::{self, SequenceKind};
use ned_platform::fs::{FileKind, atomic, if_present, ops};
use ned_proc::{Capture, ChildContext, Finished, JobIo, JobSpec, KillPolicy, Owner, Session};

use super::lock::{LockEntry, is_commit, rfc3339};
use super::spec::{Spec, Version, crosses_major, pick_tag};

const OUTPUT_LIMIT: usize = 4 << 20;
const ERROR_LIMIT: usize = 64 << 10;

async fn run(
    core: &AsyncCx,
    program: OsString,
    args: Vec<OsString>,
    cwd: &Path,
    env: Vec<(OsString, Option<OsString>)>,
    cancel: &CancelToken,
) -> Result<Finished, String> {
    cancel.check().map_err(|err| err.to_string())?;
    let label = format!(
        "pkg: {} {}",
        program.to_string_lossy(),
        args.iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    );
    let spec = JobSpec {
        program,
        args,
        cwd: cwd.to_path_buf(),
        context: ChildContext::Git,
        extra_env: env,
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: OUTPUT_LIMIT },
            stderr: Capture::Collect { limit: ERROR_LIMIT },
        },
        input: None,
        label: label.clone(),
        session: Session::Group,
        owner: Owner::Feature("pkg"),
        kill: KillPolicy::compile(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    let finished = core
        .services()
        .jobs
        .run(spec)
        .await
        .map_err(|err| format!("{label}: {err}"))?;
    cancel.check().map_err(|err| err.to_string())?;
    if finished.exit.success() {
        return Ok(finished);
    }
    let stderr = String::from_utf8_lossy(&finished.stderr);
    let why = stderr.trim();
    Err(if why.is_empty() {
        format!("{label} failed ({:?})", finished.exit.status)
    } else {
        format!("{label}: {why}")
    })
}

/// Background jobs must not wait for a prompt or leave automatic garbage collection running.
/// Inherited Git paths could redirect writes to another checkout.
pub async fn git(core: &AsyncCx, cancel: &CancelToken, cwd: &Path, args: &[&str]) -> Result<String, String> {
    let mut argv: Vec<OsString> = vec![OsString::from("-c"), OsString::from("gc.auto=0")];
    argv.extend(args.iter().map(OsString::from));
    let env = vec![
        (OsString::from("GIT_TERMINAL_PROMPT"), Some(OsString::from("0"))),
        (OsString::from("GIT_DIR"), None),
        (OsString::from("GIT_WORK_TREE"), None),
    ];
    let git = core.services().jobs.program(OsStr::new("git"));
    let finished = run(core, git, argv, cwd, env, cancel).await?;
    git_output(args, &finished)
}

fn git_output(args: &[&str], finished: &Finished) -> Result<String, String> {
    // The collector also flags long stderr. Only a full stdout can have lost a revision.
    if finished.truncated
        && finished.stdout.len() == OUTPUT_LIMIT
        && let Some(command @ ("ls-remote" | "rev-parse")) = args.first().copied()
    {
        return Err(format!("git {command}: output was truncated"));
    }
    Ok(String::from_utf8_lossy(&finished.stdout).into_owned())
}

/// Use the peeled commit for annotated tags, regardless of output order.
pub fn parse_tags(out: &str) -> Vec<(String, String)> {
    let mut tags: Vec<(String, String)> = Vec::new();
    let mut positions = std::collections::HashMap::<&str, usize>::new();
    for line in out.lines() {
        let Some((rev, name)) = line.split_once('\t') else {
            continue;
        };
        let Some(name) = name.strip_prefix("refs/tags/") else {
            continue;
        };
        let (name, peeled) = match name.strip_suffix("^{}") {
            Some(base) => (base, true),
            None => (name, false),
        };
        match positions.get(name) {
            Some(&i) if peeled => tags[i].1 = rev.to_owned(),
            Some(_) => {}
            None => {
                positions.insert(name, tags.len());
                tags.push((name.to_owned(), rev.to_owned()));
            }
        }
    }
    tags
}

async fn exists(core: &AsyncCx, path: &Path) -> bool {
    core.services().vfs.stat(path).await.is_ok()
}

/// A checkout and its build can both supply files in the worktree.
fn receipt_path(dir: &Path) -> Option<PathBuf> {
    Some(
        dir.parent()?
            .parent()?
            .join("package-receipts")
            .join(dir.file_name()?),
    )
}

async fn read_receipt(core: &AsyncCx, dir: &Path) -> Option<LockEntry> {
    let bytes = core.services().vfs.read(&receipt_path(dir)?).await.ok()?;
    let entry: LockEntry = toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()?;
    is_commit(&entry.rev).then_some(entry)
}

/// Check the origin even if the first build failed and left no receipt.
pub(super) async fn inspect(
    core: &AsyncCx,
    dir: &Path,
    url: &str,
    locked: Option<&LockEntry>,
) -> Result<Option<LockEntry>, String> {
    let matches =
        |source: &str| source == url || (Path::new(url).is_absolute() && Path::new(source) == Path::new(url));
    if locked.is_some_and(|entry| !matches(&entry.source)) {
        return Err(
            "the lockfile names another source. Restore the source or choose another package name".into(),
        );
    }
    if !exists(core, &dir.join(".git")).await {
        return Ok(None);
    }
    let path = dir.to_owned();
    let origin = core
        .services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            ned_git::gix_reads::checkout_origin(&path)
        })
        .await
        .map_err(|err| err.to_string())?;
    if !origin.as_deref().is_some_and(matches) {
        return Err("the checkout's origin does not match. Restore it or choose another package name".into());
    }
    let receipt = read_receipt(core, dir).await;
    if receipt.as_ref().is_some_and(|entry| !matches(&entry.source)) {
        return Err("the checkout was built from another source. Choose another package name".into());
    }
    Ok(receipt)
}

pub(super) fn remove_receipt(dir: &Path) -> std::io::Result<()> {
    let file = receipt_path(dir).ok_or(std::io::ErrorKind::InvalidInput)?;
    if_present(ops::remove_file(&file)).map(drop)
}

async fn write_receipt(core: &AsyncCx, dir: &Path, entry: &LockEntry) -> Result<(), String> {
    if !is_commit(&entry.rev) {
        return Err("the checkout has no full commit id".into());
    }
    let file = receipt_path(dir).ok_or("no receipt directory")?;
    let parent = file.parent().ok_or("no receipt directory")?.to_owned();
    let text = toml::to_string(entry).map_err(|err| err.to_string())?;
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            ops::create_dir_all(&parent)?;
            atomic::save_exclusive(&file, text.as_bytes(), Some(0o600))
        })
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| format!("{}: {err}", dir.display()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The commit (or a ref git resolves).
    pub rev: String,
    pub tag: Option<String>,
}

pub async fn resolve(
    core: &AsyncCx,
    cancel: &CancelToken,
    dir: &Path,
    version: &Version,
) -> Result<Target, String> {
    match version {
        Version::Range(_) | Version::Tag(_) => {
            let tags = parse_tags(&git(core, cancel, dir, &["ls-remote", "--tags", "origin"]).await?);
            let (tag, rev) = pick_tag(version, &tags).ok_or("no tag matches the version")?;
            Ok(Target {
                rev: rev.clone(),
                tag: Some(tag.clone()),
            })
        }
        Version::Commit(rev) => Ok(Target {
            rev: rev.clone(),
            tag: None,
        }),
        Version::Branch(branch) => {
            let rev = git(core, cancel, dir, &["rev-parse", &format!("origin/{branch}")]).await?;
            Ok(Target {
                rev: rev.trim().to_owned(),
                tag: None,
            })
        }
        Version::Default => {
            let rev = git(core, cancel, dir, &["rev-parse", "origin/HEAD"]).await?;
            Ok(Target {
                rev: rev.trim().to_owned(),
                tag: None,
            })
        }
    }
}

async fn build(core: &AsyncCx, cancel: &CancelToken, dir: &Path, spec: &Spec) -> Result<(), String> {
    let Some((program, args)) = spec.build.split_first() else {
        return Ok(());
    };
    // A fetch can outlast the unit that supplied the command. Recovery has its own
    // quit scope, but it still needs a live registration for this build.
    let packages = super::Packages::of_core(core).map_err(|err| err.to_string())?;
    if !packages.still_requested(core, spec).await
        || packages.with(&spec.name, |p| p.spec.build == spec.build) != Some(true)
    {
        return Err("package changed before build".into());
    }
    let args = args.iter().map(OsString::from).collect();
    run(core, OsString::from(program), args, dir, Vec::new(), cancel)
        .await
        .map(drop)
}

/// Git refuses to switch during a merge, rebase, am, cherry-pick or revert.
async fn checkout_command(core: &AsyncCx, cancel: &CancelToken, dir: &Path) -> Result<&'static str, String> {
    let mut git_dir = dir.join(".git");
    let stat = core
        .services()
        .vfs
        .stat(&git_dir)
        .await
        .map_err(|err| format!("{}: {err}", git_dir.display()))?;
    if stat.kind == FileKind::File {
        // A linked worktree keeps the operation in its own Git directory.
        let path = git(core, cancel, dir, &["rev-parse", "--absolute-git-dir"]).await?;
        git_dir = PathBuf::from(path.trim_end_matches(['\r', '\n']));
    }
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |cancel| {
            sequencer::read(&git_dir, cancel).map(|sequence| match sequence {
                Some(operation) if operation.kind != SequenceKind::Bisect => "checkout",
                _ => "switch",
            })
        })
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())
}

async fn check_out(
    core: &AsyncCx,
    cancel: &CancelToken,
    dir: &Path,
    command: &str,
    rev: &str,
) -> Result<String, String> {
    git(core, cancel, dir, &[command, "--quiet", "--detach", rev]).await?;
    let full = git(core, cancel, dir, &["rev-parse", "HEAD"])
        .await?
        .trim()
        .to_owned();
    Ok(full)
}

async fn build_and_record(
    core: &AsyncCx,
    cancel: &CancelToken,
    spec: &Spec,
    dir: &Path,
    entry: &LockEntry,
) -> Result<(), String> {
    build(core, cancel, dir, spec).await?;
    cancel.check().map_err(|err| err.to_string())?;
    write_receipt(core, dir, entry).await
}

#[derive(Debug, thiserror::Error)]
pub enum CheckoutError {
    #[error("{0}")]
    Failed(String),
    /// The old revision could not be restored and rebuilt.
    /// Even on cancellation, the missing receipt means we must deactivate the package.
    #[error("{0}")]
    Recovery(String),
}

impl From<String> for CheckoutError {
    fn from(err: String) -> Self {
        Self::Failed(err)
    }
}

/// A fresh quit scope lets recovery run after cancellation until the user quits again.
async fn restore(core: &AsyncCx, spec: &Spec, dir: &Path, previous: &LockEntry) -> Result<(), String> {
    let cancel = CancelToken::quit_scoped(&core.services().interrupt.quit);
    let _activity = super::commands::progress(core, &format!("Restoring package {}", spec.name))
        .map_err(|err| err.to_string())?;
    // The build may have started a merge since the first checkout.
    let command = checkout_command(core, &cancel, dir).await?;
    check_out(core, &cancel, dir, command, &previous.rev).await?;
    let packages = super::Packages::of_core(core).map_err(|err| err.to_string())?;
    let recovery = packages.start_work(spec, &cancel);
    build_and_record(core, &recovery.cancel, spec, dir, previous).await
}

/// Withdraw the receipt before checkout. Only a complete build or recovery puts it back.
async fn settle(
    core: &AsyncCx,
    cancel: &CancelToken,
    spec: &Spec,
    dir: &Path,
    target: &Target,
    previous: Option<&LockEntry>,
) -> Result<LockEntry, CheckoutError> {
    let command = checkout_command(core, cancel, dir).await?;
    cancel.check().map_err(|err| err.to_string())?;
    let path = dir.to_owned();
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| remove_receipt(&path))
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| format!("{}: {err}", dir.display()))?;
    let requested = async {
        let rev = check_out(core, cancel, dir, command, &target.rev).await?;
        let entry = LockEntry {
            source: spec.source.locator(),
            version: spec.version_text.clone(),
            rev,
            tag: target.tag.clone(),
            updated: Some(rfc3339(SystemTime::now())),
        };
        build_and_record(core, cancel, spec, dir, &entry).await?;
        Ok::<_, String>(entry)
    };
    match requested.await {
        Ok(entry) => Ok(entry),
        Err(err) => {
            if let Some(previous) = previous {
                restore(core, spec, dir, previous).await.map_err(|back| {
                    CheckoutError::Recovery(format!(
                        "{err}; going back to {} failed too: {back}",
                        previous.rev
                    ))
                })?;
            }
            Err(err.into())
        }
    }
}

pub async fn checkout_package(
    core: &AsyncCx,
    cancel: &CancelToken,
    spec: &Spec,
    dir: &Path,
    locked: Option<&LockEntry>,
) -> Result<LockEntry, CheckoutError> {
    let url = spec.source.locator();
    let previous = inspect(core, dir, &url, locked).await?;
    if locked.is_none()
        && let Some(entry) = &previous
    {
        // The build finished but the first lock write did not.
        return Ok(entry.clone());
    }
    if !exists(core, &dir.join(".git")).await {
        let parent = dir.parent().map(Path::to_path_buf).unwrap_or_default();
        let made = parent.clone();
        core.services()
            .cpu
            .run(Prio::Io, CancelToken::never(), move |_| {
                ned_platform::fs::ops::create_dir_all(&made)
            })
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| format!("{}: {err}", parent.display()))?;
        let target = dir.to_string_lossy();
        let mut args = vec!["clone", "--quiet"];
        // Git ignores the filter for local paths but still marks the remote as a promisor,
        // forcing later fetches to write packs even for a handful of objects.
        if !Path::new(&url).is_absolute() {
            args.push("--filter=blob:none");
        }
        // The lock may pin a different commit. Avoid checking out the default branch first.
        args.extend(["--no-checkout", "--", &url, &target]);
        git(core, cancel, &parent, &args).await?;
    } else if locked.is_none() && !matches!(spec.version, Version::Commit(_)) {
        fetch(core, cancel, dir, &spec.version).await?;
    }
    let target = match locked {
        Some(lock) => Target {
            rev: lock.rev.clone(),
            tag: lock.tag.clone(),
        },
        None => resolve(core, cancel, dir, &spec.version).await?,
    };
    if locked.is_some()
        && git(
            core,
            cancel,
            dir,
            &["cat-file", "-e", &format!("{}^{{commit}}", target.rev)],
        )
        .await
        .is_err()
    {
        git(core, cancel, dir, &["fetch", "--quiet", "origin", &target.rev]).await?;
    }
    // The lockfile may have changed during a clone, fetch or tag lookup.
    if super::read_lock(core).await?.packages.get(&spec.name) != locked {
        return Err(CheckoutError::Failed("lockfile changed during checkout".into()));
    }
    settle(core, cancel, spec, dir, &target, previous.as_ref()).await
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    pub name: String,
    pub dir: PathBuf,
    pub old: LockEntry,
    pub new: Target,
    pub log: String,
    pub major: bool,
}

async fn fetch(core: &AsyncCx, cancel: &CancelToken, dir: &Path, version: &Version) -> Result<(), String> {
    git(
        core,
        cancel,
        dir,
        &["fetch", "--quiet", "--tags", "--force", "origin"],
    )
    .await?;
    if *version == Version::Default {
        // The default branch may have moved on the remote.
        let _ = git(core, cancel, dir, &["remote", "set-head", "origin", "--auto"]).await;
    }
    Ok(())
}

pub async fn check_update(
    core: &AsyncCx,
    cancel: &CancelToken,
    spec: &Spec,
    dir: &Path,
    current: &LockEntry,
) -> Result<Option<Update>, String> {
    inspect(core, dir, &spec.source.locator(), Some(current))
        .await?
        .ok_or("no completed checkout")?;
    fetch(core, cancel, dir, &spec.version).await?;
    let new = resolve(core, cancel, dir, &spec.version).await?;
    let full = git(
        core,
        cancel,
        dir,
        &["rev-parse", &format!("{}^{{commit}}", new.rev)],
    )
    .await?;
    let full = full.trim().to_owned();
    if full == current.rev {
        return Ok(None);
    }
    let log = git(
        core,
        cancel,
        dir,
        &["log", "--oneline", &format!("{}..{full}", current.rev)],
    )
    .await
    .unwrap_or_default();
    Ok(Some(Update {
        name: spec.name.clone(),
        dir: dir.to_path_buf(),
        major: crosses_major(current.tag.as_deref(), new.tag.as_deref()),
        old: current.clone(),
        new: Target {
            rev: full,
            tag: new.tag,
        },
        log,
    }))
}

pub async fn apply(
    core: &AsyncCx,
    cancel: &CancelToken,
    spec: &Spec,
    update: &Update,
) -> Result<LockEntry, CheckoutError> {
    let previous = inspect(core, &update.dir, &spec.source.locator(), Some(&update.old)).await?;
    if previous.as_ref().map(|e| &e.rev) != Some(&update.old.rev) {
        return Err(CheckoutError::Failed("package changed since review".into()));
    }
    settle(core, cancel, spec, &update.dir, &update.new, previous.as_ref()).await
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test makes a checkout and reads its files on the test thread"
    )]
    fn a_worktree_link_can_neither_supply_nor_receive_a_build_receipt() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let dir = h.path("packages/demo");
        std::fs::create_dir_all(&dir).unwrap();
        let target = h.path("bookkeeping");
        std::fs::write(&target, "b".repeat(40)).unwrap();
        let stamp = dir.join(".ned-rev");
        if !ned_platform::test_tools::symlink_or_skip(&target, &stamp) {
            return;
        }
        let file = receipt_path(&dir).unwrap();
        let checkout = dir.clone();
        h.run("build receipt", |core| async move {
            assert_eq!(read_receipt(&core, &checkout).await, None);
            let entry = LockEntry {
                source: "https://example.org/demo".into(),
                version: None,
                rev: "a".repeat(40),
                tag: None,
                updated: None,
            };
            write_receipt(&core, &checkout, &entry).await.unwrap();
            assert_eq!(read_receipt(&core, &checkout).await, Some(entry));
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(target).unwrap(), "b".repeat(40));
        assert_eq!(std::fs::read_to_string(stamp).unwrap(), "b".repeat(40));
        std::fs::write(file, "source = 'demo'\nrev = 'HEAD'\n").unwrap();
        h.run("invalid receipt", |core| async move {
            assert_eq!(read_receipt(&core, &dir).await, None);
        })
        .unwrap();
    }

    #[test]
    fn a_cut_tag_list_cannot_select_an_older_release() {
        let first = b"aaa\trefs/tags/v1.0.0\n";
        let mut tags = first.to_vec();
        tags.resize(OUTPUT_LIMIT, b' ');
        let mut finished = Finished {
            exit: ned_proc::ExitInfo {
                status: ned_proc::ExitStatus::Code(0),
                ..ned_proc::ExitInfo::NOT_STARTED
            },
            stdout: tags.into(),
            stderr: Default::default(),
            truncated: true,
        };
        let args = &["ls-remote", "--tags", "origin"];
        assert!(git_output(args, &finished).is_err());
        assert!(git_output(&["log"], &finished).is_ok());
        finished.stdout.truncate(first.len());
        finished.stderr = vec![b'!'; ERROR_LIMIT].into();
        assert!(git_output(args, &finished).is_ok(), "only stderr was cut");
    }

    #[test]
    fn annotated_tags_name_their_commits() {
        let out =
            "aaa\trefs/tags/v1.0.0\nbbb\trefs/tags/v1.1.0\nccc\trefs/tags/v1.1.0^{}\nddd\trefs/heads/main\n";
        assert_eq!(
            parse_tags(out),
            [
                ("v1.0.0".to_owned(), "aaa".to_owned()),
                ("v1.1.0".to_owned(), "ccc".to_owned())
            ]
        );
        assert!(parse_tags("").is_empty());
        let many: String = (0..20000)
            .map(|i| format!("{i}\trefs/tags/v{i}^{{}}\nx\trefs/tags/v{i}\n"))
            .collect();
        let tags = parse_tags(&many);
        assert_eq!(tags.len(), 20000);
        assert_eq!(tags[19999], ("v19999".into(), "19999".into()));
    }
}
