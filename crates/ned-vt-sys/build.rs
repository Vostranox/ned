// SPDX-License-Identifier: Apache-2.0
// Copyright (c) the herdr contributors (https://github.com/herdrdev/herdr), commit dec3156a6f795450d1b1b634f0a0d5cefd056ee3.
// Modifications Copyright (C) 2026-2027 Vostranox: offline builds from the vendored Zig packages, a prebuild cache keyed by the vendored tree and the zig binary, Zig 0.16.0 enforced and downloaded when no usable zig is installed, the windows-gnu archive linked under the GNU name.

//! Builds and statically links the vendored libghostty-vt. Cold builds are slow,
//! so all worktrees share a cache of archives.

use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(not(test))]
#[path = "build/toolchain.rs"]
mod toolchain;
#[cfg(test)]
use super::toolchain;

use toolchain::{Choice, Release};

const ZIG_VERSION: &str = "0.16.0";

/// The parser is hot even in debug builds.
const OPTIMIZE: &str = "ReleaseFast";

/// Bump when the Zig invocation changes to invalidate cached builds.
const RECIPE: &str = "ned-vt-sys 2";

/// `--system` enables these integrations by default. Disable them to use only vendored sources.
const BUNDLED: &[&str] = &[
    "freetype",
    "harfbuzz",
    "fontconfig",
    "libpng",
    "zlib",
    "oniguruma",
    "glslang",
    "spirv-cross",
    "simdutf",
    "gtk4-layer-shell",
    "highway",
];

/// Cargo's rebuild checks and the shared cache key must cover the same vendored sources.
const SOURCES: &[&str] = &[
    "build.zig",
    "build.zig.zon",
    "VERSION",
    "include",
    "pkg",
    "src",
    "zig-pkgs",
];

type BuildResult<T> = Result<T, Box<dyn Error>>;

fn main() -> BuildResult<()> {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let vendor = manifest.join("../../vendor/libghostty-vt");
    let target = env::var("TARGET")?;
    announce_inputs(&vendor);

    let provenance_path = vendor.join("PROVENANCE.toml");
    let provenance = fs::read_to_string(&provenance_path)
        .map_err(|e| format!("cannot read {}: {e}", provenance_path.display()))?;
    let zig = Zig::locate(&provenance)?;
    let key = cache_key(&vendor, &provenance, &zig, &target)?;
    let (name, archive) = library_name(&target);
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let build = |prefix: &Path| zig.build(&vendor, &target, prefix, &out_dir);

    // A private copy survives cache eviction. Apple's linker would prefer a sibling dylib.
    let lib_dir = out_dir.join("lib");
    let output = lib_dir.join(linked_archive(&target, name));
    fs::create_dir_all(&lib_dir).map_err(|e| format!("cannot create {}: {e}", lib_dir.display()))?;

    match Cache::open(&key, archive) {
        Some(cache) => cache.get_or_build(&output, build)?,
        None => {
            let prefix = out_dir.join("zig-out");
            build(&prefix)?;
            copy_archive(&prefix.join("lib").join(archive), &output)?;
        }
    }

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static={name}");
    Ok(())
}

fn announce_inputs(vendor: &Path) {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build/toolchain.rs");
    for source in SOURCES.iter().chain(&["PROVENANCE.toml"]) {
        println!("cargo:rerun-if-changed={}", vendor.join(source).display());
    }
    // Tracking cache paths would force a rebuild for each test run with private XDG directories.
    println!("cargo:rerun-if-env-changed=ZIG");
}

/// On Windows, Ghostty names the static archive separately from the DLL import library.
fn library_name(target: &str) -> (&'static str, &'static str) {
    if target.contains("windows") {
        ("ghostty-vt-static", "ghostty-vt-static.lib")
    } else {
        ("ghostty-vt", "libghostty-vt.a")
    }
}

/// On windows-gnu, rustc expects `libname.a`. Zig's `.lib` is the same ar archive.
fn linked_archive(target: &str, name: &str) -> String {
    if target.ends_with("-msvc") {
        format!("{name}.lib")
    } else {
        format!("lib{name}.a")
    }
}

fn cache_dir(variable: &str, name: &str) -> Option<PathBuf> {
    if let Some(dir) = env::var_os(variable).filter(|d| !d.is_empty()) {
        return std::path::absolute(dir).ok();
    }
    std::path::absolute(toolchain::shared_cache()?.join(name)).ok()
}

// Windows may briefly keep Zig's build executable or its outputs open after Zig exits.
fn retry_locked<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    if !cfg!(windows) {
        return operation();
    }
    retry_windows_locks(&[25, 50, 100, 200, 400, 800], operation)
}

fn retry_windows_locks<T>(delays_ms: &[u64], mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for &ms in delays_ms {
        match operation() {
            // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            result => return result,
        }
    }
    operation()
}

fn copy_archive(source: &Path, output: &Path) -> BuildResult<()> {
    retry_locked(|| fs::copy(source, output))
        .map_err(|e| format!("cannot copy {} to {}: {e}", source.display(), output.display()))?;
    Ok(())
}

fn remove_tree(path: &Path) -> BuildResult<()> {
    match retry_locked(|| fs::remove_dir_all(path)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display()).into()),
    }
}

fn discard(path: &Path) {
    if let Err(e) = remove_tree(path) {
        println!("cargo:warning={e}");
    }
}

struct Cache {
    root: PathBuf,
    key: String,
    archive: &'static str,
    lock: File,
}

impl Cache {
    fn open(key: &str, archive: &'static str) -> Option<Self> {
        let root = cache_dir("NED_LIBGHOSTTY_CACHE", "libghostty")?;
        fs::create_dir_all(&root).ok()?;
        let lock = File::create(root.join(format!("{key}.lock"))).ok()?;
        Some(Self {
            root,
            key: key.to_owned(),
            archive,
            lock,
        })
    }

    /// Readers can skip the lock because a single rename publishes the complete archive.
    fn get_or_build(&self, output: &Path, build: impl FnOnce(&Path) -> BuildResult<()>) -> BuildResult<()> {
        let entry = self.root.join(&self.key);
        let cached = entry.join(self.archive);
        if cached.is_file() {
            return copy_archive(&cached, output);
        }
        self.lock
            .lock()
            .map_err(|e| format!("cannot lock cache entry {}: {e}", entry.display()))?;
        if cached.is_file() {
            return copy_archive(&cached, output);
        }

        // A previous interrupted build must never supply this build's archive.
        let staging = self.root.join(format!("{}.staging", self.key));
        remove_tree(&staging)?;
        build(&staging)?;
        let archive = staging.join("lib").join(self.archive);
        copy_archive(&archive, output)?;

        // Cargo has its copy. A locked file can cost us a cache hit, but never the build.
        let publish =
            fs::create_dir_all(&entry).and_then(|()| retry_locked(|| fs::rename(&archive, &cached)));
        if let Err(e) = publish {
            println!(
                "cargo:warning=cannot cache {} as {}: {e}",
                archive.display(),
                cached.display()
            );
        }

        discard(&staging);
        Ok(())
    }
}

fn cache_key(vendor: &Path, provenance: &str, zig: &Zig, target: &str) -> BuildResult<String> {
    let commit = provenance
        .lines()
        .find_map(|line| line.strip_prefix("commit = \"")?.strip_suffix('"'))
        .ok_or("vendor/libghostty-vt/PROVENANCE.toml names no commit")?;
    if !provenance.contains(&zig.sha256) {
        println!(
            "cargo:warning={} is Zig {ZIG_VERSION} but not a binary PROVENANCE.toml pins (sha256 {}); \
             libghostty-vt is built and cached for it separately",
            zig.path.display(),
            zig.sha256
        );
    }
    let mut hasher = Sha256::default();
    for part in [RECIPE, target, OPTIMIZE, &zig.sha256, provenance] {
        hasher.update(part.as_bytes());
        hasher.update(&[0]);
    }
    for source in SOURCES {
        hash_tree(&mut hasher, vendor, &vendor.join(source))?;
    }
    let digest = hex(&hasher.finish());
    Ok(format!(
        "{}-{}-{}",
        commit.get(..12).unwrap_or(commit),
        &digest[..16],
        target
    ))
}

fn hash_tree(hasher: &mut Sha256, base: &Path, path: &Path) -> BuildResult<()> {
    if path.is_dir() {
        for entry in sorted_entries(path).map_err(|e| format!("cannot list {}: {e}", path.display()))? {
            hash_tree(hasher, base, &entry)?;
        }
        return Ok(());
    }
    let relative = path.strip_prefix(base)?;
    hasher.update(relative.as_os_str().as_encoded_bytes());
    hasher.update(&[0]);
    hash_file(hasher, path).map_err(|e| format!("cannot hash {}: {e}", path.display()))?;
    Ok(())
}

fn sorted_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(dir)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort();
    Ok(entries)
}

fn hash_file(hasher: &mut Sha256, path: &Path) -> io::Result<()> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        hasher.update(&buffer[..read]);
    }
}

fn file_sha256(path: &Path) -> BuildResult<String> {
    let mut hasher = Sha256::default();
    hash_file(&mut hasher, path).map_err(|e| format!("cannot hash {}: {e}", path.display()))?;
    Ok(hex(&hasher.finish()))
}

struct Zig {
    path: PathBuf,
    /// Hash the binary behind any wrapper. For downloads, reuse the archive digest
    /// to avoid hashing the 170 MB binary on every build.
    sha256: String,
}

impl Zig {
    fn locate(provenance: &str) -> BuildResult<Self> {
        match toolchain::choose(ZIG_VERSION)? {
            Choice::Installed { zig, binary } => {
                let sha256 = file_sha256(&binary)?;
                Ok(Self { path: zig, sha256 })
            }
            Choice::Download { skipped } => Self::download(provenance, &skipped),
        }
    }

    fn download(provenance: &str, skipped: &str) -> BuildResult<Self> {
        let set_zig = format!(
            "set ZIG to a Zig {ZIG_VERSION} binary inside its release directory to build without the download"
        );
        let release =
            Release::pinned(provenance, env::consts::ARCH, env::consts::OS, ZIG_VERSION).map_err(|why| {
                format!("{skipped}, and no Zig {ZIG_VERSION} can be downloaded: {why}; {set_zig}")
            })?;
        let root = cache_dir("NED_TOOLCHAIN_CACHE", "toolchains").ok_or_else(|| {
            format!("{skipped}, and there is no home directory to download Zig into; {set_zig}")
        })?;
        let unwritable = |err: io::Error| {
            format!(
                "{skipped}, and Zig {ZIG_VERSION} cannot be downloaded into {}: {err}; {set_zig}",
                root.display()
            )
        };
        let exe = release.exe(&root);
        if !exe.is_file() {
            fs::create_dir_all(&root).map_err(unwritable)?;
            let lock = File::create(root.join(format!("{}.lock", release.dir_name()))).map_err(unwritable)?;
            lock.lock().map_err(unwritable)?;
            if !exe.is_file() {
                println!(
                    "cargo:warning={skipped}; downloading Zig {ZIG_VERSION} from {} into {}",
                    release.url,
                    root.display()
                );
                install_release(&release, &root).map_err(|why| {
                    format!(
                        "cannot install Zig {ZIG_VERSION} from {} (expected sha256 {}): {why}; {set_zig}",
                        release.url, release.sha256
                    )
                })?;
            }
        }
        toolchain::probe(&exe, ZIG_VERSION).map_err(|why| format!("{} {why}", exe.display()))?;
        Ok(Self {
            path: exe,
            sha256: release.sha256,
        })
    }

    fn build(&self, vendor: &Path, target: &str, prefix: &Path, out_dir: &Path) -> BuildResult<()> {
        let version_path = vendor.join("VERSION");
        let version = fs::read_to_string(&version_path)
            .map_err(|e| format!("cannot read {}: {e}", version_path.display()))?;
        let local_cache = out_dir.join("zig-local-cache");
        let mut command = Command::new(&self.path);
        command
            .current_dir(vendor)
            .arg("build")
            .arg("--prefix")
            .arg(prefix)
            .arg("--cache-dir")
            .arg(&local_cache)
            // Resolve packages from the vendored tree so Zig never fetches them.
            .arg("--system")
            .arg(vendor.join("zig-pkgs"))
            .args(BUNDLED.iter().map(|name| format!("-fno-sys={name}")))
            .arg("-Demit-lib-vt")
            .arg("-Demit-xcframework=false")
            // The themes package is not vendored.
            .arg("-Demit-themes=false")
            .arg("-Dsimd=true")
            .arg(format!("-Doptimize={OPTIMIZE}"))
            .arg(format!("-Dtarget={}", zig_target(target)?))
            .arg(format!("-Dversion-string={}", version.trim()));
        if let Ok(jobs) = env::var("NUM_JOBS") {
            command.arg(format!("-j{jobs}"));
        }
        if env::var_os("ZIG_GLOBAL_CACHE_DIR").is_none()
            && let Some(dir) = toolchain::shared_cache()
        {
            command.env("ZIG_GLOBAL_CACHE_DIR", dir.join("zig"));
        }
        let mut child = retry_locked(|| command.spawn()).map_err(|e| {
            format!(
                "cannot run {} build in {} for {target}: {e}",
                self.path.display(),
                vendor.display()
            )
        })?;
        let status = child
            .wait()
            .map_err(|e| format!("cannot wait for Zig building {target}: {e}"))?;

        // The shared archive makes keeping Zig's 400 MB local cache unnecessary.
        discard(&local_cache);
        if !status.success() {
            return Err(format!("zig build of vendor/libghostty-vt for {target} failed: {status}").into());
        }
        Ok(())
    }
}

/// Publish the whole release at once. Other builds skip installation if the executable exists.
fn install_release(release: &Release, root: &Path) -> BuildResult<()> {
    let staging = root.join(format!("{}.staging", release.dir_name()));
    remove_tree(&staging)?;
    fs::create_dir_all(&staging)?;
    let unpacked = unpack_release(release, &staging);
    finish_install(release, root, &staging, unpacked)
}

fn finish_install(
    release: &Release,
    root: &Path,
    staging: &Path,
    unpacked: BuildResult<()>,
) -> BuildResult<()> {
    let installed = unpacked.and_then(|()| {
        let source = staging.join(release.dir_name());
        let destination = root.join(release.dir_name());
        retry_locked(|| fs::rename(&source, &destination)).map_err(|e| {
            format!(
                "cannot install {} as {}: {e}",
                source.display(),
                destination.display()
            )
        })?;
        Ok(())
    });
    discard(staging);
    installed
}

fn unpack_release(release: &Release, staging: &Path) -> BuildResult<()> {
    let archive = staging.join(&release.archive);
    let download = Command::new("curl")
        .args(["--fail", "--silent", "--show-error", "--location"])
        .args(["--proto", "=https", "--retry", "2", "--connect-timeout", "20"])
        // Abort if the download stays below 1 KiB/s for a minute.
        .args(["--speed-limit", "1024", "--speed-time", "60"])
        .arg("--output")
        .arg(&archive)
        .arg(&release.url)
        .output()
        .map_err(|err| format!("cannot run curl: {err}"))?;
    if !download.status.success() {
        return Err(String::from_utf8_lossy(&download.stderr).trim().into());
    }
    let digest = file_sha256(&archive)?;
    if digest != release.sha256 {
        return Err(format!("the download's sha256 is {digest}").into());
    }
    let status = Command::new("tar")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(staging)
        .status()
        .map_err(|err| format!("cannot run tar: {err}"))?;
    if !status.success() {
        return Err(format!("tar cannot unpack {}: {status}", archive.display()).into());
    }
    Ok(())
}

fn zig_target(target: &str) -> BuildResult<&'static str> {
    Ok(match target {
        "x86_64-unknown-linux-gnu" => "x86_64-linux-gnu",
        "aarch64-unknown-linux-gnu" => "aarch64-linux-gnu",
        "x86_64-unknown-linux-musl" => "x86_64-linux-musl",
        "aarch64-unknown-linux-musl" => "aarch64-linux-musl",
        "x86_64-apple-darwin" => "x86_64-macos",
        "aarch64-apple-darwin" => "aarch64-macos",
        "x86_64-pc-windows-msvc" => "x86_64-windows-msvc",
        "aarch64-pc-windows-msvc" => "aarch64-windows-msvc",
        "x86_64-pc-windows-gnu" => "x86_64-windows-gnu",
        other => return Err(format!("libghostty-vt has no Zig target for {other}").into()),
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 (FIPS 180-4), enough for cache keys and the zig binary's digest without a dependency.
struct Sha256 {
    state: [u32; 8],
    block: Vec<u8>,
    length: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            block: Vec::with_capacity(64),
            length: 0,
        }
    }
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    fn update(&mut self, mut data: &[u8]) {
        self.length += data.len() as u64;
        if !self.block.is_empty() {
            let take = (64 - self.block.len()).min(data.len());
            self.block.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.block.len() < 64 {
                return;
            }
            let mut block = [0; 64];
            block.copy_from_slice(&self.block);
            self.compress(&block);
            self.block.clear();
        }
        let (blocks, rest) = data.as_chunks::<64>();
        for block in blocks {
            self.compress(block);
        }
        self.block.extend_from_slice(rest);
    }

    fn finish(mut self) -> [u8; 32] {
        let bits = self.length.wrapping_mul(8);
        let mut tail = std::mem::take(&mut self.block);
        tail.push(0x80);
        while tail.len() % 64 != 56 {
            tail.push(0);
        }
        tail.extend_from_slice(&bits.to_be_bytes());
        for block in tail.as_chunks::<64>().0 {
            self.compress(block);
        }
        let mut digest = [0; 32];
        for (out, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *out = word.to_be_bytes();
        }
        digest
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (word, bytes) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (k, w) in Self::K.iter().zip(w) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(*k)
                .wrapping_add(w);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(majority);
            (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (state, value) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *state = state.wrapping_add(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_platform::test_tools::Scratch;

    #[test]
    fn windows_arm64_uses_x64_zig_to_build_an_arm64_library() {
        let provenance = include_str!("../../vendor/libghostty-vt/PROVENANCE.toml");
        let release = Release::pinned(provenance, "aarch64", "windows", ZIG_VERSION).unwrap();
        assert_eq!(release.archive, "zig-x86_64-windows-0.16.0.zip");
        assert_eq!(
            release,
            Release::pinned(provenance, "x86_64", "windows", ZIG_VERSION).unwrap()
        );
        assert_eq!(
            zig_target("aarch64-pc-windows-msvc").unwrap(),
            "aarch64-windows-msvc"
        );
    }

    #[test]
    fn only_transient_windows_locks_are_retried_within_the_limit() {
        let run = |codes: &[i32]| {
            let mut errors = codes.iter();
            retry_windows_locks(&[0, 0, 0], || match errors.next() {
                Some(&code) => Err(io::Error::from_raw_os_error(code)),
                None => Ok(()),
            })
        };

        run(&[5, 32, 33]).unwrap();
        assert_eq!(run(&[5, 5, 5, 5]).unwrap_err().raw_os_error(), Some(5));
        assert_eq!(run(&[2]).unwrap_err().raw_os_error(), Some(2));
    }

    #[cfg(unix)]
    #[test]
    fn a_cleanup_error_cannot_change_the_compiler_result() {
        let dir = Scratch::new("zig-cleanup").unwrap();
        fs::write(dir.join("VERSION"), "1.0.0").unwrap();
        // A file in place of the directory makes remove_dir_all fail even as root.
        let cache = dir.join("zig-local-cache");
        fs::write(&cache, "busy").unwrap();
        let run = |program: &str| {
            let zig = Zig {
                path: program.into(),
                sha256: String::new(),
            };
            zig.build(&dir, "aarch64-pc-windows-msvc", &dir, &dir)
        };

        run("/usr/bin/true").unwrap();
        let error = run("/usr/bin/false").unwrap_err();
        assert!(error.to_string().contains("zig build of vendor/libghostty-vt"));
        assert!(cache.is_file());
    }

    fn test_cache(dir: &Path) -> Cache {
        Cache {
            root: dir.to_owned(),
            key: "test".to_owned(),
            archive: "ghostty-vt-static.lib",
            lock: File::create(dir.join("test.lock")).unwrap(),
        }
    }

    #[test]
    fn a_failed_cache_publication_preserves_cargos_copy() {
        let dir = Scratch::new("zig-publish").unwrap();
        let cache = test_cache(&dir);
        let output = dir.join("output.lib");
        fs::write(dir.join("test"), "blocks the cache directory").unwrap();

        cache
            .get_or_build(&output, |prefix| {
                fs::create_dir_all(prefix.join("lib"))?;
                fs::write(prefix.join("lib").join(cache.archive), "built")?;
                Ok(())
            })
            .unwrap();

        assert_eq!(fs::read(&output).unwrap(), b"built");
        assert!(!dir.join("test.staging").exists());
    }

    #[test]
    fn a_missing_archive_cannot_reuse_an_interrupted_build() {
        let dir = Scratch::new("zig-interrupted").unwrap();
        let cache = test_cache(&dir);
        let output = dir.join("output.lib");
        let stale = dir.join("test.staging/lib");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join(cache.archive), "incomplete").unwrap();

        let error = cache.get_or_build(&output, |_| Ok(())).unwrap_err();
        assert!(error.to_string().contains(cache.archive));
        assert!(!output.exists());
        assert!(!dir.join("test").join(cache.archive).exists());
    }

    #[test]
    fn editing_a_vendored_package_invalidates_the_prebuilt_archive() {
        let dir = Scratch::new("zig-sources").unwrap();
        for source in SOURCES {
            fs::create_dir_all(dir.join(source)).unwrap();
        }
        let package = dir.join("zig-pkgs/terminal");
        fs::create_dir_all(&package).unwrap();
        let zig = Zig {
            path: "zig".into(),
            sha256: "test-zig".into(),
        };
        let key = || cache_key(&dir, "commit = \"test-zig\"", &zig, "target").unwrap();
        let file = package.join("main.zig");
        fs::write(&file, "one").unwrap();
        let first = key();
        fs::write(&file, "two").unwrap();
        assert_ne!(first, key());
    }

    #[test]
    fn a_failed_install_cleans_up_and_keeps_the_first_error() {
        let dir = Scratch::new("zig-install").unwrap();
        let release = Release {
            archive: "zig.tar.xz".into(),
            sha256: String::new(),
            url: String::new(),
        };
        let staging = dir.join("zig.staging");
        fs::create_dir_all(staging.join("zig")).unwrap();
        // Windows lets a directory replace a file, so force failure with a nonempty directory.
        fs::create_dir_all(dir.join("zig")).unwrap();
        fs::write(dir.join("zig").join("previous"), "previous").unwrap();
        assert!(finish_install(&release, &dir, &staging, Ok(())).is_err());
        assert!(!staging.exists());
        assert_eq!(
            fs::read_to_string(dir.join("zig").join("previous")).unwrap(),
            "previous"
        );
        let error = finish_install(&release, &dir, &staging, Err("unpack failed".into())).unwrap_err();
        assert_eq!(error.to_string(), "unpack failed");
    }
}
