// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Check libghostty-vt object formats and verify exports against the ned-vt-sys bindings.
//! Only windows-gnu links the test here. macOS and MSVC links require their native SDKs.
//! The wrapper drops rustc's MinGW GCC runtimes because Zig uses UCRT and LLVM's libunwind.
//! Use LLVM's tools on `PATH` because Zig's `objdump` differs.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{CrossCache, CrossTarget, Outcome, Selection, TARGETS, cross_compile, error_lines, fresh_dir};
use crate::cargo::Build;
use crate::repo::Repo;
use crate::{cache, cmd, report};

const BINDINGS: &str = "crates/ned-vt-sys/src/bindings.rs";

/// Leave room for a cold Zig build under load, which can take several minutes.
const BUILD_LIMIT: Duration = Duration::from_secs(30 * 60);

const NAMED: usize = 8;

#[derive(Debug)]
pub(super) struct Vt {
    pub(super) objects: Objects,
    pub(super) link: bool,
}

#[derive(Debug)]
pub(super) enum Objects {
    /// `minos` must allow the oldest supported macOS deployment target.
    MachO {
        cpu: &'static str,
        minos: &'static str,
    },
    Coff {
        format: &'static str,
    },
}

impl Objects {
    fn symbol_prefix(&self) -> &'static str {
        match self {
            Objects::MachO { .. } => "_",
            Objects::Coff { .. } => "",
        }
    }

    fn objdump_args(&self) -> &'static [&'static str] {
        match self {
            Objects::MachO { .. } => &["--macho", "--private-headers"],
            Objects::Coff { .. } => &["--file-headers"],
        }
    }

    pub(super) fn members(&self, objdump: &str) -> Vec<Member> {
        match self {
            Objects::MachO { .. } => macho_members(objdump),
            Objects::Coff { .. } => coff_members(objdump),
        }
    }

    fn expected(&self) -> String {
        match self {
            Objects::MachO { cpu, .. } => self.kind(cpu),
            Objects::Coff { format } => self.kind(format),
        }
    }

    fn kind(&self, kind: &str) -> String {
        match self {
            Objects::MachO { .. } => format!("Mach-O {kind}"),
            Objects::Coff { .. } => kind.to_owned(),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Member {
    pub(super) name: String,
    /// Mach-O: its CPU type (`ARM64`); COFF: its file format (`coff-x86-64`).
    pub(super) kind: Option<String>,
    pub(super) minos: Option<String>,
}

#[derive(Debug)]
pub(super) struct Readers {
    nm: PathBuf,
    objdump: PathBuf,
}

impl Readers {
    pub(super) fn locate() -> Result<Readers> {
        let find = |name: &str| {
            cmd::which(name).with_context(|| {
                format!(
                    "{name} is missing: `check-targets --vt` reads libghostty-vt's archive with LLVM's \
                     llvm-nm and llvm-objdump, which zig does not ship; install LLVM"
                )
            })
        };
        Ok(Readers {
            nm: find("llvm-nm")?,
            objdump: find("llvm-objdump")?,
        })
    }
}

pub(super) fn select(names: &[String]) -> Result<Vec<&'static CrossTarget>> {
    if names.is_empty() {
        return Ok(TARGETS.iter().filter(|t| t.vt.is_some()).collect());
    }
    let targets = super::select(names)?;
    if let Some(target) = targets.iter().find(|t| t.vt.is_none()) {
        let built: Vec<&str> = TARGETS
            .iter()
            .filter(|t| t.vt.is_some())
            .map(|t| t.triple)
            .collect();
        return Err(report::usage(format!(
            "`--vt` cannot build libghostty-vt for {}: it needs MSVC's C runtime and a Windows SDK, which \
             native runners have; `--vt` builds it for {}",
            target.triple,
            built.join(", ")
        )));
    }
    Ok(targets)
}

pub(super) fn check(
    repo: &Repo,
    cache: &CrossCache,
    target: &CrossTarget,
    readers: &Readers,
) -> Result<Outcome> {
    let vt = target
        .vt
        .as_ref()
        .with_context(|| format!("zig builds no libghostty-vt for {}", target.triple))?;
    let log = repo
        .target_dir()
        .join("check-targets")
        .join(format!("vt-{}", target.triple));
    fresh_dir(&log)?;
    // Only the test forces a native link. `--no-run` avoids running a foreign binary.
    let verb: &[&str] = if vt.link {
        &["test", "--no-run"]
    } else {
        &["build"]
    };
    let build_args = [
        "--package",
        "ned-vt-sys",
        "--message-format=json-render-diagnostics",
        "--target",
        target.triple,
    ];
    let mut build = Build::new(repo, verb.iter().chain(&build_args))?;
    let cmd = build.command();
    cache::apply(cmd);
    // Apply the workspace warning policy even though this builds only ned-vt-sys.
    cross_compile(cmd, cache, target, Selection::Workspace);
    if vt.link {
        let variable = target.triple.replace('-', "_").to_uppercase();
        cmd.env(
            format!("CARGO_TARGET_{variable}_LINKER"),
            cache.bin().join(format!("zld-{}", target.zig)),
        );
    }
    println!(
        "\n== check-targets --vt: {}\n$ {}",
        target.triple,
        cmd::describe(cmd)
    );
    let run = cmd::run_bounded(cmd, BUILD_LIMIT, &log)?;
    let fail = |errors: Vec<String>| Outcome::Fail {
        errors,
        log: log.clone(),
    };
    match run.status {
        Some(status) if status.success() => {}
        Some(_) => return Ok(fail(error_lines(&run.log))),
        None => {
            let limit = BUILD_LIMIT.as_secs() / 60;
            return Ok(fail(vec![format!("did not finish within {limit} minutes")]));
        }
    }
    let stdout = log.join("stdout.log");
    let messages =
        fs::read_to_string(&stdout).with_context(|| format!("cannot read {}", stdout.display()))?;
    let Some(archive) = library(&messages).and_then(|(dir, name)| archive(&dir, &name)) else {
        return Ok(fail(vec![
            "ned-vt-sys' build script linked no libghostty-vt archive".to_owned(),
        ]));
    };
    let bindings =
        fs::read_to_string(repo.path(BINDINGS)).with_context(|| format!("cannot read {BINDINGS}"))?;
    let bound = bound_functions(&bindings);
    let nm = cmd::stdout(
        Command::new(&readers.nm)
            .args(["--extern-only", "--defined-only", "--just-symbol-name"])
            .arg(&archive),
    )?;
    let headers = cmd::stdout(
        Command::new(&readers.objdump)
            .args(vt.objects.objdump_args())
            .arg(&archive),
    )?;
    let members = vt.objects.members(&headers);
    let mut problems = problems(
        &vt.objects,
        &bound,
        &exports(&nm, vt.objects.symbol_prefix()),
        &members,
    );
    if vt.link && !linked_test(&messages) {
        problems.push("cargo linked no test of ned-vt-sys".to_owned());
    }
    if !problems.is_empty() {
        return Ok(fail(problems));
    }
    let name = archive.file_name().unwrap_or_default().to_string_lossy();
    let mut found = format!(
        "{}: {name}: {} objects, {}; the {} functions ned-vt-sys binds are defined",
        target.triple,
        members.len(),
        vt.objects.expected(),
        bound.len()
    );
    if let Objects::MachO { minos, .. } = vt.objects {
        found.push_str(&format!("; macOS {minos} and later"));
    }
    if vt.link {
        found.push_str("; tests/link.rs linked by zig");
    }
    println!("{found}");
    Ok(Outcome::Pass(run.elapsed.as_secs_f64()))
}

#[derive(Debug, Deserialize)]
struct Message {
    reason: String,
    #[serde(default)]
    package_id: String,
    #[serde(default)]
    linked_libs: Vec<String>,
    #[serde(default)]
    linked_paths: Vec<String>,
    #[serde(default)]
    target: Option<MessageTarget>,
    #[serde(default)]
    executable: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct MessageTarget {
    name: String,
}

fn messages(output: &str) -> impl Iterator<Item = Message> + '_ {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<Message>(line).ok())
        .filter(|m| m.package_id.contains("ned-vt-sys"))
}

pub(super) fn library(output: &str) -> Option<(PathBuf, String)> {
    messages(output)
        .filter(|m| m.reason == "build-script-executed")
        .find_map(|m| {
            let dir = m.linked_paths.iter().find_map(|p| p.strip_prefix("native="))?;
            let name = m.linked_libs.iter().find_map(|l| l.strip_prefix("static="))?;
            Some((PathBuf::from(dir), name.to_owned()))
        })
}

pub(super) fn linked_test(output: &str) -> bool {
    messages(output).any(|m| {
        m.reason == "compiler-artifact"
            && m.executable.is_some()
            && m.target.is_some_and(|t| t.name == "link")
    })
}

/// Even on windows-gnu, rustc looks for `lib<name>.a`. MSVC uses `<name>.lib`.
pub(super) fn archive(dir: &Path, name: &str) -> Option<PathBuf> {
    [format!("lib{name}.a"), format!("{name}.lib")]
        .into_iter()
        .map(|file| dir.join(file))
        .find(|path| path.is_file())
}

pub(super) fn bound_functions(bindings: &str) -> BTreeSet<&str> {
    bindings
        .split("pub fn ")
        .skip(1)
        .filter_map(|rest| rest.split_once('(').map(|(name, _)| name))
        .filter(|name| name.starts_with("ghostty_"))
        .collect()
}

pub(super) fn exports<'a>(nm: &'a str, prefix: &str) -> BTreeSet<&'a str> {
    nm.lines()
        .filter_map(|line| line.trim().strip_prefix(prefix))
        .filter(|name| name.starts_with("ghostty_"))
        .collect()
}

pub(super) fn problems(
    objects: &Objects,
    bound: &BTreeSet<&str>,
    exports: &BTreeSet<&str>,
    members: &[Member],
) -> Vec<String> {
    let mut problems = Vec::new();
    if members.is_empty() {
        problems.push("llvm-objdump found no object in the archive".to_owned());
    }
    let expected = objects.expected();
    for member in members {
        let name = &member.name;
        let kind = objects.kind(member.kind.as_deref().unwrap_or("of no known kind"));
        if kind != expected {
            problems.push(format!("{name}: {kind}, not {expected}"));
        }
        if let Objects::MachO { minos: oldest, .. } = objects {
            match &member.minos {
                None => problems.push(format!("{name}: names no oldest macOS (LC_BUILD_VERSION)")),
                Some(minos) if newer(minos, oldest) => {
                    problems.push(format!("{name}: needs macOS {minos}, newer than {oldest}"));
                }
                Some(_) => {}
            }
        }
    }
    let missing: Vec<&str> = bound.difference(exports).copied().collect();
    if !missing.is_empty() {
        let verb = if missing.len() == 1 { "is" } else { "are" };
        let mut named = missing.iter().take(NAMED).copied().collect::<Vec<_>>().join(", ");
        if missing.len() > NAMED {
            named.push_str(", …");
        }
        problems.push(format!(
            "{} of the {} functions ned-vt-sys binds {verb} not defined: {named}",
            missing.len(),
            bound.len()
        ));
    }
    problems
}

/// Treat malformed components as newer than any supported component.
pub(super) fn newer(version: &str, than: &str) -> bool {
    fn parts(version: &str) -> [u32; 3] {
        let mut parts = [0; 3];
        for (part, text) in parts.iter_mut().zip(version.split('.')) {
            *part = text.parse().unwrap_or(u32::MAX);
        }
        parts
    }
    parts(version) > parts(than)
}

/// Each Mach-O member starts with `<archive>(<object>):` in `llvm-objdump` output.
/// In `LC_BUILD_VERSION`, `version` describes a tool. Only `LC_VERSION_MIN_MACOSX`
/// uses `version` for the deployment target.
fn macho_members(text: &str) -> Vec<Member> {
    let mut members: Vec<Member> = Vec::new();
    let mut command = "";
    for line in text.lines() {
        if let Some(head) = line.strip_suffix("):") {
            members.push(Member {
                name: file_name(head).to_owned(),
                ..Member::default()
            });
            continue;
        }
        let Some(member) = members.last_mut() else {
            continue;
        };
        let mut words = line.split_whitespace();
        match (words.next(), words.next()) {
            (Some(magic), Some(cpu)) if magic.starts_with("MH_MAGIC") => member.kind = Some(cpu.to_owned()),
            (Some("cmd"), Some(name)) => command = name,
            (Some("minos"), Some(version)) => member.minos = Some(version.to_owned()),
            (Some("version"), Some(version)) if command == "LC_VERSION_MIN_MACOSX" => {
                member.minos = Some(version.to_owned());
            }
            _ => {}
        }
    }
    members
}

fn coff_members(text: &str) -> Vec<Member> {
    text.lines()
        .filter_map(|line| {
            let (head, format) = line.split_once("file format ")?;
            let head = head.trim_end().strip_suffix("):")?;
            Some(Member {
                name: file_name(head).to_owned(),
                kind: Some(format.trim().to_owned()),
                minos: None,
            })
        })
        .collect()
}

/// Zig may use Unix or Windows paths for archive members.
fn file_name(head: &str) -> &str {
    head.rsplit(['(', '/', '\\']).next().unwrap_or(head)
}
