// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Checks build and test prerequisites. Hosted runners lack instruction counters and a GPU,
//! so `--ci` tolerates missing counters and requires lavapipe.

use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::Result;
use ned_platform::perf_counter::ChildInstructions;

use crate::args::Args;
use crate::cache;
use crate::cmd;
use crate::oracles;
use crate::repo::Repo;
use crate::report::Status;
use crate::window_smoke;

#[path = "../../crates/ned-vt-sys/build/toolchain.rs"]
pub mod toolchain;

// Build scripts have no test target, so run the build script's tests here.
#[cfg(test)]
#[allow(
    dead_code,
    reason = "only the pure and offline parts of the build script are exercised"
)]
#[path = "../../crates/ned-vt-sys/build.rs"]
mod ghostty_build;

use toolchain::{Choice, Release};

/// The oldest Rust that builds ned: `rust-version` in `Cargo.toml`.
const RUST_VERSION: (u32, u32) = (1, 90);

/// Must match `ned-vt-sys`.
const ZIG_VERSION: &str = "0.16.0";

const PROVENANCE: &str = "vendor/libghostty-vt/PROVENANCE.toml";

/// An unknown digest is fine. The build cache already keys on the binary digest.
const KNOWN_ZIG_SHA256: &[(&str, &str)] = &[(
    "9640c29ae441820b37f09052fc32ece316e7587b5a8c9d0df61aa558e2d4f336",
    "Manjaro extra/zig 0.16.0",
)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Host {
    Laptop,
    Ci,
}

impl Host {
    /// The fast CI shard alone writes about 20 GB of test executables.
    fn min_free_gib(self) -> u64 {
        match self {
            Host::Laptop => 20,
            Host::Ci => 30,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Ok,
    Note,
    Warn,
    Fail,
}

struct Finding {
    level: Level,
    item: &'static str,
    detail: String,
}

fn finding(level: Level, item: &'static str, detail: impl Into<String>) -> Finding {
    Finding {
        level,
        item,
        detail: detail.into(),
    }
}

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let host = if args.flag("ci") { Host::Ci } else { Host::Laptop };
    args.finish()?;
    let mut findings = vec![
        rust(),
        git(),
        zig(repo),
        fontconfig(),
        counters(host),
        lavapipe(host),
    ];
    findings.extend(
        window_smoke::TOOLS
            .iter()
            .map(|&(program, purpose, package)| tool(program, purpose, package)),
    );
    findings.push(finding(
        Level::Note,
        "sccache",
        "not used: package copies reuse a reflink copy of the main tree's warm target directory",
    ));
    findings.push(oracles_finding(repo)?);
    findings.push(disk(repo, host));
    findings.push(finding(
        Level::Note,
        "caches",
        format!("shared build caches in {}", cache::root().display()),
    ));
    for f in &findings {
        let tag = match f.level {
            Level::Ok => "ok",
            Level::Note => "note",
            Level::Warn => "WARN",
            Level::Fail => "FAIL",
        };
        println!("{tag:<5} {:<12} {}", f.item, f.detail);
    }
    let failed = findings.iter().filter(|f| f.level == Level::Fail).count();
    let warned = findings.iter().filter(|f| f.level == Level::Warn).count();
    println!("doctor: {failed} failure(s), {warned} warning(s)");
    Ok(Status::from_success(failed == 0))
}

fn version_of(program: &str, args: &[&str]) -> Option<String> {
    cmd::stdout(Command::new(program).args(args))
        .ok()
        .map(|out| out.trim().to_owned())
}

fn rust_version(rustc: &str) -> Option<(u32, u32)> {
    let mut parts = rustc.strip_prefix("rustc ")?.split(['.', ' ', '-']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

fn rust() -> Finding {
    let rustc = version_of("rustc", &["--version"]).unwrap_or_default();
    if rust_version(&rustc).is_none_or(|found| found < RUST_VERSION) {
        let (major, minor) = RUST_VERSION;
        return finding(
            Level::Fail,
            "rust",
            format!("need rustc {major}.{minor} or newer, found `{rustc}`"),
        );
    }
    let missing: Vec<&str> = [
        ("clippy", ["clippy", "--version"]),
        ("rustfmt", ["fmt", "--version"]),
    ]
    .into_iter()
    .filter(|(_, args)| version_of("cargo", args).is_none())
    .map(|(name, _)| name)
    .collect();
    if missing.is_empty() {
        finding(Level::Ok, "rust", format!("{rustc} with clippy and rustfmt"))
    } else {
        finding(
            Level::Fail,
            "rust",
            format!("missing components: {}", missing.join(", ")),
        )
    }
}

fn git() -> Finding {
    match version_of("git", &["--version"]) {
        Some(v) => finding(Level::Ok, "git", v),
        None => finding(
            Level::Fail,
            "git",
            "git is missing (fixture repositories, `git merge-file`): install git",
        ),
    }
}

/// GNU tar needs `xz` for `.tar.xz` archives. The bsdtar on macOS and Windows does not.
const FETCH_TOOLS: &[&str] = if cfg!(any(windows, target_os = "macos")) {
    &["curl", "tar"]
} else {
    &["curl", "tar", "xz"]
};

fn zig(repo: &Repo) -> Finding {
    let skipped = match toolchain::choose(ZIG_VERSION) {
        Ok(Choice::Installed { binary, .. }) => return installed_zig(&binary),
        Ok(Choice::Download { skipped }) => skipped,
        Err(why) => return finding(Level::Fail, "zig", why),
    };
    let release = fs::read_to_string(repo.path(PROVENANCE))
        .map_err(|err| format!("cannot read {PROVENANCE}: {err}"))
        .and_then(|provenance| Release::pinned(&provenance, env::consts::ARCH, env::consts::OS, ZIG_VERSION));
    let missing: Vec<&str> = FETCH_TOOLS
        .iter()
        .copied()
        .filter(|tool| cmd::which(tool).is_none())
        .collect();
    downloaded_zig(&skipped, release, &cache::toolchains(), &missing)
}

fn downloaded_zig(skipped: &str, release: Result<Release, String>, root: &Path, missing: &[&str]) -> Finding {
    let release = match release {
        Ok(release) => release,
        Err(why) => {
            return finding(
                Level::Fail,
                "zig",
                format!(
                    "{skipped}, and no Zig {ZIG_VERSION} can be downloaded ({why}): install it, or set ZIG"
                ),
            );
        }
    };
    let exe = release.exe(root);
    if exe.is_file() {
        match toolchain::probe(&exe, ZIG_VERSION) {
            Ok(_) => finding(
                Level::Ok,
                "zig",
                format!("{ZIG_VERSION} downloaded to {}; {skipped}", exe.display()),
            ),
            Err(why) => finding(Level::Fail, "zig", format!("{} {why}", exe.display())),
        }
    } else if missing.is_empty() {
        finding(
            Level::Note,
            "zig",
            format!(
                "{skipped}: the first build downloads {} into {}",
                release.url,
                root.display()
            ),
        )
    } else {
        finding(
            Level::Fail,
            "zig",
            format!(
                "{skipped}, and downloading {} needs {} on PATH: install {}, or Zig {ZIG_VERSION}",
                release.url,
                FETCH_TOOLS.join(", "),
                missing.join(" and ")
            ),
        )
    }
}

fn installed_zig(path: &Path) -> Finding {
    let digest = cmd::stdout(Command::new("sha256sum").arg(path))
        .map_err(|err| format!("{err:#}"))
        .and_then(|out| {
            out.split_whitespace()
                .next()
                .map(str::to_owned)
                .ok_or_else(|| "sha256sum printed nothing".to_owned())
        });
    zig_digest_finding(digest)
}

fn zig_digest_finding(digest: Result<String, String>) -> Finding {
    let digest = match digest {
        Ok(digest) => digest,
        Err(why) => {
            return finding(
                Level::Warn,
                "zig",
                format!("{ZIG_VERSION}, whose sha256 cannot be computed ({why})"),
            );
        }
    };
    match KNOWN_ZIG_SHA256.iter().find(|(sha, _)| *sha == digest) {
        Some((_, origin)) => finding(
            Level::Ok,
            "zig",
            format!("{ZIG_VERSION} ({origin}), sha256 {digest}"),
        ),
        None => finding(
            Level::Warn,
            "zig",
            format!("{ZIG_VERSION} with an unrecorded sha256 {digest}: libghostty prebuilds will be rebuilt"),
        ),
    }
}

fn fontconfig() -> Finding {
    match version_of("pkg-config", &["--modversion", "fontconfig"]) {
        Some(v) => finding(Level::Ok, "fontconfig", format!("{v} (pkg-config)")),
        None => finding(
            Level::Fail,
            "fontconfig",
            "pkg-config cannot find fontconfig: install pkgconf and fontconfig",
        ),
    }
}

fn counters(host: Host) -> Finding {
    match ChildInstructions::arm() {
        Ok(_) => finding(
            Level::Ok,
            "counters",
            "perf_event_open counts child instructions (perf-ab)",
        ),
        Err(err) => {
            let paranoid = fs::read_to_string("/proc/sys/kernel/perf_event_paranoid").unwrap_or_default();
            counters_missing(
                host,
                format!(
                    "perf_event_open failed ({err}); kernel.perf_event_paranoid = {}",
                    paranoid.trim()
                ),
            )
        }
    }
}

fn counters_missing(host: Host, why: String) -> Finding {
    match host {
        Host::Laptop => finding(Level::Fail, "counters", why),
        Host::Ci => finding(
            Level::Warn,
            "counters",
            format!("{why}; hosted runners have none, so perf-ab runs only where they exist"),
        ),
    }
}

fn lavapipe(host: Host) -> Finding {
    match crate::png::lavapipe_manifest() {
        Some(manifest) => finding(
            Level::Ok,
            "lavapipe",
            format!(
                "the lavapipe Vulkan ICD is installed ({}; PNG goldens)",
                manifest.display()
            ),
        ),
        None => lavapipe_missing(host),
    }
}

fn lavapipe_missing(host: Host) -> Finding {
    match host {
        Host::Laptop => finding(
            Level::Warn,
            "lavapipe",
            "not installed (the package vulkan-swrast on Arch, mesa-vulkan-drivers on Ubuntu); the PNG \
             goldens use the default adapter until then",
        ),
        Host::Ci => finding(
            Level::Fail,
            "lavapipe",
            "not installed (mesa-vulkan-drivers on Ubuntu): a runner has no other adapter, and the fast \
             shard's offscreen renders need one",
        ),
    }
}

fn tool(program: &'static str, purpose: &str, package: &str) -> Finding {
    match cmd::which(program) {
        Some(path) => finding(
            Level::Ok,
            program,
            format!("{} ({purpose} for `cargo xtask window-smoke`)", path.display()),
        ),
        None => finding(
            Level::Warn,
            program,
            format!("missing; install the package {package} for {purpose} (`cargo xtask window-smoke`)"),
        ),
    }
}

fn oracles_finding(repo: &Repo) -> Result<Finding> {
    Ok(oracles_of(&oracles::suites(repo)?))
}

fn oracles_of(suites: &[oracles::Suite]) -> Finding {
    let problems = oracles::problems(suites);
    if !suites.iter().any(|suite| suite.root == oracles::IMPORTED) {
        finding(
            Level::Fail,
            "oracles",
            "tests/data/oracles/ is empty; the oracles were never imported",
        )
    } else if problems.is_empty() {
        finding(
            Level::Ok,
            "oracles",
            format!(
                "{} suites with provenance in tests/data/oracles/ and tests/vectors/",
                suites.len()
            ),
        )
    } else {
        finding(Level::Fail, "oracles", problems.join("; "))
    }
}

/// The target directory can be on another disk than the checkout and may not exist yet.
fn disk(repo: &Repo, host: Host) -> Finding {
    let target = repo.target_dir();
    let probe = target
        .ancestors()
        .find(|dir| dir.exists())
        .unwrap_or(repo.root.as_path());
    disk_finding(free_gib(probe), host)
}

fn disk_finding(free: Option<u64>, host: Host) -> Finding {
    let min = host.min_free_gib();
    match free {
        Some(free) if free >= min => finding(Level::Ok, "disk", format!("{free} GiB free")),
        Some(free) => finding(
            Level::Fail,
            "disk",
            format!("only {free} GiB free (need {min} GiB)"),
        ),
        None => finding(Level::Warn, "disk", "cannot read the free space (`df`)"),
    }
}

/// `df -P` gives portable output without an unsafe `statvfs` call.
fn free_gib(path: &Path) -> Option<u64> {
    let out = cmd::stdout(Command::new("df").args(["-Pk"]).arg(path)).ok()?;
    let kib: u64 = out.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kib / (1024 * 1024))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn a_failed_zig_checksum_is_not_an_unrecorded_digest() {
        let failed = zig_digest_finding(Err("sha256sum: not found".to_owned()));
        assert!(failed.detail.contains("cannot be computed"), "{}", failed.detail);
        let unknown = zig_digest_finding(Ok("00".to_owned()));
        assert!(
            unknown.detail.contains("unrecorded sha256 00"),
            "{}",
            unknown.detail
        );
    }

    #[test]
    fn without_a_usable_zig_the_build_downloads_the_pinned_one() {
        let dir = TestDir::new("doctor-zig");
        let url = "https://ziglang.org/download/0.16.0/zig-x86_64-linux-0.16.0.tar.xz";
        let release = || {
            Ok(Release {
                archive: "zig-x86_64-linux-0.16.0.tar.xz".to_owned(),
                sha256: "70e4".to_owned(),
                url: url.to_owned(),
            })
        };
        let skipped = "/home/me/bin/zig is Zig 0.16.0 but uses the library in /usr/lib/zig";
        let note = downloaded_zig(skipped, release(), dir.path(), &[]);
        assert_eq!(note.level, Level::Note);
        assert!(
            note.detail.starts_with(skipped) && note.detail.contains(url),
            "{}",
            note.detail
        );
        let without_xz = downloaded_zig(skipped, release(), dir.path(), &["xz"]);
        assert_eq!(without_xz.level, Level::Fail);
        assert!(without_xz.detail.contains("install xz,"), "{}", without_xz.detail);
        let exe = release().unwrap().exe(dir.path());
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"").unwrap();
        let broken = downloaded_zig(skipped, release(), dir.path(), &[]);
        assert_eq!(broken.level, Level::Fail);
        assert!(broken.detail.contains(&exe.display().to_string()));
        let unpinned = downloaded_zig("no zig on PATH", Err("no archive".to_owned()), dir.path(), &[]);
        assert_eq!(unpinned.level, Level::Fail);
    }
}
