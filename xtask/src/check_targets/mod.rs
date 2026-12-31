// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Type-check macOS and Windows builds from Linux using a private sysroot and Zig.
//! Port of `tests/data/oracles/targets/scripts/xcheck.sh`. MSVC linking needs a native runner.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::args::Args;
use crate::cargo::{Build, FAST_PACKAGES};
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::{cache, cmd, lock};

mod vt;

const DIST: &str = "https://static.rust-lang.org/dist";

const PROBE: &str = "tests/data/oracles/targets/xcheck/Cargo.toml";

/// Include platform-specific code that needs no Zig build. MSVC libghostty needs the Windows SDK.
const CROSS_FEATURES: &[&str] = &[
    "--no-default-features",
    "--features",
    "ned-lua/lua54,ned-search/pcre2,ned/offscreen,ned-cli/rmcp,ned/test-hooks",
];

/// Other runs wait on the cache lock during downloads.
const DOWNLOAD_LIMITS: &[&str] = &[
    "--connect-timeout",
    "20",
    "--speed-limit",
    "1024",
    "--speed-time",
    "60",
    "--max-time",
    "1800",
];

/// A cold probe build compiles hundreds of packages.
const CHECK_LIMIT: Duration = Duration::from_secs(45 * 60);

const ERROR_LINES: usize = 30;

#[derive(Debug)]
struct CrossTarget {
    triple: &'static str,
    zig: &'static str,
    env: &'static [(&'static str, &'static str)],
    vt: Option<vt::Vt>,
}

const TARGETS: &[CrossTarget] = &[
    CrossTarget {
        triple: "aarch64-apple-darwin",
        zig: "aarch64-macos.13.0",
        env: &[("MACOSX_DEPLOYMENT_TARGET", "13.0")],
        vt: Some(vt::Vt {
            objects: vt::Objects::MachO {
                cpu: "ARM64",
                minos: "13.0",
            },
            link: false,
        }),
    },
    CrossTarget {
        triple: "x86_64-apple-darwin",
        zig: "x86_64-macos.13.0",
        env: &[("MACOSX_DEPLOYMENT_TARGET", "13.0")],
        vt: Some(vt::Vt {
            objects: vt::Objects::MachO {
                cpu: "X86_64",
                minos: "13.0",
            },
            link: false,
        }),
    },
    // The MSVC proxy: MinGW headers stand in for the Windows SDK.
    CrossTarget {
        triple: "x86_64-pc-windows-msvc",
        zig: "x86_64-windows-gnu",
        env: &[],
        vt: None,
    },
    CrossTarget {
        triple: "aarch64-pc-windows-msvc",
        zig: "aarch64-windows-gnu",
        env: &[],
        vt: None,
    },
    CrossTarget {
        triple: "x86_64-pc-windows-gnu",
        zig: "x86_64-windows-gnu",
        env: &[],
        vt: Some(vt::Vt {
            objects: vt::Objects::Coff {
                format: "coff-x86-64",
            },
            link: true,
        }),
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selection {
    Workspace,
    Probe,
}

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let selection = if args.flag("probe") {
        Selection::Probe
    } else {
        Selection::Workspace
    };
    let readers = if args.flag("vt") {
        if selection == Selection::Probe {
            return Err(report::usage(
                "check-targets: `--probe` and `--vt` exclude each other",
            ));
        }
        Some(vt::Readers::locate()?)
    } else {
        None
    };
    let names = args.positionals()?;
    let targets = if readers.is_some() {
        vt::select(&names)?
    } else {
        select(&names)?
    };
    let zig = cmd::which("zig").context(
        "zig is missing: check-targets compiles the C dependencies with `zig cc`; install Zig 0.16.0",
    )?;
    let rustc = Rustc::detect(repo)?;
    let cache = CrossCache::new(cache::root().join("cross"), &rustc);
    println!(
        "check-targets: rustc {} ({}), zig {}, sysroot {}",
        rustc.release,
        rustc.short_commit(),
        zig.display(),
        cache.sysroot().display()
    );
    // Serialize runs that clear the same log directories. Always take this lock before the
    // cache lock to avoid deadlock.
    let _logs = lock::acquire(
        &repo.target_dir().join("check-targets").join("lock"),
        "check-targets: waiting for another run that uses this target directory",
    )?;
    let readiness = {
        let _cache = lock::acquire(
            &cache.root.join("lock"),
            "check-targets: waiting for another run to prepare the sysroot",
        )?;
        cache.prepare(&rustc, &targets, download)?
    };
    let mut outcomes = Vec::new();
    for (target, ready) in targets.iter().zip(readiness) {
        let outcome = match ready {
            Readiness::Skipped(why) => Outcome::Skipped(why),
            Readiness::Ready => match &readers {
                Some(readers) => vt::check(repo, &cache, target, readers)?,
                None => check(repo, &cache, target, selection)?,
            },
        };
        outcomes.push((target.triple, outcome));
    }
    Ok(summarize(&outcomes))
}

fn select(names: &[String]) -> Result<Vec<&'static CrossTarget>> {
    if names.is_empty() {
        return Ok(TARGETS.iter().collect());
    }
    names
        .iter()
        .map(|name| {
            TARGETS.iter().find(|t| t.triple == name).ok_or_else(|| {
                let known: Vec<&str> = TARGETS.iter().map(|t| t.triple).collect();
                report::usage(format!(
                    "unknown target `{name}`; check-targets knows {}",
                    known.join(", ")
                ))
            })
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct Rustc {
    release: String,
    commit: String,
    host: String,
    sysroot: PathBuf,
}

impl Rustc {
    /// Run in the repository so its toolchain file applies.
    fn detect(repo: &Repo) -> Result<Rustc> {
        let program = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let verbose = cmd::stdout(Command::new(&program).arg("-vV").current_dir(&repo.root))?;
        let sysroot = cmd::stdout(
            Command::new(&program)
                .args(["--print", "sysroot"])
                .current_dir(&repo.root),
        )?;
        Rustc::parse(&verbose, Path::new(sysroot.trim()))
    }

    fn parse(verbose: &str, sysroot: &Path) -> Result<Rustc> {
        let field = |name: &str| {
            verbose
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(|value| value.trim().to_owned())
                .with_context(|| format!("`rustc -vV` printed no `{name}` line"))
        };
        let rustc = Rustc {
            release: field("release:")?,
            commit: field("commit-hash:")?,
            host: field("host:")?,
            sysroot: sysroot.to_path_buf(),
        };
        let stable = rustc.release.split('.').count() == 3
            && rustc
                .release
                .split('.')
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        ensure!(
            stable && rustc.commit.len() >= 9 && rustc.commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "check-targets downloads the standard libraries of stable releases; rustc {} ({}) is not one",
            rustc.release,
            rustc.commit
        );
        Ok(rustc)
    }

    /// The channel manifest uses the first nine hex digits of rustc's commit hash.
    fn short_commit(&self) -> &str {
        &self.commit[..9]
    }
}

#[derive(Debug, Deserialize)]
struct Channel {
    pkg: ChannelPackages,
}

#[derive(Debug, Deserialize)]
struct ChannelPackages {
    #[serde(rename = "rust-std")]
    rust_std: ChannelPackage,
}

#[derive(Debug, Deserialize)]
struct ChannelPackage {
    version: String,
    target: BTreeMap<String, ChannelTarget>,
}

#[derive(Debug, Deserialize)]
struct ChannelTarget {
    available: bool,
    xz_url: Option<String>,
    xz_hash: Option<String>,
}

impl Channel {
    /// A standard library from a different compiler build would fail to load (E0514).
    fn parse(text: &str, rustc: &Rustc) -> Result<Channel> {
        let channel: Channel = toml::from_str(text).context("malformed channel manifest")?;
        let version = &channel.pkg.rust_std.version;
        ensure!(
            version.starts_with(&format!("{} ({} ", rustc.release, rustc.short_commit())),
            "the channel manifest of {} describes rust-std {version}, not the running rustc ({})",
            rustc.release,
            rustc.short_commit()
        );
        Ok(channel)
    }

    /// The download URL and sha256 of the standard library of `triple`.
    fn rust_std(&self, triple: &str) -> Result<(&str, &str)> {
        let entry = self
            .pkg
            .rust_std
            .target
            .get(triple)
            .filter(|t| t.available)
            .with_context(|| format!("the channel manifest has no standard library for {triple}"))?;
        match (&entry.xz_url, &entry.xz_hash) {
            (Some(url), Some(hash)) => Ok((url, hash)),
            _ => bail!("the channel manifest has no xz archive of the standard library for {triple}"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Readiness {
    Ready,
    Skipped(String),
}

#[derive(Debug)]
struct CrossCache {
    root: PathBuf,
    dir: PathBuf,
    release: String,
}

impl CrossCache {
    fn new(root: PathBuf, rustc: &Rustc) -> CrossCache {
        let dir = root.join(format!("rust-{}-{}", rustc.release, rustc.short_commit()));
        CrossCache {
            root,
            dir,
            release: rustc.release.clone(),
        }
    }

    fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }

    fn sysroot(&self) -> PathBuf {
        self.dir.join("sysroot")
    }

    fn rustlib(&self, triple: &str) -> PathBuf {
        self.sysroot().join("lib").join("rustlib").join(triple)
    }

    fn marker(&self, triple: &str) -> PathBuf {
        self.dir.join(format!("{triple}.sha256"))
    }

    /// Return one result per target in input order.
    fn prepare(
        &self,
        rustc: &Rustc,
        targets: &[&CrossTarget],
        fetch: impl Fn(&str, &Path) -> Result<()>,
    ) -> Result<Vec<Readiness>> {
        fs::create_dir_all(self.sysroot().join("lib").join("rustlib"))
            .with_context(|| format!("cannot create {}", self.sysroot().display()))?;
        self.link_host(rustc)?;
        write_wrappers(&self.bin(), targets)?;
        let manifest = self.dir.join(format!("channel-rust-{}.toml", self.release));
        if !manifest.is_file() {
            let url = format!("{DIST}/channel-rust-{}.toml", self.release);
            if let Err(err) = fetch(&url, &manifest) {
                let why = format!("cannot download the channel manifest: {err:#}");
                return Ok(targets.iter().map(|_| Readiness::Skipped(why.clone())).collect());
            }
        }
        let text =
            fs::read_to_string(&manifest).with_context(|| format!("cannot read {}", manifest.display()))?;
        let channel = Channel::parse(&text, rustc)
            .with_context(|| format!("in {} (remove it to download it again)", manifest.display()))?;
        targets
            .iter()
            .map(|target| {
                if target.triple == rustc.host {
                    return Ok(Readiness::Ready);
                }
                let (url, hash) = channel.rust_std(target.triple)?;
                if fs::read_to_string(self.marker(target.triple)).is_ok_and(|done| done == hash) {
                    return Ok(Readiness::Ready);
                }
                self.install(target.triple, url, hash, &fetch)
            })
            .collect()
    }

    /// Target crates load host proc macros whose metadata refers to the host standard library.
    fn link_host(&self, rustc: &Rustc) -> Result<()> {
        let link = self.rustlib(&rustc.host);
        let original = rustc.sysroot.join("lib").join("rustlib").join(&rustc.host);
        if fs::read_link(&link).is_ok_and(|to| to == original) {
            return Ok(());
        }
        remove_path(&link)?;
        symlink(&original, &link)
    }

    fn install(
        &self,
        triple: &str,
        url: &str,
        hash: &str,
        fetch: &impl Fn(&str, &Path) -> Result<()>,
    ) -> Result<Readiness> {
        let work = self.dir.join("tmp").join(triple);
        fresh_dir(&work)?;
        let archive = work.join(format!("rust-std-{}-{triple}.tar.xz", self.release));
        println!("check-targets: downloading {url}");
        if let Err(err) = fetch(url, &archive) {
            return Ok(Readiness::Skipped(format!(
                "cannot download the standard library: {err:#}"
            )));
        }
        self.unpack(triple, &archive, hash)?;
        fs::remove_dir_all(&work).with_context(|| format!("cannot remove {}", work.display()))?;
        Ok(Readiness::Ready)
    }

    /// Write the hash last. A matching hash marks the installation complete.
    fn unpack(&self, triple: &str, archive: &Path, hash: &str) -> Result<()> {
        let actual = sha256(archive)?;
        ensure!(
            actual == hash,
            "the standard library of {triple} has sha256 {actual}, but the channel manifest says {hash}"
        );
        let unpacked = archive.with_file_name("unpacked");
        fresh_dir(&unpacked)?;
        cmd::run(
            Command::new("tar")
                .arg("-xJf")
                .arg(archive)
                .arg("-C")
                .arg(&unpacked),
        )?;
        let component = format!("rust-std-{triple}");
        let library = unpacked
            .join(format!("rust-std-{}-{triple}", self.release))
            .join(&component)
            .join("lib")
            .join("rustlib")
            .join(triple);
        ensure!(
            library.is_dir(),
            "{} has an unexpected layout: no {component}/lib/rustlib/{triple}",
            archive.display()
        );
        let rustlib = self.sysroot().join("lib").join("rustlib");
        fs::create_dir_all(&rustlib).with_context(|| format!("cannot create {}", rustlib.display()))?;
        let installed = self.rustlib(triple);
        remove_path(&installed)?;
        fs::rename(&library, &installed)
            .with_context(|| format!("cannot move the standard library to {}", installed.display()))?;
        fs::write(self.marker(triple), hash)
            .with_context(|| format!("cannot write {}", self.marker(triple).display()))
    }
}

/// Publish only complete files so an interrupted download cannot pass for a cached one.
fn download(url: &str, to: &Path) -> Result<()> {
    let partial = to.with_extension("part");
    let out = cmd::output(
        Command::new("curl")
            .args(["--fail", "--silent", "--show-error", "--location"])
            .args(["--proto", "=https", "--retry", "2"])
            .args(DOWNLOAD_LIMITS)
            .arg("--output")
            .arg(&partial)
            .arg(url),
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    fs::rename(&partial, to).with_context(|| format!("cannot move the download to {}", to.display()))
}

fn sha256(path: &Path) -> Result<String> {
    let out = cmd::stdout(Command::new("sha256sum").arg(path))
        .or_else(|_| cmd::stdout(Command::new("shasum").args(["-a", "256"]).arg(path)))?;
    out.split_whitespace()
        .next()
        .map(str::to_owned)
        .with_context(|| format!("no sha256 for {}", path.display()))
}

fn remove_path(path: &Path) -> Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    };
    removed.with_context(|| format!("cannot remove {}", path.display()))
}

fn fresh_dir(dir: &Path) -> Result<()> {
    remove_path(dir)?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))
}

#[cfg(unix)]
fn symlink(original: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(original, link)
        .with_context(|| format!("cannot link {} to {}", link.display(), original.display()))
}

#[cfg(not(unix))]
fn symlink(_: &Path, _: &Path) -> Result<()> {
    bail!("check-targets runs on Linux and macOS hosts")
}

fn write_wrappers(bin: &Path, targets: &[&CrossTarget]) -> Result<()> {
    fs::create_dir_all(bin).with_context(|| format!("cannot create {}", bin.display()))?;
    for target in targets {
        for (prefix, mode) in [("zcc", "cc"), ("zcxx", "c++")] {
            let path = bin.join(format!("{prefix}-{}", target.zig));
            write_script(&path, &compiler_wrapper(mode, target.zig))?;
        }
        if target.vt.as_ref().is_some_and(|vt| vt.link) {
            let path = bin.join(format!("zld-{}", target.zig));
            write_script(&path, &linker_wrapper(target.zig))?;
        }
    }
    write_script(&bin.join("llvm-ar"), ARCHIVER)
}

/// The name `llvm-ar` makes cc-rs use ar syntax even for MSVC.
const ARCHIVER: &str = "#!/bin/sh\n\
                        # Written by `cargo xtask check-targets`: zig's llvm-ar, for cc-rs.\n\
                        exec zig ar \"$@\"\n";

/// Drop cc-rs target flags because Zig takes its target from `-target`.
fn compiler_wrapper(mode: &str, zig_target: &str) -> String {
    format!(
        r#"#!/bin/sh
# Written by `cargo xtask check-targets`: zig {mode} for {zig_target}, as a cc-rs compiler.
n=$#
while [ "$n" -gt 0 ]; do
  arg=$1
  shift
  n=$((n - 1))
  case $arg in
    --target=*|-mmacosx-version-min=*|-mmacos-version-min=*) ;;
    -target|-arch)
      if [ "$n" -gt 0 ]; then
        shift
        n=$((n - 1))
      fi ;;
    *) set -- "$@" "$arg" ;;
  esac
done
exec zig {mode} -target {zig_target} "$@"
"#
    )
}

/// Zig links MinGW with the UCRT and LLVM's libunwind. Replace the GCC runtime flags
/// rustc supplies for windows-gnu.
fn linker_wrapper(zig_target: &str) -> String {
    format!(
        r#"#!/bin/sh
# Written by `cargo xtask check-targets`: zig cc for {zig_target}, as rustc's linker.
n=$#
while [ "$n" -gt 0 ]; do
  arg=$1
  shift
  n=$((n - 1))
  case $arg in
    -lgcc_eh) set -- "$@" -lunwind ;;
    -lgcc|-lmsvcrt|-l:libpthread.a|-fno-use-linker-plugin|-Wl,--disable-auto-image-base) ;;
    *) set -- "$@" "$arg" ;;
  esac
done
exec zig cc -target {zig_target} "$@"
"#
    )
}

/// Rename into place because another run may still be executing the previous script.
/// The lock covers preparation only.
fn write_script(path: &Path, text: &str) -> Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".new");
    let fresh = path.with_file_name(name);
    fs::write(&fresh, text).with_context(|| format!("cannot write {}", fresh.display()))?;
    make_executable(&fresh)?;
    fs::rename(&fresh, path).with_context(|| format!("cannot replace {}", path.display()))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("cannot make {} executable", path.display()))
}

#[cfg(not(unix))]
fn make_executable(_: &Path) -> Result<()> {
    Ok(())
}

#[derive(Debug)]
enum Outcome {
    Pass(f64),
    Fail { errors: Vec<String>, log: PathBuf },
    Skipped(String),
}

fn check(repo: &Repo, cache: &CrossCache, target: &CrossTarget, selection: Selection) -> Result<Outcome> {
    let log = repo.target_dir().join("check-targets").join(target.triple);
    fresh_dir(&log)?;
    let mut build = Build::new(
        repo,
        [
            "check",
            "--keep-going",
            "--message-format=short",
            "--target",
            target.triple,
        ],
    )?;
    let cmd = build.command();
    match selection {
        Selection::Workspace => {
            cmd.args(FAST_PACKAGES)
                .args(["--exclude", "xtask"])
                .args(CROSS_FEATURES)
                .env("NED_CHECK_ZIG", "zig");
        }
        Selection::Probe => {
            // The probe has its own workspace. Keep build output outside it and its lockfile unchanged.
            cmd.arg("--manifest-path")
                .arg(repo.path(PROBE))
                .args(["--locked", "--no-default-features", "--features", "lua54"])
                .arg("--target-dir")
                .arg(repo.target_dir());
        }
    }
    cross_compile(cmd, cache, target, selection);
    println!("\n== check-targets: {}\n$ {}", target.triple, cmd::describe(cmd));
    let run = cmd::run_bounded(cmd, CHECK_LIMIT, &log)?;
    match run.status {
        Some(status) if status.success() => Ok(Outcome::Pass(run.elapsed.as_secs_f64())),
        Some(_) => Ok(Outcome::Fail {
            errors: error_lines(&run.log),
            log,
        }),
        None => Ok(Outcome::Fail {
            errors: vec![format!(
                "did not finish within {} minutes",
                CHECK_LIMIT.as_secs() / 60
            )],
            log,
        }),
    }
}

/// Callers must pass `--target` so the private sysroot flags stay off host build scripts and proc macros.
/// Cargo caps lints for registry dependencies, so `-Dwarnings` applies to workspace crates.
fn cross_compile(cmd: &mut Command, cache: &CrossCache, target: &CrossTarget, selection: Selection) {
    let variable = target.triple.replace('-', "_");
    let bin = cache.bin();
    // CARGO_ENCODED_RUSTFLAGS takes precedence and preserves spaces in the sysroot path.
    // Cargo separates encoded flags with byte 0x1f.
    let mut flags = format!("--sysroot={}", cache.sysroot().display());
    if selection == Selection::Workspace {
        flags.push_str("\x1f-Dwarnings");
    }
    cmd.env("CARGO_ENCODED_RUSTFLAGS", flags)
        .env_remove("RUSTFLAGS")
        .env(format!("CC_{variable}"), bin.join(format!("zcc-{}", target.zig)))
        .env(
            format!("CXX_{variable}"),
            bin.join(format!("zcxx-{}", target.zig)),
        )
        .env(format!("AR_{variable}"), bin.join("llvm-ar"));
    for (name, value) in target.env {
        cmd.env(name, value);
    }
}

fn error_lines(log: &str) -> Vec<String> {
    log.lines()
        .filter(|line| line.starts_with("error") || line.contains(": error"))
        .map(str::to_owned)
        .collect()
}

fn summarize(outcomes: &[(&str, Outcome)]) -> Status {
    println!("\n== check-targets summary");
    let mut status = Status::Pass;
    for (triple, outcome) in outcomes {
        match outcome {
            Outcome::Pass(seconds) => println!("{triple:<26} ok        {seconds:>7.1} s"),
            Outcome::Fail { errors, log } => {
                println!("{triple:<26} FAIL      log: {}", log.display());
                for line in errors.iter().take(ERROR_LINES) {
                    println!("  {line}");
                }
                if errors.len() > ERROR_LINES {
                    println!("  … {} more error lines", errors.len() - ERROR_LINES);
                }
                status = Status::Fail;
            }
            Outcome::Skipped(why) => {
                println!("{triple:<26} skipped   {why}");
                status = status.and(Status::Inconclusive);
            }
        }
    }
    status
}

#[cfg(test)]
mod tests;
