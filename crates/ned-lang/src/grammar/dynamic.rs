// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build dynamic grammars in the background. Hash the inputs into each library name
//! so existing trees can keep using the old library after a rebuild.
//! Publish by rename so concurrent builds and crashes never expose a partial library.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::CancelToken;
use xxhash_rust::xxh3::Xxh3;

use super::GrammarError;
use super::install::{Library, Mode};

/// Bumped whenever the build itself changes, so libraries of an older build are not reused.
const BUILD_FORMAT: &str = "ned-grammar-build-1";

/// The target this crate was built for; dynamic grammars are compiled for it too.
const TARGET: &str = env!("NED_LANG_TARGET");

/// GCC's strict aliasing at `-O2` miscompiles `tree_sitter/array.h` casts and can corrupt
/// the heap on tree-sitter-haskell's first parse. Clang rejects `-fPIC` on Windows.
const COMMON_FLAGS: &[&str] = &["-O2", "-fPIC", "-w", "-fno-strict-aliasing"];

/// MSVC does not optimise by strict aliasing.
/// Without `/utf-8`, MSVC can emit node names in a local code page and tree-sitter can panic.
const MSVC_FLAGS: &[&str] = &["/nologo", "/O2", "/w", "/utf-8"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompilerCall {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub dir: PathBuf,
    pub env: Vec<(OsString, OsString)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallResult {
    pub success: bool,
    /// Include stdout because MSVC's `cl` writes diagnostics there.
    pub output: String,
}

/// The editor spawns on `ned-spawn` and waits on a CPU worker, off the core.
pub trait Runner: Send + Sync {
    fn run(&self, call: &CompilerCall) -> io::Result<CallResult>;

    /// The library's cache key must reflect the compilers the runner actually uses.
    fn toolchain(&self, tools: &Toolchain) -> Toolchain {
        tools.clone()
    }
}

/// Tools and tests have no `ned-spawn` thread. Suppress credential prompts so fetches cannot hang.
/// An empty `GIT_ASKPASS` also prevents fallback to `SSH_ASKPASS`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalRunner;

impl Runner for LocalRunner {
    fn run(&self, call: &CompilerCall) -> io::Result<CallResult> {
        let mut command = Command::new(&call.program);
        command
            .args(&call.args)
            .current_dir(&call.dir)
            .envs(call.env.iter().map(|(k, v)| (k, v)))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = ned_base::spawn_lock::spawn(&mut command)?.wait_with_output()?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Ok(CallResult {
            success: output.status.success(),
            output: text,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toolchain {
    pub cc: OsString,
    pub cxx: OsString,
    /// Git fetches the sources but does not affect the library's identity.
    pub git: OsString,
}

impl Default for Toolchain {
    fn default() -> Self {
        Self {
            cc: "cc".into(),
            cxx: "c++".into(),
            git: "git".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    Gnu,
    Zig,
    Msvc,
}

impl Flavor {
    #[must_use]
    pub fn of(program: &OsStr) -> Self {
        let text = program.to_string_lossy();
        let name = text.rsplit(['/', '\\']).next().unwrap_or_default();
        let stem = name
            .rsplit_once('.')
            .map_or(name, |(stem, _)| stem)
            .to_ascii_lowercase();
        match stem.as_str() {
            "cl" | "clang-cl" => Flavor::Msvc,
            "zig" => Flavor::Zig,
            _ => Flavor::Gnu,
        }
    }

    const fn object_extension(self) -> &'static str {
        match self {
            Flavor::Msvc => "obj",
            Flavor::Gnu | Flavor::Zig => "o",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Driver {
    pub program: OsString,
    /// Its leading arguments (`zig`'s `cc` or `c++`).
    pub lead: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub flavor: Flavor,
}

impl Driver {
    /// On Windows, `cc` and `c++` may resolve to MSVC or Zig.
    #[must_use]
    pub fn of(program: &OsStr, cpp: bool) -> Self {
        let host = (program == "cc" || program == "c++")
            .then(ned_platform::toolchain::default_c_compiler)
            .flatten();
        let (program, env) = match host {
            Some(host) => (host.program.clone(), host.env.clone()),
            None => (program.to_owned(), Vec::new()),
        };
        let flavor = Flavor::of(&program);
        let lead = match flavor {
            Flavor::Zig => vec![OsString::from(if cpp { "c++" } else { "cc" })],
            Flavor::Gnu | Flavor::Msvc => Vec::new(),
        };
        Driver {
            program,
            lead,
            env,
            flavor,
        }
    }
}

fn gnu_flags() -> impl Iterator<Item = &'static str> {
    COMMON_FLAGS
        .iter()
        .copied()
        .filter(|flag| !(ned_platform::RUNNING_ON_WINDOWS && *flag == "-fPIC"))
}

#[derive(Clone, Debug)]
pub(crate) struct GrammarSources {
    name: String,
    src: PathBuf,
    units: Vec<PathBuf>,
    cpp: bool,
}

impl GrammarSources {
    pub(crate) fn find(name: &str, dir: &Path) -> Result<Self, GrammarError> {
        let src = std::path::absolute(dir)
            .map_err(|e| io_error(dir, e))?
            .join("src");
        let parser = src.join("parser.c");
        if !parser.is_file() {
            return Err(GrammarError::NoSources {
                name: name.into(),
                searched: dir.display().to_string(),
            });
        }
        let mut units = vec![parser];
        let mut cpp = false;
        for scanner in ["scanner.c", "scanner.cc"] {
            let path = src.join(scanner);
            if path.is_file() {
                cpp |= scanner.ends_with(".cc");
                units.push(path);
            }
        }
        Ok(Self {
            name: name.to_owned(),
            src,
            units,
            cpp,
        })
    }

    /// Reads every file under `src/`, which can total tens of megabytes.
    pub(crate) fn library_name(&self, tools: &Toolchain) -> Result<String, GrammarError> {
        let mut hasher = build_identity(&self.name, tools);
        let mut files = Vec::new();
        list_files(&self.src, &mut files).map_err(|e| io_error(&self.src, e))?;
        files.sort();
        for file in &files {
            let contents = fs::read(file).map_err(|e| io_error(file, e))?;
            let relative = file.strip_prefix(&self.src).unwrap_or(file);
            hash_part(&mut hasher, relative.as_os_str().as_encoded_bytes());
            hash_part(&mut hasher, &contents);
        }
        Ok(format!(
            "{}tree-sitter-{}-{:016x}.{}",
            std::env::consts::DLL_PREFIX,
            self.name,
            hasher.digest(),
            std::env::consts::DLL_EXTENSION
        ))
    }
}

/// Include MSVC flags only for MSVC builds to avoid invalidating other compilers' caches.
fn build_identity(name: &str, tools: &Toolchain) -> Xxh3 {
    let mut hasher = Xxh3::new();
    for part in [BUILD_FORMAT, TARGET, name] {
        hash_part(&mut hasher, part.as_bytes());
    }
    let mut msvc = false;
    for tool in [&tools.cc, &tools.cxx] {
        let driver = Driver::of(tool, false);
        msvc |= driver.flavor == Flavor::Msvc;
        hash_part(&mut hasher, driver.program.as_encoded_bytes());
    }
    hash_part(&mut hasher, COMMON_FLAGS.join(" ").as_bytes());
    if msvc {
        hash_part(&mut hasher, MSVC_FLAGS.join(" ").as_bytes());
    }
    hasher
}

/// The part of the library identity independent of the source files.
pub(crate) fn toolchain_key(name: &str, tools: &Toolchain) -> u64 {
    build_identity(name, tools).digest()
}

/// Run hashing and compilation on the CPU pool.
/// `cancel` stops a build between two compiler runs.
pub(crate) fn build(
    sources: &GrammarSources,
    cache: &Path,
    tools: &Toolchain,
    runner: &dyn Runner,
    cancel: &CancelToken,
) -> Result<PathBuf, GrammarError> {
    let library = cache.join(sources.library_name(tools)?);
    if library.is_file() {
        return Ok(library);
    }
    compile_into(sources, cache, &library, tools, runner, cancel)
}

fn compile_into(
    sources: &GrammarSources,
    cache: &Path,
    library: &Path,
    tools: &Toolchain,
    runner: &dyn Runner,
    cancel: &CancelToken,
) -> Result<PathBuf, GrammarError> {
    let (compile, runs) = Compile::start(sources, cache, library, tools)?;
    let ran = runs.iter().try_for_each(|call| {
        cancel.check()?;
        compile.check(call, runner.run(call))
    });
    match ran {
        Ok(()) => Ok(compile.finish(Mode::Ensure)?.path),
        Err(err) => {
            compile.abandon();
            Err(err)
        }
    }
}

/// Blocking file-system work in `start`, `finish` and `abandon`.
#[derive(Debug)]
pub(crate) struct Compile {
    name: Arc<str>,
    work: PathBuf,
    linked: PathBuf,
    library: PathBuf,
}

impl Compile {
    pub(crate) fn start(
        sources: &GrammarSources,
        cache: &Path,
        library: &Path,
        tools: &Toolchain,
    ) -> Result<(Self, Vec<CompilerCall>), GrammarError> {
        fs::create_dir_all(cache).map_err(|e| io_error(cache, e))?;
        let work = std::path::absolute(cache)
            .map_err(|e| io_error(cache, e))?
            .join(format!(".build-{}-{}", sources.name, unique_suffix()));
        fs::create_dir_all(&work).map_err(|e| io_error(&work, e))?;
        let call = |driver: Driver, args: Vec<OsString>| CompilerCall {
            program: driver.program,
            args: driver.lead.into_iter().chain(args).collect(),
            dir: work.clone(),
            env: driver.env,
        };
        // Paths go to the compiler in the system's own spelling.
        let native = |path: &Path| ned_platform::path::native(path).into_os_string();
        let mut runs = Vec::with_capacity(sources.units.len() + 1);
        let mut objects = Vec::with_capacity(sources.units.len());
        for (i, unit) in sources.units.iter().enumerate() {
            let cpp = unit.extension().is_some_and(|e| e == "cc");
            let driver = Driver::of(if cpp { &tools.cxx } else { &tools.cc }, cpp);
            let object = work.join(format!("unit{i}.{}", driver.flavor.object_extension()));
            let args = match driver.flavor {
                Flavor::Msvc => {
                    let mut args: Vec<OsString> = MSVC_FLAGS.iter().map(OsString::from).collect();
                    if cpp {
                        args.push("/EHsc".into());
                    }
                    args.push(concat_os("/I", &native(&sources.src)));
                    args.extend(["/c".into(), native(unit)]);
                    args.push(concat_os("/Fo", &native(&object)));
                    args
                }
                Flavor::Gnu | Flavor::Zig => {
                    let mut args: Vec<OsString> = gnu_flags().map(OsString::from).collect();
                    args.push(if cpp { "-std=c++14" } else { "-std=c11" }.into());
                    args.push(concat_os("-I", &native(&sources.src)));
                    args.extend(["-c".into(), native(unit), "-o".into(), native(&object)]);
                    args
                }
            };
            runs.push(call(driver, args));
            objects.push(object);
        }
        let linked = work.join(format!("library.{}", std::env::consts::DLL_EXTENSION));
        // The C++ driver links the C++ runtime an external scanner in C++ needs.
        let driver = Driver::of(if sources.cpp { &tools.cxx } else { &tools.cc }, sources.cpp);
        let mut args: Vec<OsString> = match driver.flavor {
            Flavor::Msvc => vec!["/nologo".into(), "/LD".into(), concat_os("/Fe", &native(&linked))],
            Flavor::Gnu | Flavor::Zig => vec!["-shared".into(), "-o".into(), native(&linked)],
        };
        args.extend(objects.iter().map(|object| native(object)));
        runs.push(call(driver, args));
        let compile = Self {
            name: Arc::from(sources.name.as_str()),
            work,
            linked,
            library: library.to_path_buf(),
        };
        Ok((compile, runs))
    }

    pub(crate) fn check(&self, call: &CompilerCall, ran: io::Result<CallResult>) -> Result<(), GrammarError> {
        let result = ran.map_err(|source| GrammarError::Compiler {
            name: Arc::clone(&self.name),
            program: call.program.to_string_lossy().into_owned(),
            source,
        })?;
        if result.success {
            return Ok(());
        }
        Err(GrammarError::Build {
            name: Arc::clone(&self.name),
            message: tail(&result.output, 20),
        })
    }

    pub(crate) fn finish(self, mode: Mode) -> Result<Library, GrammarError> {
        let placed = self.publish(mode);
        self.abandon();
        placed.map(|restart| Library {
            path: self.library,
            restart,
        })
    }

    fn publish(&self, mode: Mode) -> Result<bool, GrammarError> {
        let output = fs::metadata(&self.linked).map_err(|e| io_error(&self.linked, e))?;
        if !output.is_file() || output.len() == 0 {
            return Err(io_error(&self.linked, io::ErrorKind::InvalidData.into()));
        }
        match fs::rename(&self.linked, &self.library) {
            Ok(()) => Ok(false),
            Err(err) => self.keep_existing(mode, err),
        }
    }

    /// Windows can keep a loaded DLL locked. Its name already identifies the inputs,
    /// even when the linker puts a different timestamp in each copy.
    fn keep_existing(&self, mode: Mode, err: io::Error) -> Result<bool, GrammarError> {
        if !self.library.is_file() {
            return Err(io_error(&self.library, err));
        }
        if mode == Mode::Ensure {
            return Ok(false);
        }
        let pending = pending_library(&self.library);
        fs::rename(&self.linked, &pending).map_err(|e| io_error(&pending, e))?;
        Ok(true)
    }

    pub(crate) fn abandon(&self) {
        let _ = fs::remove_dir_all(&self.work);
    }
}

/// A complete rebuild awaiting release of the library with the same source and compiler hash.
pub(super) fn pending_library(library: &Path) -> PathBuf {
    library.with_extension("pending")
}

pub(super) fn unique_suffix() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Feeds one length-prefixed part, so `ab` + `c` and `a` + `bc` hash differently.
fn hash_part(hasher: &mut Xxh3, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn list_files(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            list_files(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

fn concat_os(prefix: &str, rest: &std::ffi::OsStr) -> OsString {
    let mut joined = OsString::from(prefix);
    joined.push(rest);
    joined
}

pub(super) fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

fn io_error(path: &Path, source: io::Error) -> GrammarError {
    GrammarError::Io {
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_unit_compiles_optimised_without_strict_aliasing() {
        let dir = super::super::vendored_dir()
            .expect("development build")
            .join("comment");
        let sources = GrammarSources::find("comment", &dir).expect("the comment grammar is vendored");
        let cache = std::env::temp_dir().join(format!("ned-compile-flags-{}", std::process::id()));
        let library = cache.join("library.so");
        let gcc = Toolchain {
            cc: "gcc".into(),
            cxx: "g++".into(),
            ..Toolchain::default()
        };
        let (compile, runs) = Compile::start(&sources, &cache, &library, &gcc).expect("a scratch directory");
        let (link, units) = runs.split_last().expect("a link");
        assert_eq!(units.len(), 2, "the parser and the scanner");
        for unit in units {
            for flag in ["-O2", "-fno-strict-aliasing", "-c"] {
                assert!(unit.args.iter().any(|a| a == flag), "{flag} in {:?}", unit.args);
            }
            let pic = unit.args.iter().any(|a| a == "-fPIC");
            assert_eq!(
                pic,
                !ned_platform::RUNNING_ON_WINDOWS,
                "-fPIC where code is not PIC already"
            );
        }
        assert!(link.args.iter().any(|a| a == "-shared"), "{:?}", link.args);
        compile.abandon();
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn msvc_and_zig_take_their_own_arguments() {
        assert_eq!(Flavor::of(OsStr::new(r"C:\VS\bin\cl.exe")), Flavor::Msvc);
        assert_eq!(Flavor::of(OsStr::new("clang-cl")), Flavor::Msvc);
        assert_eq!(Flavor::of(OsStr::new("/usr/bin/zig")), Flavor::Zig);
        assert_eq!(Flavor::of(OsStr::new("clang")), Flavor::Gnu);
        let dir = super::super::vendored_dir()
            .expect("development build")
            .join("comment");
        let sources = GrammarSources::find("comment", &dir).expect("the comment grammar is vendored");
        let cache = std::env::temp_dir().join(format!("ned-compile-msvc-{}", std::process::id()));
        let library = cache.join("library.dll");
        let tools = |cc: &str, cxx: &str| Toolchain {
            cc: cc.into(),
            cxx: cxx.into(),
            ..Toolchain::default()
        };
        let (compile, runs) =
            Compile::start(&sources, &cache, &library, &tools("cl", "cl")).expect("scratch");
        let (link, units) = runs.split_last().expect("a link");
        for unit in units {
            assert_eq!(unit.program, "cl");
            for flag in ["/O2", "/c", "/utf-8"] {
                assert!(unit.args.iter().any(|a| a == flag), "{flag} in {:?}", unit.args);
            }
            let object = unit
                .args
                .iter()
                .find_map(|a| a.to_str()?.strip_prefix("/Fo"))
                .expect("/Fo");
            assert!(object.ends_with(".obj"), "{object}");
        }
        assert!(link.args.iter().any(|a| a == "/LD"), "{:?}", link.args);
        compile.abandon();
        let (compile, runs) =
            Compile::start(&sources, &cache, &library, &tools("zig", "zig")).expect("scratch");
        assert!(runs.iter().all(|run| run.program == "zig"));
        assert_eq!(runs[0].args[0], "cc", "a C unit: {:?}", runs[0].args);
        let link = runs.last().expect("a link");
        assert!(link.args.iter().any(|a| a == "-shared"), "{:?}", link.args);
        compile.abandon();
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn missing_link_output_cannot_reuse_an_old_library() {
        let cache = ned_platform::test_tools::Scratch::new("missing-link").unwrap();
        let library = cache.join("existing");
        fs::write(&library, "old").unwrap();
        for mode in [Mode::Ensure, Mode::Rebuild] {
            for empty in [false, true] {
                let work = cache.join("work");
                fs::create_dir(&work).unwrap();
                let linked = work.join("library");
                if empty {
                    fs::write(&linked, "").unwrap();
                }
                let compile = Compile {
                    name: "c".into(),
                    linked,
                    work: work.clone(),
                    library: library.clone(),
                };
                assert!(matches!(compile.finish(mode), Err(GrammarError::Io { .. })));
                assert_eq!(fs::read(&library).unwrap(), b"old");
                assert!(!work.exists());
            }
        }
    }

    #[test]
    fn a_locked_library_satisfies_a_visit_but_keeps_a_rebuild_for_restart() {
        let cache = ned_platform::test_tools::Scratch::new("locked-library").unwrap();
        let compile = Compile {
            name: "c".into(),
            linked: cache.join("linked"),
            work: cache.to_path_buf(),
            library: cache.join("existing"),
        };
        fs::write(&compile.linked, "new timestamp").unwrap();
        let denied = || io::ErrorKind::PermissionDenied.into();
        assert!(compile.keep_existing(Mode::Ensure, denied()).is_err());
        fs::write(&compile.library, "old timestamp").unwrap();
        assert!(!compile.keep_existing(Mode::Ensure, denied()).unwrap());
        let pending = pending_library(&compile.library);
        assert!(!pending.exists());
        assert!(compile.keep_existing(Mode::Rebuild, denied()).unwrap());
        assert_eq!(fs::read(&compile.library).unwrap(), b"old timestamp");
        assert_eq!(fs::read(&pending).unwrap(), b"new timestamp");
    }
}
