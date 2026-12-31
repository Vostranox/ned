// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Fixture setup and the engine share an isolated Git configuration.

#![allow(dead_code, reason = "each test binary uses a part of the support")]

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ned_base::{Clock, CpuPool, PoolConfig, RealClock};
use ned_git::{GitConfig, GitDeps, GitService, ProgramTrust, Programs, RepoEvent, RepoHandle};
use ned_platform::watch::WatchHub;
use ned_proc::{EnvPolicy, Jobs};
use tokio::runtime::Runtime;

pub fn testdata() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/git")
}

/// Owns a fixture tree and removes it on drop, including sibling repositories.
pub struct Scratch {
    root: PathBuf,
    path: PathBuf,
}

impl Scratch {
    pub fn subdir(mut self, name: &str) -> Self {
        self.path.push(name);
        self
    }
}

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.root)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("could not remove {}: {err}", self.root.display());
        }
    }
}

/// Exclusively reserve a new directory. Never remove a directory left by another run.
pub fn scratch_in(parent: &Path, name: &str) -> Scratch {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let parent = ned_platform::path::canonical(parent).expect("scratch parent");
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = parent.join(format!("git-{name}-{}-{n}", std::process::id()));
        match std::fs::create_dir(&root) {
            Ok(()) => {
                return Scratch {
                    path: root.clone(),
                    root,
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("cannot create {}: {e}", root.display()),
        }
    }
}

pub fn scratch(name: &str) -> Scratch {
    let parent = Path::new(env!("CARGO_TARGET_TMPDIR"));
    std::fs::create_dir_all(parent).expect("scratch parent");
    scratch_in(parent, name)
}

pub fn fixture(script: &str, dir: &Path) {
    let path = testdata().join("fixtures").join(format!("{script}.sh"));
    // On Windows the fixtures run under Git's `sh`, which expects forward slashes.
    let posix = |path: &Path| path.to_string_lossy().replace('\\', "/");
    let status = Command::new(ned_platform::test_tools::posix_sh())
        .arg(posix(&path))
        .arg(posix(dir))
        .env_clear()
        .envs(base_env())
        .envs(ned_platform::test_tools::posix_env())
        .env_remove("CDPATH")
        .status()
        .expect("sh runs");
    assert!(status.success(), "fixture {script} failed");
}

pub fn open_fixture(script: &str, name: &str, engine: &Engine) -> (RepoHandle, Scratch) {
    let root = scratch(name);
    fixture(script, &root);
    let dir = root.subdir(script);
    let repo = engine
        .rt
        .block_on(engine.service.open(&dir))
        .expect("the fixture opens");
    (repo, dir)
}

pub fn install_hook(dir: &Path, name: &str, script: &str) -> PathBuf {
    let hooks = dir.join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("the hooks directory");
    let hook = hooks.join(name);
    std::fs::write(&hook, script).expect("the hook");
    // Git for Windows runs a hook through its own sh by the `#!` line, with no mode to set.
    ned_platform::test_tools::set_mode(&hook, 0o755).expect("executable");
    hook
}

fn isolation() -> Vec<(OsString, OsString)> {
    [
        ("GIT_CONFIG_GLOBAL", testdata().join("gitconfig").into_os_string()),
        ("GIT_CONFIG_NOSYSTEM", "1".into()),
        ("GIT_AUTHOR_NAME", "Research Bot".into()),
        ("GIT_AUTHOR_EMAIL", "research@example.invalid".into()),
        ("GIT_COMMITTER_NAME", "Research Bot".into()),
        ("GIT_COMMITTER_EMAIL", "research@example.invalid".into()),
        ("GIT_AUTHOR_DATE", "2026-01-02T10:00:00+0900".into()),
        ("GIT_COMMITTER_DATE", "2026-01-02T10:00:00+0900".into()),
    ]
    .into_iter()
    .map(|(name, value)| (OsString::from(name), value))
    .collect()
}

pub fn base_env() -> Vec<(OsString, OsString)> {
    std::env::vars_os()
        .filter(|(name, _)| {
            !name
                .as_encoded_bytes()
                .get(..4)
                .is_some_and(|s| s.eq_ignore_ascii_case(b"GIT_"))
        })
        .chain(isolation())
        .collect()
}

pub fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(dir).env_clear().envs(base_env());
    command
}

pub fn git(dir: &Path, args: &[&str]) -> Output {
    git_command(dir).args(args).output().expect("git runs")
}

pub const COMMITTED: u64 = 1_600_000_000;
pub const CHANGED: u64 = 1_600_000_100;

/// A file with the index's own timestamp can be hashed again on every status read
/// because ned disables optional locks and automatic index refreshes.
#[allow(
    clippy::disallowed_types,
    reason = "the fixture is built on the test's thread, never on the core"
)]
pub fn aged(path: &Path, secs: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("a file")
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .expect("an mtime");
}

pub fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Detached Git maintenance makes benchmark instruction counts depend on when it exits.
pub fn no_auto_maintenance(root: &Path) {
    git_ok(root, &["config", "maintenance.auto", "false"]);
    git_ok(root, &["config", "gc.auto", "0"]);
}

pub fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

pub fn forty_thousand_lines() -> (String, String) {
    let mut base = String::new();
    let mut now = String::new();
    for i in 0..40_000 {
        let line = format!("    let value_{i} = compute({i}, \"line {i}\");\n");
        base.push_str(&line);
        match i % 200 {
            0 => {
                let _ = writeln!(now, "    let value_{i} = changed({i});");
            }
            67 => {
                now.push_str(&line);
                let _ = writeln!(now, "    added_{i}();");
            }
            133 => {}
            _ => now.push_str(&line),
        }
    }
    (base, now)
}

pub fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("ned-test-git")
        .enable_all()
        .build()
        .expect("a runtime")
}

/// The actor can run only when the test yields to it.
pub fn driven_runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

#[derive(Default)]
pub struct Answer(AtomicBool);

impl ProgramTrust for Answer {
    fn trusted(&self, _: PathBuf, _: Arc<Programs>) -> futures_util::future::BoxFuture<'static, bool> {
        let yes = self.0.load(Ordering::SeqCst);
        Box::pin(async move { yes })
    }
}

pub struct Engine {
    answer: Arc<Answer>,
    pub rt: Runtime,
    pub service: GitService,
    pub watch: WatchHub,
    pub jobs: Jobs,
    pub cpu: CpuPool,
    pub env: Arc<EnvPolicy>,
}

impl Engine {
    pub fn trust_repositories(&self) {
        self.answer.0.store(true, Ordering::SeqCst);
        self.rt.block_on(self.service.trust_changed());
    }
}

/// Index upkeep is off by default because background writes disturb test counts.
pub fn engine(configure: impl FnOnce(&mut GitConfig)) -> Engine {
    engine_on(runtime(), configure)
}

pub fn engine_on(rt: Runtime, configure: impl FnOnce(&mut GitConfig)) -> Engine {
    start_engine(rt, base_env(), Arc::new(RealClock), None, configure)
}

pub fn engine_with_env(base: Vec<(OsString, OsString)>, configure: impl FnOnce(&mut GitConfig)) -> Engine {
    engine_with_clock(base, Arc::new(RealClock), configure)
}

pub fn engine_with_clock(
    base: Vec<(OsString, OsString)>,
    clock: Arc<dyn Clock>,
    configure: impl FnOnce(&mut GitConfig),
) -> Engine {
    start_engine(runtime(), base, clock, None, configure)
}

pub fn engine_with_watch(
    rt: Runtime,
    clock: Arc<dyn Clock>,
    watch: WatchHub,
    configure: impl FnOnce(&mut GitConfig),
) -> Engine {
    start_engine(rt, base_env(), clock, Some(watch), configure)
}

fn start_engine(
    rt: Runtime,
    base: Vec<(OsString, OsString)>,
    clock: Arc<dyn Clock>,
    watch: Option<WatchHub>,
    configure: impl FnOnce(&mut GitConfig),
) -> Engine {
    // Parallel watches and Git processes can exhaust macOS's 256 descriptors per test.
    static RAISED: std::sync::Once = std::sync::Once::new();
    RAISED.call_once(|| {
        let _ = ned_platform::raise_fd_limit(ned_platform::FD_LIMIT);
    });
    let watch = watch.unwrap_or_else(|| WatchHub::start(Arc::clone(&clock)).expect("the watch hub starts"));
    let env = Arc::new(EnvPolicy::new(base));
    let jobs = Jobs::start(rt.handle().clone(), Arc::clone(&env)).expect("the job service starts");
    let cpu = CpuPool::new(PoolConfig::small());
    let mut config = GitConfig {
        local_config_only: true,
        index_quiet: None,
        ..GitConfig::default()
    };
    configure(&mut config);
    let answer = Arc::new(Answer::default());
    let deps = GitDeps {
        trust: answer.clone(),
        rt: rt.handle().clone(),
        cpu: cpu.clone(),
        jobs: jobs.clone(),
        watch: watch.clone(),
        clock,
    };
    Engine {
        answer,
        service: GitService::new(deps, config),
        rt,
        watch,
        jobs,
        cpu,
        env,
    }
}

pub fn wait_until(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

pub fn wait_for_busy(engine: &Engine, events: &mut tokio::sync::broadcast::Receiver<RepoEvent>) -> PathBuf {
    engine.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let RepoEvent::Busy { lock, .. } = events.recv().await.expect("repository event") {
                    return lock;
                }
            }
        })
        .await
        .expect("the write encountered a held lock")
    })
}

pub fn golden(relative: &str, actual: &str) {
    let path = testdata().join(relative);
    if std::env::var_os("NED_BLESS").is_some_and(|v| v == "1") {
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("the golden directory");
        std::fs::write(&path, actual).expect("the golden is written");
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{}: {err} (bless with NED_BLESS=1)", path.display()));
    if expected != actual {
        let first = expected
            .lines()
            .zip(actual.lines())
            .position(|(e, a)| e != a)
            .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
        panic!(
            "{} differs from line {}:\n--- expected\n{}\n--- actual\n{}",
            path.display(),
            first + 1,
            expected
                .lines()
                .skip(first)
                .take(8)
                .collect::<Vec<_>>()
                .join("\n"),
            actual.lines().skip(first).take(8).collect::<Vec<_>>().join("\n"),
        );
    }
}
