// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare median user-mode instruction counts for benchmarks shared by two trees.
//! Wall times are informational.

use std::collections::BTreeMap;
use std::env;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ned_platform::perf_counter::ChildInstructions;
use serde_json::json;

use crate::args::Args;
use crate::bench::{self, BenchFn};
use crate::budgets::Budgets;
use crate::cmd::ProcessGroup;
use crate::date;
use crate::repo::Repo;
use crate::report::{self, Status};

const REGRESSION: f64 = 0.03;

const SELF_TEST_SPREAD: f64 = 0.01;

/// Iterations of the self-test's loop: ≈ 10⁹ instructions in a debug build (≈ 106 per iteration).
const SPIN_ITERATIONS: u64 = 10_000_000;

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    if args.flag("self-test") {
        args.finish()?;
        return self_test();
    }
    let local = args.flag("local");
    let base = args.value("base")?;
    let ids = args.positionals()?;
    let base = match (local, base) {
        (true, None) => repo.main_tree().to_path_buf(),
        (false, Some(dir)) => Path::new(&dir)
            .canonicalize()
            .with_context(|| format!("no tree at {dir}"))?,
        _ => {
            return Err(report::usage(
                "usage: perf-ab (--local | --base <dir>) [<B…|all>] | perf-ab --self-test",
            ));
        }
    };
    if base == repo.root {
        println!("perf-ab: the base is this tree; nothing to compare");
        return Ok(Status::Pass);
    }
    let ids = if ids.is_empty() {
        Vec::new()
    } else {
        Budgets::load(repo)?.select(&ids)?
    };
    compare(repo, &base, &ids)
}

fn compare(repo: &Repo, base: &Path, ids: &[String]) -> Result<Status> {
    let (changed, original) = build_both(&repo.root, &repo.target_dir(), base, ids)?;
    if changed.is_empty() && original.is_empty() {
        println!("perf-ab: no benches yet");
        return Ok(Status::Pass);
    }
    let original: BTreeMap<String, &BenchFn> = original.iter().map(|b| (b.label(), b)).collect();
    let runs = env::var("NED_PERF_AB_RUNS")
        .ok()
        .and_then(|n| n.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(3);
    println!(
        "{:<60} {:>14} {:>14} {:>8} {:>9} {:>9}",
        "bench", "base instr", "instr", "delta", "base ms", "ms"
    );
    let mut regressions = Vec::new();
    let mut rows = Vec::new();
    for bench in &changed {
        let label = bench.label();
        let Some(before) = original.get(&label) else {
            println!("{label:<60} new bench, no base to compare");
            continue;
        };
        let (old, old_time) = median_count(repo, before, runs)?;
        let (new, new_time) = median_count(repo, bench, runs)?;
        let delta = (new as f64 - old as f64) / old.max(1) as f64;
        println!(
            "{label:<60} {old:>14} {new:>14} {:>+7.2}% {:>9.1} {:>9.1}",
            delta * 100.0,
            old_time.as_secs_f64() * 1e3,
            new_time.as_secs_f64() * 1e3
        );
        if delta > REGRESSION {
            regressions.push(format!(
                "{label}: +{:.2} % instructions (limit {:.0} %)",
                delta * 100.0,
                REGRESSION * 100.0
            ));
        }
        rows.push(json!({"bench": label, "base": old, "change": new, "delta": delta}));
    }
    for label in original
        .keys()
        .filter(|l| !changed.iter().any(|b| &b.label() == *l))
    {
        println!("{label:<60} gone in this tree");
    }
    let document = json!({
        "date": date::today(),
        "base": base.display().to_string(),
        "runs": runs,
        "benches": rows,
    });
    let path = bench::save_results(repo, "perf-ab", &document)?;
    println!("perf-ab: results in {}", path.display());
    Ok(verdict(rows.len(), &regressions))
}

fn verdict(compared: usize, regressions: &[String]) -> Status {
    if compared == 0 {
        println!("perf-ab: no bench is in both trees; nothing was compared");
        return Status::Inconclusive;
    }
    report::problems("perf-ab", regressions)
}

fn build_both(
    tree: &Path,
    target_dir: &Path,
    base: &Path,
    ids: &[String],
) -> Result<(Vec<BenchFn>, Vec<BenchFn>)> {
    let changed = bench::build(tree, target_dir, &bench::targets(tree, ids)?, ids)?;
    let base_target = base_target_dir(target_dir, base);
    let original = bench::build(base, &base_target, &bench::targets(base, ids)?, ids)?;
    if let Some(shared) = original.iter().find(|o| changed.iter().any(|c| c.exe == o.exe)) {
        bail!(
            "the base and this tree resolve to the same executable {}; perf-ab would compare a binary \
             with itself",
            shared.exe.display()
        );
    }
    Ok((changed, original))
}

/// Never share or seed the base target directory from this tree. Both trees use the same
/// artefact names, so Cargo can mistake a newer binary for a fresh build of older sources
/// and compare a binary with itself.
fn base_target_dir(target_dir: &Path, base: &Path) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    base.hash(&mut hasher);
    let name = base
        .file_name()
        .map_or_else(|| "base".into(), |n| n.to_string_lossy().into_owned());
    target_dir
        .join("perf-ab")
        .join(format!("{name}-{:016x}", hasher.finish()))
}

/// Wall time comes from the median instruction sample.
fn median_count(repo: &Repo, bench: &BenchFn, runs: usize) -> Result<(u64, Duration)> {
    let mut samples = Vec::new();
    for _ in 0..runs {
        // The group's watchdog starts before the counters, so that they count the bench alone.
        let group = ProcessGroup::new()?;
        let counter = ChildInstructions::arm().context("cannot open the instruction counters")?;
        let run = bench::run_one(repo, bench, group, &mut bench.command())?;
        samples.push((counter.read()?, run.elapsed));
    }
    samples.sort_unstable();
    Ok(samples[samples.len() / 2])
}

/// Doubling the loop checks that the counter measures the child instead of the parent.
fn self_test() -> Result<Status> {
    let exe = env::current_exe().context("cannot locate the xtask binary")?;
    let count = |iterations: u64| -> Result<u64> {
        let counter = ChildInstructions::arm()
            .context("cannot open the instruction counters (is kernel.perf_event_paranoid above 2?)")?;
        let out = Command::new(&exe)
            .args(["__spin", &iterations.to_string()])
            .output()?;
        if !out.status.success() {
            bail!("the spin child failed ({})", out.status);
        }
        Ok(counter.read()?)
    };
    let counts: Vec<u64> = (0..5).map(|_| count(SPIN_ITERATIONS)).collect::<Result<_>>()?;
    let (min, max) = (
        counts.iter().min().copied().unwrap_or(0),
        counts.iter().max().copied().unwrap_or(0),
    );
    let spread = (max - min) as f64 / min.max(1) as f64;
    let double = count(2 * SPIN_ITERATIONS)?;
    let ratio = double as f64 / counts[0].max(1) as f64;
    println!("perf-ab --self-test: {SPIN_ITERATIONS} iterations: {counts:?} instructions");
    println!(
        "perf-ab --self-test: spread {:.4} % (limit {:.0} %)",
        spread * 100.0,
        SELF_TEST_SPREAD * 100.0
    );
    println!("perf-ab --self-test: twice the loop counts {ratio:.3} times as many");
    let mut problems = Vec::new();
    if spread > SELF_TEST_SPREAD {
        problems.push(format!(
            "the counts of a fixed loop spread by {:.3} %",
            spread * 100.0
        ));
    }
    if !(1.9..=2.1).contains(&ratio) {
        problems.push(format!(
            "twice the loop counted {ratio:.3} times as many instructions, not about 2"
        ));
    }
    Ok(report::problems("perf-ab --self-test", &problems))
}

pub fn spin(args: Args) -> Result<Status> {
    let [iterations] = args
        .positionals()?
        .try_into()
        .map_err(|_| report::usage("usage: __spin <iterations>"))?;
    let iterations: u64 = iterations
        .parse()
        .map_err(|_| report::usage("the iteration count is a number"))?;
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for i in 0..iterations {
        // Keep the compiler from folding away the loop the counter measures.
        state = black_box(state.rotate_left(5) ^ i.wrapping_mul(0x2545_F491_4F6C_DD1D));
    }
    println!("{state:016x}");
    Ok(Status::Pass)
}
