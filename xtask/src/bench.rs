// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Benchmarks are ignored tests named `b<NN>_<what>` for budget `B<NN>`.
//! Absolute budgets were measured on performance cores. Where pinning is available,
//! only parallel benchmarks ending in `_all_cores` may also run on efficiency cores.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::activity::{self, CpuTimes};
use crate::args::Args;
use crate::budgets::{Budgets, Measurement, Verdict, measurements};
use crate::cargo::{self, Build, Graph};
use crate::cmd::{self, ProcessGroup};
use crate::date;
use crate::dist::sha256;
use crate::isolated::{self, Isolation};
use crate::jobs::JobTokens;
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::{cache, lock, workspace};

const BENCH_LIMIT: Duration = Duration::from_secs(600);

const SETTLE_LIMIT: Duration = Duration::from_secs(180);

const BATTERY: &str = "the machine runs on battery (its cores far below their full clock)";

/// Match the pre-run load limit by allowing other processes one busy CPU on average.
const OTHERS_LIMIT: f64 = 1.0;

const ALL_CORES: &str = "_all_cores";

const EMACS_CONFIG: &str = "NED_BENCH_EMACS_D";

const REBUILD: &str = "B28";

const CORE_EDIT: &str = "crates/ned-core/src/lib.rs";

/// Change the crate hash like a function body edit, without introducing a name or warning.
const EDIT: &str = "\nconst _: () = ();\n";

#[derive(Clone, Debug)]
pub struct BenchFn {
    pub package: String,
    pub target: String,
    pub name: String,
    pub exe: PathBuf,
    /// Run from the crate directory to match `cargo test`.
    pub dir: PathBuf,
}

impl BenchFn {
    pub fn label(&self) -> String {
        format!("{}/{}::{}", self.package, self.target, self.name)
    }

    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.args([
            self.name.as_str(),
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .current_dir(&self.dir);
        cmd
    }

    pub fn budget(&self) -> Option<String> {
        budget_of(&self.name)
    }
}

fn budget_of(function: &str) -> Option<String> {
    let last = function.rsplit("::").next()?;
    let digits: String = last
        .strip_prefix('b')?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let rest = &last[1 + digits.len()..];
    (!digits.is_empty() && rest.starts_with('_')).then(|| format!("B{digits}"))
}

/// An empty `ids` selects all budgets.
pub fn targets(tree: &Path, ids: &[String]) -> Result<Vec<(String, String)>> {
    let mut found = Vec::new();
    for info in workspace::CRATES {
        let dir = tree.join("crates").join(info.name).join("tests");
        for file in crate::tree::dir_entries(&dir)? {
            let Some(stem) = file.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                continue;
            };
            if !stem.starts_with("bench_") || file.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let source =
                fs::read_to_string(&file).with_context(|| format!("cannot read {}", file.display()))?;
            let wanted = ids.is_empty()
                || ids
                    .iter()
                    .any(|id| source.contains(&format!("fn {}_", id.to_ascii_lowercase())));
            if wanted {
                found.push((info.name.to_owned(), stem));
            }
        }
    }
    Ok(found)
}

pub fn build(
    tree: &Path,
    target_dir: &Path,
    targets: &[(String, String)],
    ids: &[String],
) -> Result<Vec<BenchFn>> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_package: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (package, target) in targets {
        by_package.entry(package).or_default().push(target);
    }
    let features = required_features(tree)?;
    let mut benches = Vec::new();
    for (package, names) in by_package {
        let mut build = Build::new_in(tree, ["test", "--release", "--no-run", "-p", package])?;
        build.command().env("CARGO_TARGET_DIR", target_dir);
        let mut needed: Vec<&str> = Vec::new();
        for name in &names {
            build.command().args(["--test", name]);
            let key = (package.to_owned(), (*name).to_owned());
            needed.extend(features.get(&key).into_iter().flatten().map(String::as_str));
        }
        if !needed.is_empty() {
            build.command().args(["--features", &needed.join(",")]);
        }
        let executables = build.executables(true)?;
        for target in names {
            let exe = executables
                .get(target)
                .with_context(|| format!("no executable for {package}/{target}"))?;
            for name in functions(exe)? {
                let bench = BenchFn {
                    package: package.to_owned(),
                    target: target.to_owned(),
                    name,
                    exe: exe.clone(),
                    dir: tree.join("crates").join(package),
                };
                if bench.budget().is_some_and(|b| ids.is_empty() || ids.contains(&b)) {
                    benches.push(bench);
                }
            }
        }
    }
    Ok(benches)
}

/// Target names can repeat across packages.
fn required_features(tree: &Path) -> Result<BTreeMap<(String, String), Vec<String>>> {
    Ok(bench_features(&cargo::metadata(tree, Graph::MembersOnly)?))
}

fn bench_features(metadata: &cargo::Metadata) -> BTreeMap<(String, String), Vec<String>> {
    metadata
        .members()
        .flat_map(|p| p.targets.iter().map(move |t| (p, t)))
        .filter(|(_, t)| t.name.starts_with("bench_") && !t.required_features.is_empty())
        .map(|(p, t)| ((p.name.clone(), t.name.clone()), t.required_features.clone()))
        .collect()
}

fn functions(exe: &Path) -> Result<Vec<String>> {
    let listing = cmd::stdout(Command::new(exe).args(["--list", "--ignored", "--format", "terse"]))?;
    Ok(listing
        .lines()
        .filter_map(|line| line.strip_suffix(": test"))
        .map(str::to_owned)
        .collect())
}

pub fn run_one(repo: &Repo, bench: &BenchFn, group: ProcessGroup, cmd: &mut Command) -> Result<cmd::Bounded> {
    let isolation = Isolation::new(repo)?;
    name_emacs_config(cmd);
    isolation.apply(cmd);
    isolated::check_home(cmd)?;
    let limit = env::var("NED_BENCH_TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(BENCH_LIMIT, Duration::from_secs);
    let run = cmd::run_bounded_in(group, cmd, limit, isolation.dir())?;
    match run.status {
        Some(status) if status.success() => Ok(run),
        Some(status) => bail!("{} failed ({status}):\n{}", bench.label(), run.log.trim_end()),
        None => bail!("{} hit its {} s limit", bench.label(), limit.as_secs()),
    }
}

/// B50 needs the account's Emacs config because its private `HOME` has none.
/// The bench copies a pinned commit into its own home.
fn name_emacs_config(cmd: &mut Command) {
    if env::var_os(EMACS_CONFIG).is_none()
        && let Some(home) = isolated::account_home()
    {
        cmd.env(EMACS_CONFIG, home.join(".emacs.d"));
    }
}

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let report_only = args.flag("report");
    let gate = args.flag("gate");
    let ids = args.positionals()?;
    if report_only == gate || ids.is_empty() {
        return Err(report::usage("usage: bench (--report | --gate) <B…|all>"));
    }
    let budgets = Budgets::load(repo)?;
    let ids = budgets.select(&ids)?;
    let measured: Vec<String> = ids
        .iter()
        .filter(|id| budgets.by_id.get(*id).is_some_and(|(budget, _)| budget.applies()))
        .cloned()
        .collect();
    // B28 edits the source, so even `--report` needs the lock.
    let rebuild = measured.iter().any(|id| id == REBUILD);
    let _lock = if gate || rebuild {
        Some(bench_lock()?)
    } else {
        None
    };
    let benches = build(
        &repo.root,
        &repo.target_dir(),
        &targets(&repo.root, &measured)?,
        &measured,
    )?;
    if gate && let Some(why) = wait_until_quiet()? {
        println!("bench --gate: inconclusive: {why}");
        write_results(repo, "gate", &ids, "inconclusive", &[])?;
        return Ok(Status::Inconclusive);
    }
    let mut results = Vec::new();
    let mut failed = Vec::new();
    let mut disturbed = None;
    let cores = performance_cores();
    if let Some(cores) = &cores {
        println!("bench: on the performance cores {cores} (`{ALL_CORES}` functions on every core)");
    }
    for bench in &benches {
        let before = CpuTimes::now();
        let mut cmd = match &cores {
            Some(cores) if !bench.name.ends_with(ALL_CORES) => on_cpus(&bench.command(), cores),
            _ => bench.command(),
        };
        match run_one(repo, bench, ProcessGroup::new()?, &mut cmd) {
            Ok(run) => {
                for measurement in measurements(&run.log) {
                    results.push((bench.label(), measurement));
                }
            }
            Err(err) => {
                eprintln!("xtask: {err:#}");
                failed.push(bench.clone());
            }
        }
        if gate && disturbed.is_none() {
            disturbed = disturbance(before.as_ref())?.map(|why| format!("{why} while {} ran", bench.label()));
        }
    }
    if rebuild {
        let before = CpuTimes::now();
        results.push(("xtask::rebuild_core_edit".to_owned(), rebuild_core_edit(repo)?));
        if gate && disturbed.is_none() {
            disturbed = disturbance(before.as_ref())?.map(|why| format!("{why} while B28's builds ran"));
        }
    }
    let mut status = summarize(&budgets, &ids, &results, &failed);
    if let Some(why) = disturbed {
        println!("bench --gate: inconclusive: {why}");
        status = Status::Inconclusive;
    }
    let verdict = match status {
        Status::Pass => "pass",
        Status::Fail => "fail",
        Status::Inconclusive => "inconclusive",
    };
    write_results(
        repo,
        if gate { "gate" } else { "report" },
        &ids,
        verdict,
        &results,
    )?;
    if !gate && !failed.is_empty() {
        let names: Vec<String> = failed.iter().map(BenchFn::label).collect();
        bail!("{} bench function(s) failed: {}", names.len(), names.join(", "));
    }
    // `--report` records budget misses without failing on them.
    Ok(if gate { status } else { Status::Pass })
}

fn performance_cores() -> Option<String> {
    let hybrid = Path::new("/sys/devices/cpu_atom/cpus");
    if !fs::exists(hybrid).unwrap_or(false) {
        return None;
    }
    let cores = fs::read_to_string("/sys/devices/cpu_core/cpus").ok()?;
    let cores = cores.trim();
    let taskset = Command::new("taskset").arg("--version").output();
    if cores.is_empty() || !taskset.is_ok_and(|out| out.status.success()) {
        println!("bench: a hybrid CPU, but the benches cannot be pinned to its performance cores (taskset)");
        return None;
    }
    Some(cores.to_owned())
}

fn on_cpus(cmd: &Command, cpus: &str) -> Command {
    let mut pinned = Command::new("taskset");
    pinned
        .arg("--cpu-list")
        .arg(cpus)
        .arg(cmd.get_program())
        .args(cmd.get_args());
    if let Some(dir) = cmd.get_current_dir() {
        pinned.current_dir(dir);
    }
    for (name, value) in cmd.get_envs() {
        match value {
            Some(value) => pinned.env(name, value),
            None => pinned.env_remove(name),
        };
    }
    pinned
}

/// B28 times only the incremental rebuild. The first build warms the target directory
/// and the last brings it back in sync with the restored source.
fn rebuild_core_edit(repo: &Repo) -> Result<Measurement> {
    let (path, backup) = (repo.path(CORE_EDIT), edit_backup(repo));
    // Another run may have died while we waited for the bench lock.
    restore_from(&backup, &path)?;
    debug_build(repo)?;
    let took = {
        let _edit = Edit::append(&path, EDIT, &backup)?;
        debug_build(repo)?
    };
    debug_build(repo)?;
    Ok(Measurement {
        budget: REBUILD.to_owned(),
        limit: "rebuild_core_edit".to_owned(),
        value: took.as_secs_f64(),
        unit: "s".to_owned(),
    })
}

/// B28 measures the default dev profile even when the caller disables incremental builds.
fn debug_build(repo: &Repo) -> Result<Duration> {
    let mut build = Build::new(repo, ["build", "-p", "ned", "--bin", "ned-editor"])?;
    build
        .command()
        .env("CARGO_TARGET_DIR", repo.target_dir())
        .env("CARGO_INCREMENTAL", "1");
    let started = Instant::now();
    if !build.succeeds()? {
        bail!("the debug build of ned-editor failed");
    }
    Ok(started.elapsed())
}

fn edit_backup(repo: &Repo) -> PathBuf {
    backup_for(&repo.target_dir(), &repo.path(CORE_EDIT))
}

/// Trees with identical files can share a target directory. Key backups by canonical source path.
fn backup_for(target: &Path, source: &Path) -> PathBuf {
    let source = fs::canonicalize(source).unwrap_or_else(|_| source.to_owned());
    let digest = sha256::hex(source.as_os_str().as_encoded_bytes());
    target.join("xtask").join(format!("b28-{}.orig", &digest[..16]))
}

/// Recover a killed B28 run before dispatch. A live run holds the lock and restores its own edit.
pub fn restore_interrupted_edit(repo: &Repo) -> Result<()> {
    let backup = edit_backup(repo);
    match fs::metadata(&backup) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("cannot check {}", backup.display())),
    }
    let Some(_lock) = lock::try_acquire(&bench_lock_path())? else {
        return Ok(());
    };
    let path = repo.path(CORE_EDIT);
    if restore_from(&backup, &path)? {
        eprintln!("xtask: restored {} from an interrupted B28 run", path.display());
    }
    Ok(())
}

/// Keep both files if the source has other edits.
fn restore_from(backup: &Path, path: &Path) -> Result<bool> {
    let original = match fs::read(backup) {
        Ok(original) => original,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", backup.display())),
    };
    let current = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut edited = original.clone();
    edited.extend_from_slice(EDIT.as_bytes());
    let restored = if current == edited {
        fs::write(path, original).with_context(|| format!("cannot restore {}", path.display()))?;
        true
    } else if current == original {
        false
    } else {
        eprintln!(
            "xtask: {} changed since an interrupted B28 run; its original is kept in {}",
            path.display(),
            backup.display()
        );
        return Ok(false);
    };
    fs::remove_file(backup).with_context(|| format!("cannot remove {}", backup.display()))?;
    Ok(restored)
}

/// Give the restored file a fresh mtime so Cargo sees the undo as another edit.
struct Edit {
    path: PathBuf,
    original: Vec<u8>,
    backup: PathBuf,
}

impl Edit {
    /// An existing backup may be the only original after a conflicting edit.
    fn append(path: &Path, text: &str, backup: &Path) -> Result<Edit> {
        match fs::symlink_metadata(backup) {
            Ok(_) => bail!(
                "{} holds the original of {} from an interrupted B28 run, and the file changed since; \
                 keep what you want of the two, then remove the backup",
                backup.display(),
                path.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("cannot check {}", backup.display())),
        }
        let original = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        if let Some(dir) = backup.parent() {
            fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        // Only publish a complete backup so recovery cannot restore a partial file.
        let partial = backup.with_extension("partial");
        fs::write(&partial, &original).with_context(|| format!("cannot write {}", partial.display()))?;
        fs::rename(&partial, backup).with_context(|| format!("cannot write {}", backup.display()))?;
        let mut edited = original.clone();
        edited.extend_from_slice(text.as_bytes());
        fs::write(path, &edited).with_context(|| format!("cannot edit {}", path.display()))?;
        Ok(Edit {
            path: path.to_owned(),
            original,
            backup: backup.to_owned(),
        })
    }
}

impl Drop for Edit {
    fn drop(&mut self) {
        match fs::write(&self.path, &self.original) {
            Ok(()) => {
                let _ = fs::remove_file(&self.backup);
            }
            Err(e) => eprintln!(
                "bench: cannot restore {} (its original is in {}): {e}",
                self.path.display(),
                self.backup.display()
            ),
        }
    }
}

fn summarize(
    budgets: &Budgets,
    ids: &[String],
    results: &[(String, Measurement)],
    failed: &[BenchFn],
) -> Status {
    let mut status = Status::Pass;
    for id in ids {
        let Some((budget, file)) = budgets.by_id.get(id) else {
            continue;
        };
        println!("{id}  {}  [{}]", budget.title, budget.gate);
        if !budget.applies() {
            println!(
                "  not applicable on {} (os = {})",
                env::consts::OS,
                budget.os.as_deref().unwrap_or_default().join(", ")
            );
            continue;
        }
        for bench in failed.iter().filter(|b| b.budget().as_ref() == Some(id)) {
            println!(
                "  {:<26} {:>12} {:<6} {:<24} FAILED  {}",
                "-",
                "-",
                "",
                "",
                bench.label()
            );
            status = status.and(Status::Fail);
        }
        let mine: Vec<&(String, Measurement)> = results.iter().filter(|(_, m)| &m.budget == id).collect();
        if mine.is_empty() {
            println!(
                "  no measurement yet (first measured by {})",
                file.trim_end_matches(".toml")
            );
            status = status.and(Status::Fail);
            continue;
        }
        for limit in budget.limits_here() {
            let bound = limit.describe();
            let reported: Vec<_> = mine.iter().filter(|(_, m)| m.limit == limit.name).collect();
            if reported.is_empty() {
                println!(
                    "  {:<26} {:>12} {:<6} {bound:<24} not measured",
                    limit.name, "-", ""
                );
                status = status.and(Status::Fail);
            }
            for (bench, m) in reported {
                let verdict = limit.verdict(m);
                print_measurement(m, &bound, verdict, bench);
                if verdict != Verdict::Within {
                    status = status.and(Status::Fail);
                }
            }
        }
        let unknown = mine
            .iter()
            .filter(|(_, m)| budget.limits_here().all(|l| l.name != m.limit));
        for (bench, m) in unknown {
            print_measurement(m, "no such limit", Verdict::Unknown, bench);
            status = status.and(Status::Fail);
        }
    }
    status
}

fn print_measurement(m: &Measurement, bound: &str, verdict: Verdict, bench: &str) {
    let word = match verdict {
        Verdict::Within => "ok",
        Verdict::Exceeded => "OVER",
        Verdict::Unknown => "UNKNOWN",
    };
    println!(
        "  {:<26} {:>12} {:<6} {bound:<24} {word:<7} {bench}",
        m.limit,
        significant(m.value),
        m.unit
    );
}

/// Display four significant digits or all integer digits if longer. Keep full precision in JSON.
fn significant(value: f64) -> String {
    if value == 0.0 || !value.is_finite() {
        return value.to_string();
    }
    let magnitude = value.abs().log10().floor() as i32;
    let decimals = usize::try_from(3 - magnitude).unwrap_or(0);
    let text = format!("{value:.decimals$}");
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        text
    }
}

fn write_results(
    repo: &Repo,
    mode: &str,
    ids: &[String],
    verdict: &str,
    results: &[(String, Measurement)],
) -> Result<()> {
    let measured: Vec<_> = results
        .iter()
        .map(|(bench, m)| {
            json!({
                "bench": bench,
                "budget": m.budget,
                "limit": m.limit,
                "value": m.value,
                "unit": m.unit,
            })
        })
        .collect();
    let document = json!({
        "mode": mode,
        "date": date::today(),
        "budgets": ids,
        "verdict": verdict,
        "measurements": measured,
    });
    let path = save_results(repo, &format!("bench-{mode}"), &document)?;
    println!("bench: results in {}", path.display());
    Ok(())
}

pub fn save_results(repo: &Repo, kind: &str, document: &serde_json::Value) -> Result<PathBuf> {
    let dir = repo.path("tests/perf/results");
    fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let path = dir.join(format!("{}-{kind}.json", date::timestamp()));
    fs::write(&path, serde_json::to_string_pretty(document)?)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

fn bench_lock_path() -> PathBuf {
    cache::root().join("locks").join("bench.lock")
}

fn bench_lock() -> Result<File> {
    let path = bench_lock_path();
    lock::acquire(
        &path,
        &format!("bench: waiting for another gate or B28 run ({})", path.display()),
    )
}

fn wait_until_quiet() -> Result<Option<String>> {
    let settle = env::var("NED_GATE_SETTLE")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(SETTLE_LIMIT, Duration::from_secs);
    let started = Instant::now();
    loop {
        let load = activity::load_average();
        let busy = JobTokens::in_use()?;
        let why = match load {
            None => Some("this system reports no load average".to_owned()),
            Some(_) if activity::on_battery() => Some(BATTERY.to_owned()),
            Some((load, what)) if load > 1.0 => Some(format!("{what} is {load:.2} (> 1)")),
            Some(_) if busy > 0 => Some(format!("another build holds {busy} job token(s)")),
            Some(_) => None,
        };
        let Some(why) = why else { return Ok(None) };
        if load.is_none() || started.elapsed() >= settle {
            return Ok(Some(why));
        }
        println!("bench --gate: waiting for a quiet machine: {why}");
        thread::sleep(Duration::from_secs(10));
    }
}

fn disturbance(before: Option<&CpuTimes>) -> Result<Option<String>> {
    let busy = JobTokens::in_use()?;
    if busy > 0 {
        return Ok(Some(format!("another build held {busy} job token(s)")));
    }
    if activity::on_battery() {
        return Ok(Some(BATTERY.to_owned()));
    }
    let Some((before, now)) = before.zip(CpuTimes::now()) else {
        return Ok(Some("this system reports no CPU times".to_owned()));
    };
    let others = now.others_since(before);
    Ok((others > OTHERS_LIMIT)
        .then(|| format!("other processes kept {others:.2} CPUs busy (> {OTHERS_LIMIT})")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn b50_reads_the_users_emacs_configuration_beside_its_private_home() {
        let repo = Repo::locate().unwrap();
        let mut cmd = Command::new("true");
        name_emacs_config(&mut cmd);
        Isolation::new(&repo).unwrap().apply(&mut cmd);
        let set = |var: &str| {
            cmd.get_envs()
                .find(|(name, _)| *name == var)
                .and_then(|(_, value)| value)
                .map(PathBuf::from)
        };
        let account = isolated::account_home().expect("the account has a home");
        assert_ne!(
            set("HOME").as_deref(),
            Some(account),
            "the bench's home is private"
        );
        let expected = env::var_os(EMACS_CONFIG).map_or_else(|| account.join(".emacs.d"), PathBuf::from);
        let config = set(EMACS_CONFIG).or_else(|| env::var_os(EMACS_CONFIG).map(PathBuf::from));
        assert_eq!(config, Some(expected));
    }

    #[test]
    fn the_core_edit_is_undone_even_after_a_kill() {
        let dir = TestDir::new("b28-edit");
        let (file, backup) = (
            dir.path().join("lib.rs"),
            dir.path().join("target/xtask/lib.rs.orig"),
        );
        dir.write(&file, "pub fn f() {}\n");
        drop(Edit::append(&file, EDIT, &backup).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), "pub fn f() {}\n");
        assert!(!backup.exists(), "a finished run leaves no backup");
        std::mem::forget(Edit::append(&file, EDIT, &backup).unwrap());
        assert!(
            fs::read_to_string(&file).unwrap().ends_with(EDIT),
            "killed while edited"
        );
        assert!(restore_from(&backup, &file).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), "pub fn f() {}\n");
        assert!(!restore_from(&backup, &file).unwrap(), "restored once");
    }

    #[test]
    fn trees_sharing_a_target_directory_keep_their_own_backups() {
        let dir = TestDir::new("b28-shared");
        let target = dir.path().join("target");
        let (a, b) = (dir.path().join("a/lib.rs"), dir.path().join("b/lib.rs"));
        dir.write(&a, "pub fn f() {}\n");
        dir.write(&b, "pub fn f() {}\n");
        let (backup_a, backup_b) = (backup_for(&target, &a), backup_for(&target, &b));
        assert_ne!(backup_a, backup_b);
        std::mem::forget(Edit::append(&a, EDIT, &backup_a).unwrap());
        assert!(!restore_from(&backup_b, &b).unwrap());
        assert!(backup_a.exists(), "tree b left tree a's backup alone");
        assert!(restore_from(&backup_a, &a).unwrap());
        assert_eq!(fs::read_to_string(&a).unwrap(), "pub fn f() {}\n");
    }

    #[test]
    fn a_kept_backup_refuses_a_new_edit() {
        let dir = TestDir::new("b28-retry");
        let (file, backup) = (dir.path().join("lib.rs"), dir.path().join("lib.rs.orig"));
        dir.write(&file, "pub fn f() {}\n");
        std::mem::forget(Edit::append(&file, EDIT, &backup).unwrap());
        dir.write(&file, "pub fn g() {}\n");
        assert!(!restore_from(&backup, &file).unwrap());
        let err = Edit::append(&file, EDIT, &backup).err().expect("refused");
        assert!(format!("{err:#}").contains("interrupted B28 run"), "{err:#}");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "pub fn f() {}\n");
        assert_eq!(fs::read_to_string(&file).unwrap(), "pub fn g() {}\n");
    }
}
