// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare WSL and NTFS in milliseconds. Only the first open skips the warm-up.
//! `NED_TEST_WSL_DISTRO` needs git, rg and fd. `NED_WSL_TIMINGS_TREE` must contain `crates/`.

#![allow(
    clippy::expect_used,
    reason = "a timing stops at its first broken expectation"
)]

mod support;

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::CancelToken;
use ned_git::cli::Invocation;
use ned_git::{RepoHandle, Scopes};
use ned_platform::fs::ssh::{RemoteName, SshConfig, SshVfs};
use ned_proc::{Capture, ChildContext, JobIo, JobSpec, KillPolicy, Owner, Session};
use support::{Engine, engine, git_ok};

const RUNS: usize = 7;

fn median(mut f: impl FnMut()) -> Duration {
    f();
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed()
        })
        .collect();
    times.sort();
    times[RUNS / 2]
}

fn ms(d: Duration) -> String {
    format!("{:.1}", d.as_secs_f64() * 1000.0)
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("a folder");
    for entry in std::fs::read_dir(from).expect("a listing") {
        let entry = entry.expect("an entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("a type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("a copy");
        }
    }
}

fn search(engine: &Engine, program: &str, args: &[&str], dir: &Path) -> usize {
    let spec = JobSpec {
        program: engine.jobs.program(std::ffi::OsStr::new(program)),
        args: args.iter().map(OsString::from).collect(),
        cwd: dir.to_owned(),
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: 64 << 20 },
            stderr: Capture::Collect { limit: 64 << 10 },
        },
        input: None,
        label: program.to_owned(),
        session: Session::Group,
        owner: Owner::Editor,
        kill: KillPolicy::terminal(),
        cancel: CancelToken::detached(),
        query_on_exit: false,
    };
    let done = engine
        .rt
        .block_on(engine.jobs.run(spec))
        .expect("the search runs");
    assert!(
        done.exit.success(),
        "{program}: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    done.stdout.iter().filter(|&&b| b == b'\n').count()
}

fn rows(engine: &Engine, root: &Path) -> Vec<Duration> {
    eprintln!("timing {}", root.display());
    let opened = Instant::now();
    let repo: RepoHandle = engine
        .rt
        .block_on(engine.service.open(root))
        .expect("the repository opens");
    let first = engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a refresh");
    let open = opened.elapsed();
    assert_eq!(first.error, None);
    assert!(!first.status.entries.is_empty(), "the changed files show");
    let refresh = median(|| {
        let snapshot = engine
            .rt
            .block_on(repo.refreshed(Scopes::all()))
            .expect("a refresh");
        assert_eq!(snapshot.error, None);
    });
    let git = |args: &[&str]| {
        let inv = Invocation::read(args.iter().copied()).pathspec_magic();
        let out = engine
            .rt
            .block_on(repo.run(inv, CancelToken::detached()))
            .expect("git runs");
        assert!(out.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    let log = median(|| git(&["log", "-n", "256", "--format=%H %an %s"]));
    let diff = median(|| git(&["diff"]));
    let find = median(|| assert!(search(engine, "fd", &["--type", "f", "-u"], root) > 1000));
    let grep = median(|| assert!(search(engine, "rg", &["-n", "-uu", "fn main", "."], root) > 0));
    vec![open, refresh, log, diff, find, grep]
}

#[test]
#[ignore = "timings on a real distribution, run by hand on Windows"]
fn wsl_git_timings() {
    // The engine's futures, awaited on this thread, outgrow a test thread's stack on Windows.
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(timings)
        .expect("a thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

fn tracked(list: &[u8]) -> impl Iterator<Item = OsString> + '_ {
    list.split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .take(40)
        .map(|p| ned_git::parse::quoted_path::RepoPath::from_bytes(p).to_os_string())
}

fn change_files(root: &Path) {
    let listed = support::git(root, &["ls-files", "-z"]);
    assert!(listed.status.success());
    for file in tracked(&listed.stdout) {
        let path = root.join(file);
        if !path.is_symlink() {
            std::fs::OpenOptions::new()
                .append(true)
                .open(path)
                .expect("open a tracked file")
                .write_all(b"changed\n")
                .expect("change the tracked file");
        }
    }
}

fn timings() {
    let (Some(distro), Some(tree)) = (
        std::env::var("NED_TEST_WSL_DISTRO")
            .ok()
            .filter(|d| !d.is_empty() && ned_platform::RUNNING_ON_WINDOWS),
        std::env::var_os("NED_WSL_TIMINGS_TREE").map(PathBuf::from),
    ) else {
        eprintln!("NED_TEST_WSL_DISTRO or NED_WSL_TIMINGS_TREE is not set (or not Windows): no timings");
        return;
    };
    let engine = engine(|_| {});
    let vfs = Arc::new(SshVfs::new(SshConfig {
        rt: engine.rt.handle().clone(),
        env: Arc::new(|| std::env::vars_os().collect()),
        control_dir: std::env::temp_dir().join("ned-wsljobs-unused"),
        events: Arc::new(|_| {}),
    }));
    ned_platform::remote::provide(Arc::clone(&vfs));
    let home_name = PathBuf::from(format!("/wsl:{distro}:~"));
    let conn = vfs.connection(&RemoteName::parse(&home_name).expect("a name"));
    let home = engine
        .rt
        .block_on(conn.open())
        .expect("the distribution opens")
        .home
        .to_string_lossy()
        .into_owned();
    // Reserve both destinations before copying. Only this run's directories may be removed.
    let ntfs = support::scratch_in(tree.parent().unwrap_or(&tree), "wsl-git-timings");
    let prefix = format!("{home}/ned-wsl-jobs.");
    let host = |argv: &[OsString]| {
        let out = engine
            .rt
            .block_on(conn.exec(argv, None, &[]))
            .expect("host command runs");
        assert!(out.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    let created = host(&["mktemp".into(), "-d".into(), format!("{prefix}XXXXXXXX").into()]);
    let temp = std::str::from_utf8(&created)
        .expect("the WSL directory name")
        .trim_end();
    assert!(
        temp.strip_prefix(&prefix)
            .is_some_and(|suffix| suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
    );
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        eprintln!("setting up the repositories");
        let setup = r#"set -e
            src=$(wslpath -u "$1")
            cp -r -- "$src" "$2/repo"
            cd "$2/repo"
            git init -q
            git add -A
            git -c user.name=t -c user.email=t@t commit -qm t
            git ls-files -z"#;
        let source = tree.join("crates");
        let windows_tree = ned_platform::path::shown(&source);
        let listed = host(&[
            "sh".into(),
            "-c".into(),
            setup.into(),
            "setup".into(),
            windows_tree.as_ref().into(),
            temp.into(),
        ]);
        let change = r#"set -e
            cd "$1/repo"
            shift
            for file do
                if [ ! -L "$file" ]; then printf 'changed\n' >> "$file"; fi
            done"#;
        let mut args = vec![
            "sh".into(),
            "-c".into(),
            change.into(),
            "change".into(),
            temp.into(),
        ];
        args.extend(tracked(&listed));
        host(&args);
        copy_tree(&source, &ntfs);
        git_ok(&ntfs, &["init", "-q"]);
        git_ok(&ntfs, &["add", "-A"]);
        git_ok(&ntfs, &["commit", "-qm", "t"]);
        change_files(&ntfs);
        let remote_root = PathBuf::from(format!("/wsl:{distro}:{temp}/repo"));
        (rows(&engine, &remote_root), rows(&engine, &ntfs))
    }));
    host(&["rm".into(), "-rf".into(), "--".into(), temp.into()]);
    let (wsl, disk) = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    let names = [
        "open the status buffer (open, first refresh)",
        "refresh the status buffer",
        "git log -n 256",
        "git diff (40 changed files)",
        "list the project's files (fd)",
        "search the project (rg)",
    ];
    eprintln!("| operation | /wsl:{distro} | NTFS | ratio |");
    eprintln!("|---|---|---|---|");
    for ((name, wsl), disk) in names.iter().zip(wsl).zip(disk) {
        let ratio = wsl.as_secs_f64() / disk.as_secs_f64().max(1e-6);
        eprintln!("| {name} | {} | {} | {ratio:.1}x |", ms(wsl), ms(disk));
    }
}
