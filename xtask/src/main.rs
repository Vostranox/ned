// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask` exits with 0 on success, 1 on failure, 2 on usage errors and 3 for inconclusive runs.

mod activity;
mod args;
mod bench;
mod bless;
mod budgets;
mod cache;
mod cargo;
mod check_targets;
mod ci;
mod cmd;
mod date;
mod deps;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod dist;
mod doctor;
mod golden;
mod icons;
mod isolated;
mod jobs;
mod keys;
mod keys_to_handles;
mod license;
mod live;
mod lock;
mod new_feature;
mod oracles;
mod packs;
mod perf_ab;
mod png;
mod repo;
mod report;
mod scenarios;
mod skeleton;
mod stubs;
mod syscall_audit;
#[cfg(test)]
mod testdir;
mod tracked;
mod tree;
mod unicode_tables;
mod window_smoke;
mod workspace;

use std::process::ExitCode;

use anyhow::Result;

use crate::args::Args;
use crate::repo::Repo;
use crate::report::{Status, UsageError};

const HELP: &str = "\
usage: cargo xtask <command> [args]

checks
  ci [--full]                       the local gate: fmt, tracked, skeleton, deps, license, no-Zig, clippy,
                                    tests and scenarios of the fast shard, the LuaLS stubs; --full adds
                                    the feature matrix
  tracked                           check root and docs/ entries against xtask/data/tracked.txt
  deps                              crate layers, feature edges, pins and native-build owners
  license                           SPDX headers, licence texts, dependency licences, THIRD_PARTY.d
  skeleton [--check | --write]      the module files listed in xtask/data/modules.txt
  unicode-tables [--write]          check or regenerate the Unicode tables from tests/vectors/lang/data
  stubs [--check]                   rewrite the LuaLS stubs in runtime/lua/meta (--check compares)
  icons [--check]                   refresh Linux icons and desktop display names (--check compares)
  doctor [--ci]                     prerequisites (Rust, git, Zig, counters, lavapipe, sway, grim, …);
                                    --ci for a hosted runner: missing counters only warn, lavapipe and
                                    30 GiB free on the build tree's disk are required

tests and measurements
  scenarios [--fast] [<area>…]      headless scenarios, isolated
  golden (--list | <suite> [-- filters])   golden suite `golden_<suite>`; --list checks oracle provenance
  bless <suite> [-- filters]        regenerate a golden suite
  bench (--report | --gate) <B…|all>       benchmarks against tests/perf/budgets.d
  perf-ab (--local | --base <dir>) [<B…|all>] | perf-ab --self-test
                                    instruction-count A/B per bench; fails on a regression > 3 %
  isolated [--keep] [--config <dir>] -- <cmd>
                                    run a command with a private NED_APPNAME, XDG dirs and HOME
  png [--bless] (<area>… | --all) | png --self-test
                                    rendered PNG goldens against tests/golden/png
  check-targets [--probe | --vt] [<triple>…]
                                    type-check ned for the macOS and Windows targets; `--vt` builds
                                    libghostty-vt by zig for macOS and windows-gnu and reads the archive
  window-smoke <check…>             windowed checks in a private headless sway
  syscall-audit                     no blocking syscall on the core thread after startup.done
  packs [--require-network]         every language pack's grammar built, its queries compiled and its
                                    sample highlighted (network; `skipped (offline)` without, a failure
                                    with --require-network)
  live <suite>…                     tool-dependent live suites (lsp) in a sandboxed HOME, skipped
                                    when their tools are missing

release
  dist [--check] [--tag <tag>]      the Linux archive target/archive/ned-<version>-<arch>-linux.tar.zst:
                                    stripped release builds, the desktop entry, the grammars built on
                                    first use, licences and the crates' licence files, SHA256SUMS;
                                    --check unpacks and checks it, --tag checks the tag names the version;
                                    on macOS ned-<version>-<arch>-macos.zip (macOS 13 and later, signed
                                    ad hoc), on Windows the portable zip ned-<version>-<arch>-windows.zip
                                    (ned-editor.exe, ned.exe, static C runtime); on both --target <triple>
                                    for another architecture's; the macOS zip holds ned.app
  app [--target <triple>]           macOS: ned.app (signed ad hoc) beside the bare ned-editor and ned in
                                    target/dist, without the release's notices

extending
  new-feature <name>                a feature crate crates/ned-<name> from examples/feature-rust, added to
                                    the workspace, ned-app's FEATURES and xtask's tables
  keys-to-handles [--check] [--out <dir>] [<file>…]
                                    key files from command names to ned.cmd handles; without
                                    files the shipped keys and schemes, in place

keys
  keys --check                      every binding in the Lua key files, none made in Rust outside tests;
                                    every scheme names its base and lists the key files it uses";

fn main() -> ExitCode {
    let args = Args::new(std::env::args().skip(1).collect());
    match dispatch(args) {
        Ok(status) => status.exit_code(),
        Err(err) if err.downcast_ref::<UsageError>().is_some() => {
            eprintln!("xtask: {err}");
            ExitCode::from(2)
        }
        Err(err) => {
            eprintln!("xtask: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn dispatch(mut args: Args) -> Result<Status> {
    let Some(command) = args.subcommand() else {
        println!("{HELP}");
        return Ok(Status::Pass);
    };
    if command == "__spin" {
        // The self-test's measured child: nothing else may run before the loop.
        return perf_ab::spin(args);
    }
    let repo = Repo::locate()?;
    bench::restore_interrupted_edit(&repo)?;
    match command.as_str() {
        "ci" => ci::run(&repo, args),
        "tracked" => tracked::run(&repo, args),
        "deps" => deps::run(&repo, args),
        "license" => license::run(&repo, args),
        "skeleton" => skeleton::run(&repo, args),
        "unicode-tables" => unicode_tables::run(&repo, args),
        "doctor" => doctor::run(&repo, args),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        "dist" => dist::run(&repo, args),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        "app" => dist::app::run(&repo, args),
        "scenarios" => scenarios::run(&repo, args),
        "golden" => golden::run(&repo, args),
        "bless" => bless::run(&repo, args),
        "bench" => bench::run(&repo, args),
        "perf-ab" => perf_ab::run(&repo, args),
        "isolated" => isolated::run(&repo, args),
        "png" => png::run(&repo, args),
        "check-targets" => check_targets::run(&repo, args),
        "window-smoke" => window_smoke::run(&repo, args),
        "syscall-audit" => syscall_audit::run(&repo, args),
        "packs" => packs::run(&repo, args),
        "live" => live::run(&repo, args),
        "stubs" => stubs::run(&repo, args),
        "icons" => icons::run(&repo, args),
        "new-feature" => new_feature::run(&repo, args),
        "keys-to-handles" => keys_to_handles::run(&repo, args),
        "keys" => keys::run(&repo, args),
        "help" => {
            println!("{HELP}");
            Ok(Status::Pass)
        }
        other => Err(report::usage(format!(
            "unknown command `{other}`; run `cargo xtask help`"
        ))),
    }
}
