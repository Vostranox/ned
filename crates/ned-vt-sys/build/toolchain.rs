// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `build.rs` and `cargo xtask doctor` share Zig selection. The tests run with xtask.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn shared_cache() -> Option<PathBuf> {
    shared_cache_from(|name| env::var_os(name), env::home_dir())
}

/// Windows may have no `HOME`, so fall back to the account's home directory.
fn shared_cache_from(var: impl Fn(&str) -> Option<OsString>, account: Option<PathBuf>) -> Option<PathBuf> {
    let nonempty = |dir: &PathBuf| !dir.as_os_str().is_empty();
    let named = |name| var(name).map(PathBuf::from).filter(nonempty);
    let cache = named("XDG_CACHE_HOME").or_else(|| {
        let home = named("HOME").or_else(|| account.filter(nonempty))?;
        Some(home.join(".cache"))
    })?;
    Some(cache.join("ned"))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Choice {
    Installed {
        /// What the build runs: the binary, or a wrapper of it.
        zig: PathBuf,
        /// The binary `zig` runs, canonical.
        binary: PathBuf,
    },
    Download {
        skipped: String,
    },
}

/// An explicit `ZIG` must work. Only an implicit choice may fall back to a download.
pub fn choose(version: &str) -> Result<Choice, String> {
    let named = env::var_os("ZIG")
        .filter(|zig| !zig.is_empty())
        .map(PathBuf::from);
    let name = named.as_deref().unwrap_or(Path::new("zig"));
    let result = if named.is_some() && name.is_file() {
        let zig = std::path::absolute(name).map_err(|e| e.to_string())?;
        probe(&zig, version).map(|binary| Choice::Installed { zig, binary })
    } else {
        let paths = env::var_os("PATH").unwrap_or_default();
        find_zig(name, env::split_paths(&paths), version)
    };
    match result {
        Ok(choice) => Ok(choice),
        Err(why) if named.is_none() => Ok(Choice::Download { skipped: why }),
        Err(why) => Err(format!(
            "ZIG={} {why}: point ZIG at a Zig {version} binary inside its release directory, or unset it and the build downloads one",
            name.display()
        )),
    }
}

fn executable_name(name: &Path, suffix: &str) -> PathBuf {
    let mut file = name.as_os_str().to_owned();
    if !file
        .as_encoded_bytes()
        .to_ascii_lowercase()
        .ends_with(suffix.as_bytes())
    {
        file.push(suffix);
    }
    file.into()
}

fn find_zig(name: &Path, paths: impl Iterator<Item = PathBuf>, version: &str) -> Result<Choice, String> {
    let file = executable_name(name, env::consts::EXE_SUFFIX);
    for dir in paths {
        let zig = std::path::absolute(dir.join(&file)).map_err(|e| e.to_string())?;
        if !zig.is_file() {
            continue;
        }
        // Only execution distinguishes an inaccessible file from an executable
        // with the wrong version. The latter ends the PATH search.
        let output = match Command::new(&zig).arg("version").output() {
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => continue,
            result => result.map_err(|e| format!("{} cannot run: {e}", zig.display()))?,
        };
        let binary = validate(&zig, version, output).map_err(|why| format!("{} {why}", zig.display()))?;
        return Ok(Choice::Installed { zig, binary });
    }
    Err(format!("no {} on PATH", name.display()))
}

/// Use `zig env` to find the actual binary behind a wrapper or version manager.
pub fn probe(zig: &Path, version: &str) -> Result<PathBuf, String> {
    let output = Command::new(zig)
        .arg("version")
        .output()
        .map_err(|e| format!("cannot run `zig version`: {e}"))?;
    validate(zig, version, output)
}

fn validate(zig: &Path, version: &str, output: std::process::Output) -> Result<PathBuf, String> {
    let found = zig_says(output, "version")?;
    let found = found.trim();
    if found != version {
        return Err(format!("is Zig {found:?}, not {version}"));
    }
    let report = zig_says(
        Command::new(zig)
            .arg("env")
            .output()
            .map_err(|e| format!("cannot run `zig env`: {e}"))?,
        "env",
    )?;
    let field = |name| {
        env_field(&report, name)
            .map(PathBuf::from)
            .ok_or_else(|| format!("names no {name} in `zig env`"))
    };
    let binary = field("zig_exe")?;
    let lib_dir = field("lib_dir")?;
    let foreign = || {
        format!(
            "is Zig {version} but uses the library in {}, not the one installed with it (a binary moved \
             out of its release directory finds another Zig's library)",
            lib_dir.display()
        )
    };
    let binary = fs::canonicalize(&binary)
        .map_err(|err| format!("runs {}, which `zig env` names: {err}", binary.display()))?;
    let lib = fs::canonicalize(&lib_dir).map_err(|_| foreign())?;
    if lib_dir_is_own(&binary, &lib) {
        Ok(binary)
    } else {
        Err(foreign())
    }
}

fn zig_says(output: std::process::Output, command: &str) -> Result<String, String> {
    if !output.status.success() {
        return Err(format!("fails `zig {command}`: {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `zig env` prints ZON fields such as `.lib_dir = "/usr/lib/zig",`.
pub fn env_field(report: &str, name: &str) -> Option<String> {
    report.lines().find_map(|line| {
        let value = line
            .trim()
            .strip_prefix('.')?
            .strip_prefix(name)?
            .trim_start()
            .strip_prefix('=')?;
        let quoted = value.trim().trim_end_matches(',');
        unescape(quoted.strip_prefix('"')?.strip_suffix('"')?)
    })
}

/// Zig escapes non-ASCII bytes individually, so decode UTF-8 only after unescaping.
fn unescape(literal: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(literal.len());
    let mut rest = literal.as_bytes();
    while let [byte, tail @ ..] = rest {
        rest = tail;
        if *byte != b'\\' {
            bytes.push(*byte);
            continue;
        }
        let [code, tail @ ..] = rest else {
            return None;
        };
        rest = tail;
        bytes.push(match code {
            b'x' => {
                let (hex, tail) = rest.split_at_checked(2)?;
                rest = tail;
                u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?
            }
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            other => *other,
        });
    }
    String::from_utf8(bytes).ok()
}

/// Zig searches up the directory tree and may find another release's library.
/// Accept only the archive and package layouts relative to the canonical binary.
pub fn lib_dir_is_own(exe: &Path, lib_dir: &Path) -> bool {
    let Some(dir) = exe.parent() else {
        return false;
    };
    [Some(dir), dir.parent()]
        .into_iter()
        .flatten()
        .any(|prefix| lib_dir == prefix.join("lib") || lib_dir == prefix.join("lib").join("zig"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub archive: String,
    pub sha256: String,
    pub url: String,
}

impl Release {
    /// Use the build host's Rust `arch` and `os` names even when cross-compiling.
    pub fn pinned(provenance: &str, arch: &str, os: &str, version: &str) -> Result<Self, String> {
        // Zig 0.16.0 crashes on Windows ARM64 (https://github.com/llvm/llvm-project/issues/199581).
        // Windows 11 can run the x64 compiler. Cargo's TARGET still selects the library architecture.
        let arch = match (arch, os, version) {
            ("aarch64", "windows", "0.16.0") => "x86_64",
            _ => arch,
        };
        let extension = if os == "windows" { "zip" } else { "tar.xz" };
        let archive = format!("zig-{arch}-{os}-{version}.{extension}");
        let sha256 = provenance_value(provenance, "zig.tarball_sha256", &format!("\"{archive}\""))
            .ok_or_else(|| format!("PROVENANCE.toml pins no {archive}"))?;
        let index =
            provenance_value(provenance, "zig", "index").ok_or("PROVENANCE.toml names no Zig index")?;
        let (downloads, _) = index.rsplit_once('/').ok_or("the Zig index is not a URL")?;
        Ok(Self {
            url: format!("{downloads}/{version}/{archive}"),
            sha256: sha256.to_owned(),
            archive,
        })
    }

    pub fn dir_name(&self) -> &str {
        let archive = self.archive.as_str();
        archive
            .strip_suffix(".tar.xz")
            .or_else(|| archive.strip_suffix(".zip"))
            .unwrap_or(archive)
    }

    pub fn exe(&self, root: &Path) -> PathBuf {
        let exe = if self.archive.ends_with(".zip") {
            "zig.exe"
        } else {
            "zig"
        };
        root.join(self.dir_name()).join(exe)
    }
}

/// Assumes one-line values in `PROVENANCE.toml`.
fn provenance_value<'a>(provenance: &'a str, table: &str, key: &str) -> Option<&'a str> {
    let header = format!("[{table}]");
    provenance
        .lines()
        .skip_while(|line| line.trim() != header)
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .find_map(|line| {
            let (name, value) = line.split_once(" = ")?;
            if name.trim() != key {
                return None;
            }
            value.trim().strip_prefix('"')?.strip_suffix('"')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zig_env_names_its_library_in_zon() {
        let report = ".{\n    .zig_exe = \"/usr/bin/zig\",\n    .lib_dir = \"/usr/lib/zig\",\n    .version = \"0.16.0\",\n    .env = .{\n        .ZIG_LIB_DIR = null,\n    },\n}\n";
        assert_eq!(env_field(report, "lib_dir").as_deref(), Some("/usr/lib/zig"));
        assert_eq!(env_field(report, "zig_exe").as_deref(), Some("/usr/bin/zig"));
        assert_eq!(
            env_field(report, "lib"),
            None,
            "a prefix of a field is not the field"
        );
        let escaped =
            "    .lib_dir = \"C:\\\\zig\\\\lib\",\n    .std_dir = \"/home/jos\\xc3\\xa9/zig/lib/std\",\n";
        assert_eq!(env_field(escaped, "lib_dir").as_deref(), Some("C:\\zig\\lib"));
        let utf8 = "    .lib_dir = \"/home/jos\\xc3\\xa9/zig/lib\",\n";
        assert_eq!(env_field(utf8, "lib_dir").as_deref(), Some("/home/josé/zig/lib"));
        assert_eq!(env_field("{\"zig_exe\": \"/usr/bin/zig\"}", "zig_exe"), None);
    }

    #[test]
    fn the_vendored_provenance_pins_the_release_of_every_host() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../vendor/libghostty-vt/PROVENANCE.toml");
        let provenance = fs::read_to_string(path).unwrap();
        let release = Release::pinned(&provenance, "x86_64", "linux", "0.16.0").unwrap();
        assert_eq!(
            release.sha256,
            "70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00"
        );
        for (arch, os) in [
            ("aarch64", "linux"),
            ("aarch64", "macos"),
            ("x86_64", "macos"),
            ("aarch64", "windows"),
            ("x86_64", "windows"),
        ] {
            assert!(
                Release::pinned(&provenance, arch, os, "0.16.0").is_ok(),
                "{arch}-{os}"
            );
        }
    }
}
