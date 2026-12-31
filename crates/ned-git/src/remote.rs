// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run remote repository reads on the host and keep its prefix on every returned path.
//! File watches do not reach the host. The actor checks metadata on return and refreshes after writes.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use ned_base::{CancelToken, CpuPool, Prio};
use ned_platform::fs::Bytes;
use ned_platform::fs::ssh::{self, Connection, Output, RemoteName};
use ned_platform::proc::ProcessExit;
use ned_platform::remote::names::host_path_of_bytes;
use ned_proc::ExitStatus;

use crate::blobs::Entry;
use crate::checkpoint::TEMP_INDEX_PREFIX;
use crate::error::GitError;
use crate::parse::sequencer::{self, Sequence};
use crate::programs::{self, Programs};
use crate::repo::snapshot::{Head, ModuleStatus};
use crate::repo::{RepoPaths, Scopes};

/// Branch, commit, upstream, push target, pull rebase, tag and remote availability.
macro_rules! head_script {
    () => {
        concat!(
            "b=$(git branch --show-current) || exit 1; o=$(git rev-parse -q --verify HEAD); ",
            "u=; p=; r=; if [ -n \"$b\" ]; then ",
            "u=$(git rev-parse --symbolic-full-name '@{upstream}' 2>/dev/null) || u=; ",
            "if git config --get \"branch.$b.pushRemote\" >/dev/null || git config --get remote.pushDefault >/dev/null; ",
            "then p=$(git rev-parse --symbolic-full-name '@{push}' 2>/dev/null) || ",
            "p=$(git -c push.default=current rev-parse --symbolic-full-name '@{push}' 2>/dev/null) || p=; fi; ",
            "r=$(git config --type=bool --get \"branch.$b.rebase\" || git config --type=bool --get pull.rebase); fi; ",
            "t=; m=; if [ \"${4-1}\" = 1 ]; then ",
            "t=$(git for-each-ref --count=1 --format=1 refs/tags/); ",
            "git config --get-regexp '^remote[.].+[.]url$' >/dev/null && m=1; fi; ",
            "printf '%s\\n' \"$b\" \"$o\" \"$u\" \"$p\" \"$r\" \"$t\" \"$m\""
        )
    };
}

static OPEN: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}git rev-parse --path-format=absolute --show-toplevel --absolute-git-dir --git-common-dir || exit $?; \
         cd \"$(git rev-parse --show-toplevel)\" || exit 1; printf '%s\\n' \"{}\"; {}",
        programs::HOST,
        programs::HOST_LINE,
        head_script!()
    )
});

/// How many lines [`head_script!`] prints.
const HEAD_LINES: usize = 7;

const NOT_A_REPOSITORY: i32 = 128;

// Git replaces its index atomically. Its trailing hash identifies the contents without transferring
// the index from a host. With index.skipHash the trailer is zero, so checksum the file on the host.
macro_rules! index_stamp {
    () => {
        r#"if nfile index; then
            hash=$(tail -c 20 index | od -An -tx1 | tr -d '[:space:]')
            case "$hash" in *[1-9a-f]*) echo "$hash";; *) cksum < index;; esac
        else echo missing; fi"#
    };
}

/// `$1` requests sequencer state, `$2` limits each file, `$3` requests programs and
/// the module marker, and `$4` requests tag and remote availability.
static READS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}{}; printf '%s\\n' \"$(git config --get status.showUntrackedFiles || echo normal)\"; \
         if [ \"$3\" = 1 ]; then printf '%s\\n' \"{}\"; else echo; fi; {STATE}",
        programs::HOST,
        head_script!(),
        programs::HOST_LINE,
    )
});

/// Each sequencer record has a name line, a byte count line and that many raw bytes.
const STATE: &str = concat!(
    "(cd \"$(git rev-parse --git-dir)\" || exit 1; ",
    index_stamp!(),
    "; [ \"$1\" = 1 ] || exit 0; ",
    "for d in rebase-merge rebase-apply; do if ndir \"$d\"; then printf '%s/\\n0\\n' \"$d\"; fi; done; ",
    "for f in rebase-merge/interactive rebase-merge/git-rebase-todo rebase-merge/head-name ",
    "rebase-merge/onto rebase-merge/stopped-sha rebase-merge/done rebase-merge/autostash ",
    "rebase-apply/next rebase-apply/last rebase-apply/applying rebase-apply/head-name ",
    "rebase-apply/onto rebase-apply/autostash CHERRY_PICK_HEAD REVERT_HEAD MERGE_HEAD sequencer/todo; ",
    "do nfile \"$f\" || continue; n=$(nsize \"$f\") || exit 1; [ \"$n\" -le \"$2\" ] || continue; ",
    "printf '%s\\n%s\\n' \"$f\" $n; cat -- \"$f\"; done; ",
    "if nfile BISECT_LOG; then printf 'BISECT_LOG\\n0\\n'; fi) || exit $?; ",
    "if [ \"$3\" = 1 ] && nfile .gitmodules; then printf '.gitmodules\\n'; fi"
);

/// Allow for long interactive rebase todo lists while bounding each mirrored file.
const STATE_LIMIT: usize = 1 << 20;

/// The index lookup accepts only stage 0. A conflicted path has no single blob.
const BLOB_ENTRY: &str = r#"set -f
    r=$1 p=$2
    if [ "$r" = : ]; then
        # A directory pathspec can match a whole subtree. Keep just the first
        # entry and the success marker, and send its quoted path for comparison.
        rows=$( { git ls-files -s -- "$p" && echo ok; } | sed -n '1p;$p') || exit $?
        nl='
'
        case "$rows" in *"$nl"ok) row=${rows%"$nl"ok};; *) exit 1;; esac
        case "$row" in *" 0	"*) ;; *) exit 0;; esac
        set -- ${row%%	*}
        m=$1 o=$2
        case $m in 100644|100755|120000)
            s=$(git cat-file -s "$o") || exit $?
            printf '%s %s %s\n%s\n' "$m" "$o" "$s" "${row#*	}";;
        esac
        exit 0
    else
        row=$(git ls-tree -l "$r" -- "$p") || exit $?
        set -- $row
        m=$1 o=$3 s=$4
    fi
    case $m in 100644|100755|120000) printf '%s %s %s\n' "$m" "$o" "$s";; esac"#;

pub fn is_remote(path: &Path) -> bool {
    ssh::is_remote(path)
}

fn host_of(path: &Path) -> Result<(Arc<Connection>, RemoteName), GitError> {
    ned_platform::remote::connection_of(path).ok_or_else(|| GitError::NotARepository(path.to_owned()))
}

/// Keep repository discovery and literal paths consistent with `cli::args`.
async fn run(
    conn: &Connection,
    dir: &RemoteName,
    script: &str,
    args: &[OsString],
) -> Result<Output, GitError> {
    let env = [
        ("GIT_LITERAL_PATHSPECS", "1"),
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "safe.bareRepository"),
        ("GIT_CONFIG_VALUE_0", "explicit"),
    ]
    .map(|(name, value)| (OsString::from(name), OsString::from(value)));
    conn.exec_file_script(script, args, dir, &env, crate::cli::PROBE_TIMEOUT)
        .await
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::TimedOut => GitError::parse("remote repository", "host check timed out"),
            _ => GitError::io(dir.path(), &err),
        })
}

fn succeeded(what: &str, out: Output) -> Result<Bytes, GitError> {
    if out.success() {
        return Ok(out.stdout);
    }
    Err(GitError::Failed {
        command: Arc::from(what),
        status: ExitStatus::from(out.status),
        message: Arc::from(host_error(&out.stderr)),
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

fn host_error(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or("it failed on the host")
        .trim()
        .to_owned()
}

fn parse_head(found: &[String]) -> Head {
    let field = |at: usize| found.get(at).filter(|text| !text.is_empty()).cloned();
    // The configuration can map a branch to any text; only what begins with `refs/` names a ref.
    let tracking = |at: usize| field(at).filter(|name| name.starts_with("refs/"));
    let branch = field(0);
    let oid = field(1);
    Head {
        detached: branch.is_none() && oid.is_some(),
        unborn: oid.is_none(),
        upstream: tracking(2),
        push: tracking(3),
        rebase: field(4).is_some_and(|value| value == "true"),
        has_tags: field(5).is_some(),
        has_remotes: field(6).is_some(),
        branch,
        oid,
    }
}

/// Returns `None` for local paths.
pub async fn open(
    path: &Path,
    cancel: &CancelToken,
) -> Option<Result<(RepoPaths, Head, Programs), GitError>> {
    if !is_remote(path) {
        return None;
    }
    Some(tokio::select! {
        biased;
        () = cancel.cancelled() => Err(GitError::Cancelled),
        result = open_on_host(path) => result,
    })
}

async fn open_on_host(path: &Path) -> Result<(RepoPaths, Head, Programs), GitError> {
    let (conn, dir) = host_of(path)?;
    let out = run(&conn, &dir, &OPEN, &[]).await?;
    if out.status == ProcessExit::Code(NOT_A_REPOSITORY) {
        return Err(GitError::NotARepository(path.to_owned()));
    }
    let printed = succeeded("rev-parse", out)?;
    let lines: Vec<String> = String::from_utf8_lossy(&printed)
        .lines()
        .map(str::to_owned)
        .collect();
    let [worktree, git_dir, common_dir, listed, head @ ..] = lines.as_slice() else {
        return Err(GitError::NotARepository(path.to_owned()));
    };
    let remote = |host: &str| dir.with_path(&host_path_of_bytes(host.as_bytes())).to_path();
    let paths = RepoPaths {
        worktree: remote(worktree),
        git_dir: remote(git_dir),
        common_dir: remote(common_dir),
    };
    Ok((paths, parse_head(head), programs::from_host(listed)?.0))
}

/// Hash refs on the host to include packed and nested tags in one round trip.
/// An incomplete probe must never authorize reuse of a cached row.
pub async fn module_stamp(path: &Path) -> Option<Bytes> {
    const STAMP: &str = r#"set -e
        git rev-parse --verify HEAD
        shallow=$(git rev-parse --git-path shallow)
        if test -f "$shallow"; then git hash-object --no-filters -- "$shallow"; fi
        refs=$(git for-each-ref --format='%(HEAD) %(refname) %(objectname) %(upstream)')
        printf '%s' "$refs" | git hash-object --stdin"#;
    let (conn, dir) = ned_platform::remote::connection_of(path)?;
    let out = run(&conn, &dir, STAMP, &[]).await.ok()?;
    (out.success() && out.stderr.is_empty()).then_some(out.stdout)
}

#[derive(Debug)]
pub struct HostReads {
    pub has_modules: bool,
    pub populated: BTreeSet<String>,
    pub head: Head,
    pub untracked: &'static str,
    pub programs: Option<Programs>,
    /// The index identity before reading status.
    pub index_stamp: Bytes,
    /// Outer `None` means no request.
    pub sequence: Option<Option<Sequence>>,
}

pub async fn reads(
    worktree: &Path,
    scopes: Scopes,
    cpu: &CpuPool,
    cancel: &CancelToken,
) -> Result<HostReads, GitError> {
    let (conn, dir) = host_of(worktree)?;
    let limit = STATE_LIMIT.to_string();
    let sequence = scopes.contains(Scopes::SEQUENCE);
    let modules = scopes.contains(Scopes::STATUS);
    let args = [
        OsString::from(if sequence { "1" } else { "0" }),
        limit.into(),
        OsString::from(if modules { "1" } else { "0" }),
        OsString::from(if scopes.contains(Scopes::HEAD) { "1" } else { "0" }),
    ];
    let out = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(GitError::Cancelled),
        result = run(&conn, &dir, &READS, &args) => succeeded("rev-parse", result?)?,
    };
    let mut rest: &[u8] = &out;
    let mut found = Vec::with_capacity(HEAD_LINES + 2);
    for _ in 0..HEAD_LINES + 2 {
        let (line, after) = split_line(rest);
        found.push(String::from_utf8_lossy(line).into_owned());
        rest = after;
    }
    let untracked = crate::gix_reads::untracked_mode(&found[HEAD_LINES]);
    let (programs, populated) = if modules {
        let (programs, paths) = programs::from_host(&found[HEAD_LINES + 1])?;
        (Some(programs), paths)
    } else {
        (None, BTreeSet::new())
    };
    let (stamp, rest) = split_line(rest);
    let (files, has_modules) = state_files(rest);
    let sequence = if sequence {
        let parsed = cpu
            .run(Prio::Io, cancel.clone(), move |cancel| {
                read_mirrored(&files, cancel)
            })
            .await
            .map_err(|_| GitError::Cancelled)??;
        Some(parsed)
    } else {
        None
    };
    Ok(HostReads {
        has_modules,
        populated,
        head: parse_head(&found[..HEAD_LINES]),
        programs,
        index_stamp: Bytes::copy_from_slice(stamp),
        untracked,
        sequence,
    })
}

/// Read through EOF once. A missing or unreadable file after the metadata probe affects only Modules.
pub(crate) async fn module_paths(
    worktree: &Path,
    populated: &BTreeSet<String>,
) -> Result<Vec<ModuleStatus>, GitError> {
    let (conn, dir) = host_of(worktree)?;
    let script = r#"cat .gitmodules || exit $?; printf '\000'
        git config -z --name-only --get-regexp '^submodule\..*\.url$' || test $? = 1"#;
    let out = run(&conn, &dir, script, &[]).await?;
    if !out.success() {
        return Err(GitError::Io {
            kind: ned_base::ErrorKind::Io,
            message: format!("Cannot read .gitmodules: {}", host_error(&out.stderr)).into(),
        });
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut fields = text.split('\0');
    let file = fields.next().unwrap_or_default();
    let keys: BTreeSet<_> = fields.collect();
    Ok(crate::gix_reads::gitmodules(file, |name, path| ModuleStatus {
        populated: Some(populated.contains(&path)),
        registered: keys.contains(format!("submodule.{name}.url").as_str()),
        path,
        state: None,
    }))
}

/// An index change can invalidate the host's classification of untracked paths.
pub(crate) async fn index_matches(
    git_dir: &Path,
    stamp: &[u8],
    cancel: &CancelToken,
) -> Result<bool, GitError> {
    let (conn, dir) = host_of(git_dir)?;
    let out = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(GitError::Cancelled),
        result = run(&conn, &dir, index_stamp!(), &[]) => succeeded("read index", result?)?,
    };
    Ok(out.strip_suffix(b"\n") == Some(stamp))
}

fn split_line(bytes: &[u8]) -> (&[u8], &[u8]) {
    match bytes.iter().position(|&b| b == b'\n') {
        Some(at) => (&bytes[..at], &bytes[at + 1..]),
        None => (bytes, &[]),
    }
}

/// A trailing slash identifies a directory. The optional module marker follows all records.
fn state_files(mut rest: &[u8]) -> (Vec<(String, Vec<u8>)>, bool) {
    let mut files = Vec::new();
    while !rest.is_empty() {
        let (name, after) = split_line(rest);
        if name == b".gitmodules" {
            return (files, true);
        }
        let (size, after) = split_line(after);
        let Some(size) = std::str::from_utf8(size)
            .ok()
            .and_then(|size| size.trim().parse::<usize>().ok())
            .filter(|&size| size <= STATE_LIMIT && size <= after.len())
        else {
            break;
        };
        files.push((String::from_utf8_lossy(name).into_owned(), after[..size].to_vec()));
        rest = &after[size..];
    }
    (files, false)
}

/// Mirror state for the local parser in a private directory so other users cannot plant links.
fn read_mirrored(files: &[(String, Vec<u8>)], cancel: &CancelToken) -> Result<Option<Sequence>, GitError> {
    if files.is_empty() {
        return Ok(None);
    }
    static MIRRORS: AtomicU64 = AtomicU64::new(0);
    let private = std::env::temp_dir().join(format!("ned-git-host-state-{}", ned_platform::ipc::euid()));
    let scratch = private.join(format!(
        "{}-{}",
        std::process::id(),
        MIRRORS.fetch_add(1, Ordering::Relaxed)
    ));
    ned_platform::ipc::prepare_private_dir(&private)
        .and_then(|()| std::fs::create_dir(&scratch))
        .map_err(|err| GitError::io(&scratch, &err))?;
    let read = mirror(&scratch, files, cancel).and_then(|()| sequencer::read(&scratch, cancel));
    let _ = std::fs::remove_dir_all(&scratch);
    read
}

fn mirror(scratch: &Path, files: &[(String, Vec<u8>)], cancel: &CancelToken) -> Result<(), GitError> {
    for (name, contents) in files {
        cancel.check()?;
        let relative = Path::new(name);
        // A name supplied by the host must never direct local writes outside scratch.
        if relative.is_absolute() || relative.components().any(|c| c.as_os_str() == "..") {
            continue;
        }
        let file: PathBuf = scratch.join(relative);
        let written = if name.ends_with('/') {
            std::fs::create_dir_all(&file)
        } else {
            file.parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&file, contents))
        };
        written.map_err(|err| GitError::io(&file, &err))?;
    }
    Ok(())
}

/// Reserve a directory so late copies cannot recreate a removed index. Let the host
/// choose its name because different clients can share a process ID.
pub(crate) async fn reserve_index(git_dir: &Path) -> Result<PathBuf, GitError> {
    let (conn, dir) = host_of(git_dir)?;
    let script =
        format!("mktemp -d ./{TEMP_INDEX_PREFIX}XXXXXXXX || exit; set -- ./{TEMP_INDEX_PREFIX}*; echo $#");
    let out = succeeded("copy index", run(&conn, &dir, &script, &[]).await?)?;
    let (name, count) = split_line(&out);
    let name = std::str::from_utf8(name)
        .ok()
        .and_then(|s| s.strip_prefix("./"))
        .filter(|s| s.starts_with(TEMP_INDEX_PREFIX) && !s.contains('/'))
        .ok_or_else(|| GitError::parse("copy index", "invalid temporary index name"))?;
    if count != b"1\n" {
        tokio::spawn(remove_stale_indexes(conn, dir));
    }
    Ok(git_dir.join(name).join("index"))
}

/// `find -mtime +1` rounds down to whole days, leaving recent indexes alone in case
/// another client is using them. Interrupted cleanup resumes at the next checkpoint.
async fn remove_stale_indexes(conn: Arc<Connection>, dir: RemoteName) {
    let random = "[0-9A-Za-z]".repeat(8);
    let script = format!(
        r#"find ./{TEMP_INDEX_PREFIX}* -prune -type d -mtime +1 \( -name '{TEMP_INDEX_PREFIX}{random}' -o \
            -name '{TEMP_INDEX_PREFIX}[0-9]*.[0-9]*' ! -name '{TEMP_INDEX_PREFIX}*[!0-9.]*' \
            ! -name '{TEMP_INDEX_PREFIX}*.*.*' \) \
            -exec sh -c 'for d; do rm -f "$d/index" "$d/index.lock"; rmdir "$d"; done' sh {{}} +"#
    );
    let needed = CancelToken::detached();
    tokio::select! {
        () = needed.cancelled() => {}
        _ = ssh::background_read(&needed, run(&conn, &dir, &script, &[])) => {}
    }
}

async fn index_script(path: &Path, what: &str, script: &str) -> Result<(), GitError> {
    let reserved = path.parent().ok_or(GitError::Closed)?;
    let (conn, dir) = host_of(reserved.parent().ok_or(GitError::Closed)?)?;
    let name = reserved.file_name().ok_or(GitError::Closed)?.to_owned();
    succeeded(what, run(&conn, &dir, script, &[name]).await?)?;
    Ok(())
}

pub(crate) async fn copy_index(path: &Path) -> Result<(), GitError> {
    index_script(
        path,
        "copy index",
        r#"if [ -f index ]; then cp index "$1/index"; fi"#,
    )
    .await
}

pub(crate) async fn remove_index(path: &Path) -> Result<(), GitError> {
    index_script(
        path,
        "remove index",
        r#"rm -f "$1/index" "$1/index.lock" && rmdir "$1""#,
    )
    .await
}

/// `:` selects the index. Missing entries return `None` and oversized blobs return an error.
pub async fn blob_entry(
    worktree: &Path,
    rev: &str,
    path: &Path,
    max: usize,
) -> Result<Option<Entry>, GitError> {
    let (conn, dir) = host_of(worktree)?;
    let name = crate::blobs::repo_path(path)?;
    let args = [rev.into(), name.to_os_string()];
    let out = succeeded("ls-tree", run(&conn, &dir, BLOB_ENTRY, &args).await?)?;
    let (line, rest) = split_line(&out);
    if rev == ":" && crate::parse::quoted_path::decode(split_line(rest).0).as_ref() != name.as_bytes() {
        return Ok(None);
    }
    let line = String::from_utf8_lossy(line);
    let mut fields = line.split(' ');
    let (Some(mode), Some(oid), Some(size)) = (fields.next(), fields.next(), fields.next()) else {
        return Ok(None);
    };
    let (Ok(mode), Ok(size)) = (u32::from_str_radix(mode, 8), size.parse::<u64>()) else {
        return Ok(None);
    };
    crate::blobs::check_blob_size(path, size, max)?;
    Ok(Some(Entry {
        oid: Arc::from(oid),
        mode,
    }))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use ned_platform::fs::ssh::{SshConfig, SshVfs};

    use super::*;

    const FAKE_SSH: &str = "#!/bin/sh\nwhile [ $# -gt 1 ]; do case $1 in -o|-O|-J|-p|-l) shift 2 ;; --) shift; break ;; *) shift ;; esac; done\nshift\nexec /bin/sh -c \"$1\"\n";

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .env_clear()
            .envs(std::env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("GIT_")))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn the_git_deadline_does_not_expire_while_ssh_is_opening() {
        // Leave the transport queued while advancing the caller's clock past the Git deadline.
        let transport = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let clock = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let vfs = SshVfs::new(SshConfig {
            rt: transport.handle().clone(),
            env: Arc::new(Vec::new),
            control_dir: PathBuf::new(),
            events: Arc::new(|_| {}),
        });
        let dir = RemoteName::parse(Path::new("/ssh:h:/repo")).unwrap();
        let conn = vfs.connection(&dir);
        clock.block_on(async {
            let mut check = std::pin::pin!(run(&conn, &dir, &OPEN, &[]));
            assert!(futures_util::poll!(&mut check).is_pending());
            tokio::time::advance(crate::cli::PROBE_TIMEOUT * 2).await;
            assert!(futures_util::poll!(&mut check).is_pending());
        });
    }

    #[test]
    fn a_remote_repository_is_read_on_the_host() {
        if !ned_platform::test_tools::unix_only("Its fake `ssh` is a shell script run as a program.") {
            return;
        }
        let dir = std::env::temp_dir().join(format!("ned-git-remote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("repo/src")).expect("a worktree");
        // Git names the worktree by its real path: macOS's temporary directory is under the `/var`
        // link to `/private/var`.
        let dir = ned_platform::path::canonical(&dir).expect("a canonical scratch directory");
        let repo = dir.join("repo");
        std::fs::create_dir_all(dir.join("bin")).expect("a bin");
        let ssh = dir.join("bin/ssh");
        std::fs::write(&ssh, FAKE_SSH).expect("a fake ssh");
        ned_platform::test_tools::set_mode(&ssh, 0o755).expect("executable");
        git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("src/x.c"), "int x;\n").expect("a file");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "first"]);
        git(&repo, &["tag", "main"]);
        git(&repo, &["config", "branch.main.rebase", "yes"]);
        git(&repo, &["remote", "add", "origin", "../origin.git"]);
        git(&repo, &["config", "branch.main.pushRemote", "origin"]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("a runtime");
        let env: Vec<(OsString, OsString)> = vec![
            (
                OsString::from("PATH"),
                OsString::from(format!("{}:/usr/bin:/bin", dir.join("bin").display())),
            ),
            (OsString::from("HOME"), dir.clone().into_os_string()),
            (OsString::from("TMPDIR"), dir.clone().into_os_string()),
            (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
            (OsString::from("GIT_CONFIG_GLOBAL"), OsString::from("/dev/null")),
            // The scratch directory may sit in a repository of its own: the walk up stops at it.
            (
                OsString::from("GIT_CEILING_DIRECTORIES"),
                dir.clone().into_os_string(),
            ),
        ];
        let vfs = Arc::new(SshVfs::new(SshConfig {
            rt: rt.handle().clone(),
            env: Arc::new(move || env.clone()),
            control_dir: dir.join("sockets"),
            events: Arc::new(|_| {}),
        }));
        ned_platform::remote::provide(Arc::clone(&vfs));
        let text = format!("/ssh:githost:{}", repo.join("src").display());
        let (paths, head, programs) = rt
            .block_on(open(Path::new(&text), &CancelToken::detached()))
            .expect("a remote name")
            .expect("a repository");
        let prefix = "/ssh:githost:";
        assert_eq!(
            paths.worktree,
            PathBuf::from(format!("{prefix}{}", repo.display()))
        );
        assert_eq!(
            paths.git_dir,
            PathBuf::from(format!("{prefix}{}", repo.join(".git").display()))
        );
        assert_eq!(paths.common_dir, paths.git_dir);
        assert!(programs.is_empty(), "{programs:?}");
        assert_eq!(head.branch.as_deref(), Some("main"));
        assert!(head.rebase);
        assert_eq!(head.push.as_deref(), Some("refs/remotes/origin/main"));
        assert!(head.oid.as_ref().is_some_and(|oid| oid.len() == 40), "{head:?}");
        assert!(
            !head.detached && !head.unborn && head.upstream.is_none(),
            "{head:?}"
        );

        git(&repo, &["worktree", "add", "--detach", "../linked tree", "HEAD"]);
        let linked = dir.join("linked tree");
        let linked_name = format!("{prefix}{}", linked.join("src").display());
        let (linked_paths, detached, _) = rt
            .block_on(open(Path::new(&linked_name), &CancelToken::detached()))
            .expect("a remote name")
            .expect("a linked worktree");
        assert_eq!(
            linked_paths.worktree,
            PathBuf::from(format!("{prefix}{}", linked.display()))
        );
        assert_eq!(linked_paths.common_dir, paths.git_dir);
        assert!(linked_paths.git_dir.starts_with(paths.git_dir.join("worktrees")));
        assert!(detached.detached && detached.branch.is_none());
        assert!(detached.push.is_none());
        assert_eq!(detached.oid, head.oid);

        let stamp = || rt.block_on(module_stamp(&paths.worktree)).expect("host stamp");
        git(&repo, &["tag", "releases/one"]);
        let first = stamp();
        assert_eq!(first, stamp());
        git(&repo, &["tag", "releases/two"]);
        let second = stamp();
        assert_ne!(first, second, "a tag below an existing directory");
        let shallow = repo.join(".git/shallow");
        std::fs::write(&shallow, format!("{}\n", head.oid.as_deref().expect("HEAD"))).expect("shallow");
        assert_ne!(stamp(), second, "shallow boundary");
        std::fs::remove_file(shallow).expect("deepened");
        assert_eq!(stamp(), second);

        let state = repo.join(".git/rebase-merge");
        std::fs::create_dir_all(&state).expect("a rebase's state");
        std::fs::write(state.join("interactive"), "").expect("interactive");
        std::fs::write(state.join("head-name"), "refs/heads/main\n").expect("head-name");
        std::fs::write(state.join("git-rebase-todo"), "").expect("todo");
        std::fs::write(repo.join(".gitmodules"), "").expect("previous config");
        std::fs::write(
            repo.join(".gitmodules.next"),
            "[submodule \"lib\"]\n  path = líb\n\n",
        )
        .expect("replacement config");
        // Replace the file as the host opens it for reading. Any length obtained beforehand is obsolete.
        let cat = dir.join("bin/cat");
        std::fs::write(
            &cat,
            r#"#!/bin/sh
if [ "$1" = .gitmodules ] && [ -f .gitmodules.next ]; then mv .gitmodules.next .gitmodules; fi
if [ "$1" = .gitmodules ] && [ -f .gitmodules.fail ]; then
    echo 'path = partial'
    echo 'module read denied' >&2
    exit 1
fi
exec /bin/cat "$@"
"#,
        )
        .expect("host cat");
        ned_platform::test_tools::set_mode(&cat, 0o755).expect("executable");
        git(&repo, &["config", "status.showUntrackedFiles", "all"]);
        git(&repo, &["config", "submodule.lib.url", "../lib"]);
        let cpu = ned_base::CpuPool::new(ned_base::PoolConfig::small());
        let cancel = CancelToken::detached();
        let read = rt
            .block_on(reads(&paths.worktree, Scopes::STATUS_BUFFER, &cpu, &cancel))
            .expect("the reads");
        assert!(read.has_modules);
        let modules = rt
            .block_on(module_paths(&paths.worktree, &read.populated))
            .expect("modules");
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].path, "líb");
        assert_eq!(modules[0].populated, Some(false));
        assert!(modules[0].registered);
        assert!(
            rt.block_on(index_matches(&paths.git_dir, &read.index_stamp, &cancel))
                .expect("the host stamp")
        );
        assert_eq!(read.head, head);
        assert_eq!(read.untracked, "all");
        let sequence = read.sequence.flatten().expect("a rebase in progress");
        assert_eq!(sequence.head_name.as_deref(), Some("refs/heads/main"));
        let fail = repo.join(".gitmodules.fail");
        std::fs::write(&fail, "").expect("fail only cat .gitmodules");
        let partial = rt
            .block_on(reads(&paths.worktree, Scopes::STATUS_BUFFER, &cpu, &cancel))
            .expect("the host metadata remains readable");
        assert_eq!(partial.head, head);
        assert_eq!(partial.sequence, Some(Some(sequence)));
        assert_eq!(partial.index_stamp, read.index_stamp);
        let err = rt
            .block_on(module_paths(&paths.worktree, &read.populated))
            .expect_err("module read");
        assert_eq!(err.to_string(), "Cannot read .gitmodules: module read denied");
        std::fs::remove_file(fail).expect("restore the module read");
        let without = rt
            .block_on(reads(&paths.worktree, Scopes::HEAD, &cpu, &cancel))
            .expect("the reads");
        assert!(without.sequence.is_none());
        assert!(!without.has_modules);
        std::fs::remove_dir_all(&state).expect("no rebase");
        // A rebase's directory without its state files is still a rebase, as the local parser has it.
        std::fs::create_dir_all(&state).expect("a rebase's directory");
        let bare = rt
            .block_on(reads(&paths.worktree, Scopes::STATUS_BUFFER, &cpu, &cancel))
            .expect("the reads");
        assert!(bare.sequence.flatten().is_some(), "rebase-merge/ alone");
        std::fs::remove_dir_all(&state).expect("no rebase");
        std::fs::write(repo.join(".git/BISECT_LOG"), "git bisect start\n").expect("a bisect");
        let bisect = rt
            .block_on(reads(&paths.worktree, Scopes::STATUS_BUFFER, &cpu, &cancel))
            .expect("the reads");
        assert!(
            matches!(
                bisect.sequence.flatten(),
                Some(Sequence {
                    kind: sequencer::SequenceKind::Bisect,
                    ..
                })
            ),
            "a bisect by its log's presence"
        );
        std::fs::remove_file(repo.join(".git/BISECT_LOG")).expect("no bisect");
        let read = rt
            .block_on(reads(&paths.worktree, Scopes::STATUS_BUFFER, &cpu, &cancel))
            .expect("the reads");
        assert_eq!(read.sequence, Some(None));

        let lib = repo.join("lib dir");
        std::fs::create_dir(&lib).expect("a submodule");
        git(&lib, &["init", "-q"]);
        git(&lib, &["commit", "-qm", "lib", "--allow-empty"]);
        git(&lib, &["config", "filter.x.clean", "./run"]);
        git(&repo, &["-c", "advice.addEmbeddedRepo=false", "add", "lib dir"]);
        std::fs::write(repo.join("included"), "[core]\n  fsmonitor = ./run\n").expect("an included file");
        git(&repo, &["config", "include.path", "../included"]);
        let expected = "core.fsmonitor = ./run\n# lib dir/\nfilter.x.clean = ./run\n";
        let (_, _, opened) = rt
            .block_on(open(Path::new(&text), &cancel))
            .expect("a remote name")
            .expect("a repository");
        assert_eq!(opened.listing(), expected);
        let read = rt
            .block_on(reads(&paths.worktree, Scopes::STATUS, &cpu, &cancel))
            .expect("the reads");
        assert!(read.populated.contains("lib dir"));
        assert_eq!(read.programs.map(|p| p.listing()).as_deref(), Some(expected));
        let head = head.oid.as_deref().expect("a commit");
        std::fs::create_dir(repo.join("back")).expect("a submodule");
        let outer = repo.join(".git");
        std::fs::write(repo.join("back/.git"), format!("gitdir: {}\n", outer.display())).expect(".git");
        for link in ["a", "b", "c"] {
            for from in [repo.join(link), repo.join("back").join(link)] {
                if !ned_platform::test_tools::symlink_or_skip(&repo, from) {
                    return;
                }
            }
            let entry = format!("160000,{head},{link}/back");
            git(&repo, &["update-index", "--add", "--cacheinfo", &entry]);
        }
        let read = rt
            .block_on(reads(&paths.worktree, Scopes::STATUS, &cpu, &cancel))
            .expect("the search ends");
        let listing = read.programs.map(|p| p.listing()).unwrap_or_default();
        assert!(
            listing.starts_with(expected.split('#').next().expect("the top")),
            "{listing}"
        );
        // The host's line-based submodule walk cannot represent this path.
        let odd = "160000,".to_owned() + head + ",odd\nname";
        git(&repo, &["update-index", "--add", "--cacheinfo", &odd]);
        std::fs::create_dir(repo.join("odd\nname")).expect("a submodule");
        let error = rt
            .block_on(reads(&paths.worktree, Scopes::STATUS, &cpu, &cancel))
            .map(|_| ())
            .expect_err("no listing");
        assert!(error.to_string().contains("could not read"), "{error}");
        for path in ["a/back", "b/back", "c/back", "odd\nname"] {
            git(&repo, &["update-index", "--force-remove", path]);
        }
        for link in ["a", "b", "c"] {
            std::fs::remove_file(repo.join(link)).expect("no link");
        }
        std::fs::remove_dir_all(repo.join("back")).expect("no submodule");
        std::fs::remove_dir(repo.join("odd\nname")).expect("no submodule");
        git(&repo, &["config", "--unset", "include.path"]);
        git(&repo, &["rm", "-qf", "--cached", "lib dir"]);
        std::fs::remove_dir_all(&lib).expect("no submodule");

        std::fs::write(repo.join("src/x.c"), "int y;\n").expect("an edit");
        git(&repo, &["add", "src/x.c"]);
        let at_head = rt
            .block_on(blob_entry(&paths.worktree, "HEAD", Path::new("src/x.c"), 1 << 20))
            .expect("an entry")
            .expect("a blob");
        let staged = rt
            .block_on(blob_entry(&paths.worktree, ":", Path::new("src/x.c"), 1 << 20))
            .expect("an entry")
            .expect("a blob");
        assert_eq!(at_head.mode, 0o100_644);
        assert_ne!(at_head.oid, staged.oid, "the index has the edit");
        let missing = rt.block_on(blob_entry(&paths.worktree, "HEAD", Path::new("no file"), 1 << 20));
        assert!(matches!(missing, Ok(None)), "{missing:?}");
        let failed = rt.block_on(blob_entry(
            &paths.worktree,
            "missing-revision",
            Path::new("src/x.c"),
            20,
        ));
        assert!(matches!(failed, Err(GitError::Failed { .. })), "{failed:?}");
        std::fs::write(repo.join(r"src\x.c"), "other\n").unwrap();
        git(&repo, &["add", r"src\x.c"]);
        let literal = rt
            .block_on(blob_entry(&paths.worktree, ":", Path::new(r"src\x.c"), 20))
            .unwrap()
            .unwrap();
        assert_ne!(literal.oid, staged.oid);
        std::fs::create_dir(repo.join("docs")).unwrap();
        std::fs::write(repo.join("docs/a"), "child").unwrap();
        git(&repo, &["add", "docs"]);
        std::fs::remove_dir_all(repo.join("docs")).unwrap();
        std::fs::write(repo.join("docs"), "replacement").unwrap();
        let index_entry = |path: &Path| rt.block_on(blob_entry(&paths.worktree, ":", path, 20)).unwrap();
        assert!(index_entry(Path::new("docs")).is_none());
        assert!(index_entry(Path::new("docs/a")).is_some());
        let raw = ned_platform::test_tools::not_unicode("file-", "");
        match std::fs::write(repo.join(&raw), "original") {
            Ok(()) => {
                let replacement = raw.to_string_lossy();
                std::fs::write(repo.join(replacement.as_ref()), "other\n").unwrap();
                git(&repo, &["add", "."]);
                let original = index_entry(Path::new(&raw)).unwrap();
                let other = index_entry(Path::new(replacement.as_ref())).unwrap();
                assert_eq!(other.oid, literal.oid);
                assert_ne!(original.oid, other.oid);
            }
            Err(err) if ned_platform::test_tools::invalid_name_encoding(&err) => {}
            Err(err) => panic!("{err}"),
        }
        git(&repo, &["commit", "-qm", "ours", "--", "src/x.c"]);
        std::fs::write(repo.join("src/x.c"), "int z;\n").unwrap();
        git(&repo, &["commit", "-qm", "theirs", "--", "src/x.c"]);
        git(&repo, &["read-tree", "HEAD~1"]);
        // Leave only conflict stages in the index.
        git(&repo, &["read-tree", "-i", "-m", "HEAD~2", "HEAD~1", "HEAD"]);
        assert!(index_entry(Path::new("src/x.c")).is_none());
        let too_big = rt.block_on(blob_entry(&paths.worktree, "HEAD", Path::new("src/x.c"), 2));
        assert!(too_big.unwrap_err().to_string().contains("blob limit 2 bytes"));

        let outside = format!("{prefix}{}", dir.join("bin").display());
        let err = rt
            .block_on(open(Path::new(&outside), &CancelToken::detached()))
            .expect("a remote name")
            .expect_err("no repository");
        assert!(matches!(err, GitError::NotARepository(_)), "{err:?}");

        // Only branch reads this colour setting. A failed lookup must not look like detached HEAD.
        git(&repo, &["config", "color.branch.current", "invalid-colour"]);
        let opened = rt
            .block_on(open(&paths.worktree, &cancel))
            .expect("a remote name");
        let refreshed = rt.block_on(reads(&paths.worktree, Scopes::STATUS_BUFFER, &cpu, &cancel));
        for result in [opened.map(drop), refreshed.map(drop)] {
            let err = result.expect_err("branch lookup failed");
            assert!(
                matches!(&err, GitError::Failed { status: ExitStatus::Code(1), stderr, .. } if !stderr.is_empty()),
                "{err:?}"
            );
        }

        let name = RemoteName::parse(Path::new(&text)).expect("a remote name");
        let conn = vfs.connection(&name);
        let missing = rt
            .block_on(run(&conn, &name, "exec no-such-git rev-parse", &[]))
            .expect("a run");
        let err = succeeded("rev-parse", missing).expect_err("a failure");
        assert!(
            matches!(&err, GitError::Failed { status: ExitStatus::Code(127), message, .. } if message.contains("not found")),
            "{err:?}"
        );
        let ready = dir.join("entered");
        std::fs::write(
            &ssh,
            format!("#!/bin/sh\ntouch '{}'\nexec sleep 60\n", ready.display()),
        )
        .unwrap();
        rt.block_on(async {
            use std::time::Duration;
            let stop = async |cancel: &CancelToken| {
                while !ready.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                cancel.cancel();
            };
            let cancel = CancelToken::detached();
            let (discovery, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(open(Path::new(&text), &cancel), stop(&cancel))
            })
            .await
            .expect("cancel discovery");
            assert!(matches!(discovery, Some(Err(GitError::Cancelled))));
            std::fs::remove_file(&ready).unwrap();
            let cancel = CancelToken::detached();
            let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(reads(&paths.worktree, Scopes::HEAD, &cpu, &cancel), stop(&cancel))
            })
            .await
            .expect("cancel the running host script");
            assert!(matches!(result, Err(GitError::Cancelled)));
            let result = tokio::time::timeout(
                Duration::from_secs(13),
                open(Path::new(&text), &CancelToken::detached()),
            )
            .await
            .expect("bounded discovery")
            .expect("host")
            .unwrap_err();
            assert!(result.to_string().contains("timed out"), "{result}");
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
