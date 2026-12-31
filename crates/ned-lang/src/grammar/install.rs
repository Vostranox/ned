// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Install pinned grammars in the data directory so they survive cache cleanup and work offline.
//! Packs sharing a repository and revision share one checkout. A stamp identifies each
//! built library so later sessions can skip hashing its sources.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ned_base::CancelToken;
use xxhash_rust::xxh3::xxh3_64;

use super::GrammarError;
use super::dynamic::{self, CallResult, Compile, CompilerCall, GrammarSources, Runner, Toolchain};
use super::fetch::{self, Fetch, GitSource};
use crate::pack::PackGrammar;

/// Younger scratch directories may belong to active installations.
const SCRATCH_AGE: Duration = Duration::from_secs(24 * 60 * 60);

const STAMP: &str = ".ned-library";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrammarDir(PathBuf);

impl GrammarDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self(root.into())
    }

    pub fn root(&self) -> &Path {
        &self.0
    }

    pub fn tree(&self, grammar: &PackGrammar) -> PathBuf {
        let url = grammar.git.trim_end_matches('/');
        let repository = url.rsplit(['/', ':']).next().unwrap_or(url);
        let repository = repository.strip_suffix(".git").unwrap_or(repository);
        // Two repositories of one name (forks) at a revision such as `HEAD` are different trees.
        // Only a component containing '_' can collide after escaping. Keep existing pins usable offline.
        let revision = file_name_part(&grammar.rev);
        let key = if revision.contains('_') {
            xxh3_64(format!("{url}\0{}", grammar.rev).as_bytes())
        } else {
            xxh3_64(url.as_bytes()) & 0xffff_ffff
        };
        let name = format!("{}-{key:08x}-{}", file_name_part(repository), revision);
        self.0.join("sources").join(name)
    }

    /// Adopt an inspected checkout at the pack's pin, so its first build can skip the network.
    /// The caller owns the scratch directory and cleans up anything left in it.
    /// The checkout must be on the same filesystem so it can be published by rename.
    pub fn adopt_checkout(&self, grammar: &PackGrammar, checkout: &Path) -> Result<(), GrammarError> {
        let dest = self.tree(grammar);
        let parent = dest.parent().unwrap_or(&self.0);
        fs::create_dir_all(parent).map_err(|source| GrammarError::Io {
            path: parent.to_owned(),
            source,
        })?;
        super::fetch::place_checkout(checkout, &dest, false)
    }

    pub fn grammar_dir(&self, grammar: &PackGrammar) -> PathBuf {
        let tree = self.tree(grammar);
        match &grammar.subpath {
            Some(subpath) => tree.join(&**subpath),
            None => tree,
        }
    }

    pub fn libraries(&self) -> PathBuf {
        self.0.join("lib")
    }

    pub fn sweep(&self, age: Duration) {
        for (dir, prefix) in [(self.0.join("sources"), ".fetch-"), (self.libraries(), ".build-")] {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let scratch = entry.file_name().to_str().is_some_and(|n| n.starts_with(prefix));
                let old = || {
                    entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .is_ok_and(|t| t.elapsed().is_ok_and(|elapsed| elapsed >= age))
                };
                if scratch && old() {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
    }
}

fn file_name_part(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Built(PathBuf),
    Fetched,
    Missing,
}

/// Run off the core. A missing stamp requires reading and hashing the fetched sources.
pub fn status(dir: &GrammarDir, grammar: &PackGrammar, tools: &Toolchain) -> Result<Status, GrammarError> {
    let grammar_dir = dir.grammar_dir(grammar);
    if let Some(library) = stamped(&grammar_dir, &dir.libraries(), &grammar.name, tools) {
        return Ok(Status::Built(library));
    }
    let Ok(sources) = GrammarSources::find(&grammar.name, &grammar_dir) else {
        return Ok(Status::Missing);
    };
    // Lock across both hashing and stamping so a concurrent checkout cannot change the sources.
    let _lock = fetch::lock_publication(&dir.tree(grammar)).ok();
    let library = dir.libraries().join(sources.library_name(tools)?);
    Ok(if installed(&library) {
        stamp(&grammar_dir, &grammar.name, tools, &library);
        Status::Built(library)
    } else {
        Status::Fetched
    })
}

fn stamped(grammar_dir: &Path, libraries: &Path, name: &str, tools: &Toolchain) -> Option<PathBuf> {
    let stamp = fs::read_to_string(grammar_dir.join(STAMP)).ok()?;
    let (key, file) = stamp.trim_end().split_once(' ')?;
    let current = format!("{:016x}", dynamic::toolchain_key(name, tools));
    let plain = Path::new(file).file_name().is_some_and(|f| f == file);
    let library = libraries.join(file);
    (key == current && plain && installed(&library)).then_some(library)
}

/// Once the last process using the old library exits, the next visit can replace it.
/// If it is still locked, keep using it and leave the rebuild for a later visit.
fn installed(library: &Path) -> bool {
    let pending = dynamic::pending_library(library);
    if pending.is_file() {
        let _ = fs::rename(pending, library);
    }
    library.is_file()
}

/// A failed stamp write only costs the next session a hash of the sources.
fn stamp(grammar_dir: &Path, name: &str, tools: &Toolchain, library: &Path) {
    let Some(file) = library.file_name().and_then(|f| f.to_str()) else {
        return;
    };
    let text = format!("{:016x} {file}\n", dynamic::toolchain_key(name, tools));
    let temporary = grammar_dir.join(format!("{STAMP}-{}", dynamic::unique_suffix()));
    if fs::write(&temporary, text).is_err() || fs::rename(&temporary, grammar_dir.join(STAMP)).is_err() {
        let _ = fs::remove_file(&temporary);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Fetch and build only what is missing (a visit).
    Ensure,
    /// Fetch and compile again (`language.install`).
    Rebuild,
}

/// Blocking. Cancellation takes effect between program runs.
pub fn install(
    dir: &GrammarDir,
    grammar: &PackGrammar,
    tools: &Toolchain,
    runner: &dyn Runner,
    cancel: &CancelToken,
    mode: Mode,
) -> Result<PathBuf, GrammarError> {
    let mut installation = Installation::new(dir.clone(), grammar.clone(), tools.clone(), mode);
    let mut ran = None;
    loop {
        match installation.step(ran.take())? {
            Step::Built(library) => return Ok(library.path),
            Step::Git(call) | Step::Compiler(call) => {
                if let Err(cancelled) = cancel.check() {
                    installation.abandon();
                    return Err(cancelled.into());
                }
                ran = Some(runner.run(&call));
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Library {
    pub path: PathBuf,
    /// The loaded library could not be replaced. The rebuild takes effect after restart.
    pub restart: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Git(CompilerCall),
    Compiler(CompilerCall),
    Built(Library),
}

#[derive(Debug)]
pub struct Installation {
    dir: GrammarDir,
    grammar: PackGrammar,
    tools: Toolchain,
    mode: Mode,
    stage: Stage,
}

#[derive(Debug)]
enum Stage {
    Start,
    Fetching(Fetch, VecDeque<CompilerCall>),
    Compiling {
        compile: Compile,
        last: CompilerCall,
        left: VecDeque<CompilerCall>,
        tree: Tree,
    },
    Over,
}

impl Installation {
    pub fn new(dir: GrammarDir, grammar: PackGrammar, tools: Toolchain, mode: Mode) -> Self {
        Self {
            dir,
            grammar,
            tools,
            mode,
            stage: Stage::Start,
        }
    }

    /// Pass `None` first, then the previous program's result. Run off the core because this step
    /// can read and hash the sources.
    pub fn step(&mut self, ran: Option<io::Result<CallResult>>) -> Result<Step, GrammarError> {
        let result = || ran.unwrap_or_else(|| Err(io::Error::other("the program did not run")));
        match std::mem::replace(&mut self.stage, Stage::Over) {
            Stage::Start => self.start(),
            Stage::Fetching(fetch, left) => match fetch.check(result()) {
                Ok(()) => self.fetch(fetch, left),
                Err(err) => {
                    fetch.abandon();
                    Err(err)
                }
            },
            Stage::Compiling {
                compile,
                last,
                left,
                tree,
            } => match compile.check(&last, result()) {
                Ok(()) => self.compile(compile, left, tree),
                Err(err) => {
                    compile.abandon();
                    self.keep_tree(tree);
                    Err(err)
                }
            },
            Stage::Over => Err(GrammarError::Cancelled),
        }
    }

    /// May block while publishing a completed fetch for an offline retry.
    pub fn abandon(&mut self) {
        match std::mem::replace(&mut self.stage, Stage::Over) {
            Stage::Fetching(fetch, _) => fetch.abandon(),
            Stage::Compiling { compile, tree, .. } => {
                compile.abandon();
                self.keep_tree(tree);
            }
            Stage::Start | Stage::Over => {}
        }
    }

    fn start(&mut self) -> Result<Step, GrammarError> {
        self.dir.sweep(SCRATCH_AGE);
        let fetched = self.dir.grammar_dir(&self.grammar).join("src/parser.c").is_file();
        if self.mode == Mode::Ensure && fetched {
            return self.sources(None);
        }
        let source = GitSource {
            name: &self.grammar.name,
            url: &self.grammar.git,
            rev: &self.grammar.rev,
        };
        let (fetch, runs) = Fetch::start(&source, &self.dir.tree(&self.grammar), &self.tools.git)?;
        self.fetch(fetch, runs.into())
    }

    fn fetch(&mut self, fetch: Fetch, mut left: VecDeque<CompilerCall>) -> Result<Step, GrammarError> {
        let Some(call) = left.pop_front() else {
            return self.sources(Some(fetch));
        };
        self.stage = Stage::Fetching(fetch, left);
        Ok(Step::Git(call))
    }

    /// Build from a private fetch or a copy because another session may replace the shared tree.
    fn sources(&mut self, fetched: Option<Fetch>) -> Result<Step, GrammarError> {
        let tree = match fetched {
            Some(fetch) => Tree::Fetched(fetch),
            None => match self.in_place()? {
                Ok(library) => {
                    return Ok(Step::Built(Library {
                        path: library,
                        restart: false,
                    }));
                }
                Err(copy) => Tree::Copied(copy),
            },
        };
        let grammar_dir = self.grammar_dir(&tree);
        let started = GrammarSources::find(&self.grammar.name, &grammar_dir).and_then(|sources| {
            let libraries = self.dir.libraries();
            let library = libraries.join(sources.library_name(&self.tools)?);
            if installed(&library) && self.mode == Mode::Ensure {
                return Ok(Err(library));
            }
            Ok(Ok(Compile::start(&sources, &libraries, &library, &self.tools)?))
        });
        match started {
            Ok(Ok((compile, runs))) => self.compile(compile, runs.into(), tree),
            Ok(Err(library)) => {
                self.publish(tree, &library)?;
                Ok(Step::Built(Library {
                    path: library,
                    restart: false,
                }))
            }
            Err(err) => {
                self.keep_tree(tree);
                Err(err)
            }
        }
    }

    /// Hold the lock through hashing and stamping or copying so the inputs stay consistent.
    fn in_place(&self) -> Result<Result<PathBuf, TreeCopy>, GrammarError> {
        let tree = self.dir.tree(&self.grammar);
        // A grammar directory nobody may write keeps no stamp and needs no lock.
        let _lock = fetch::lock_publication(&tree).ok();
        let grammar_dir = self.dir.grammar_dir(&self.grammar);
        let sources = GrammarSources::find(&self.grammar.name, &grammar_dir)?;
        let library = self.dir.libraries().join(sources.library_name(&self.tools)?);
        if installed(&library) && self.mode == Mode::Ensure {
            stamp(&grammar_dir, &self.grammar.name, &self.tools, &library);
            return Ok(Ok(library));
        }
        TreeCopy::of(&tree, &self.grammar.name).map(Err)
    }

    fn compile(
        &mut self,
        compile: Compile,
        mut left: VecDeque<CompilerCall>,
        tree: Tree,
    ) -> Result<Step, GrammarError> {
        let Some(call) = left.pop_front() else {
            let library = match compile.finish(self.mode) {
                Ok(library) => library,
                Err(err) => {
                    self.keep_tree(tree);
                    return Err(err);
                }
            };
            self.publish(tree, &library.path)?;
            return Ok(Step::Built(library));
        };
        self.stage = Stage::Compiling {
            compile,
            last: call.clone(),
            left,
            tree,
        };
        Ok(Step::Compiler(call))
    }

    fn grammar_dir(&self, tree: &Tree) -> PathBuf {
        let root = match tree {
            Tree::Fetched(fetch) => fetch.tree(),
            Tree::Copied(copy) => &copy.root,
        };
        match &self.grammar.subpath {
            Some(subpath) => root.join(&**subpath),
            None => root.to_owned(),
        }
    }

    fn publish(&self, tree: Tree, library: &Path) -> Result<(), GrammarError> {
        let grammar_dir = self.grammar_dir(&tree);
        match tree {
            Tree::Fetched(fetch) => {
                stamp(&grammar_dir, &self.grammar.name, &self.tools, library);
                fetch.finish(self.mode == Mode::Rebuild)
            }
            Tree::Copied(_) => {
                self.stamp_in_place(library);
                Ok(())
            }
        }
    }

    /// Recheck under the lock because a concurrent checkout may have replaced the sources.
    fn stamp_in_place(&self, library: &Path) {
        let _lock = fetch::lock_publication(&self.dir.tree(&self.grammar)).ok();
        let grammar_dir = self.dir.grammar_dir(&self.grammar);
        let same = GrammarSources::find(&self.grammar.name, &grammar_dir)
            .and_then(|sources| sources.library_name(&self.tools))
            .is_ok_and(|name| library.file_name() == Some(name.as_ref()));
        if same {
            stamp(&grammar_dir, &self.grammar.name, &self.tools, library);
        }
    }

    /// Keep a failed build's checkout for offline retries unless another installation published first.
    fn keep_tree(&self, tree: Tree) {
        if let Tree::Fetched(fetch) = tree {
            let _ = fetch.finish(false);
        }
    }
}

#[derive(Debug)]
enum Tree {
    Fetched(Fetch),
    Copied(TreeCopy),
}

/// Use the fetch directory prefix so `GrammarDir::sweep` also cleans up interrupted copies.
#[derive(Debug)]
struct TreeCopy {
    root: PathBuf,
}

impl TreeCopy {
    fn of(tree: &Path, name: &str) -> Result<TreeCopy, GrammarError> {
        let parent = tree.parent().unwrap_or(tree);
        let copy = TreeCopy {
            root: parent.join(format!(".fetch-{name}-{}", dynamic::unique_suffix())),
        };
        let opts = ned_platform::fs::CopyOpts {
            recursive: true,
            ..ned_platform::fs::CopyOpts::default()
        };
        ned_platform::fs::ops::copy(tree, &copy.root, opts, &CancelToken::never()).map_err(|source| {
            GrammarError::Io {
                path: tree.to_owned(),
                source,
            }
        })?;
        Ok(copy)
    }
}

impl Drop for TreeCopy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn grammar(rev: &str, subpath: Option<&str>) -> PackGrammar {
        PackGrammar {
            name: Arc::from("tsx"),
            symbol: Arc::from("tree_sitter_tsx"),
            git: Arc::from("https://example.org/tree-sitter-typescript"),
            rev: Arc::from(rev),
            subpath: subpath.map(Arc::from),
            injects: Vec::new(),
        }
    }

    fn fetched(name: &str, grammar: &PackGrammar) -> GrammarDir {
        let root = std::env::temp_dir().join(format!("ned-install-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = GrammarDir::new(&root);
        let src = dir.grammar_dir(grammar).join("src");
        std::fs::create_dir_all(&src).expect("a scratch tree");
        std::fs::write(src.join("parser.c"), "int x;\n").expect("a parser");
        dir
    }

    fn ran(success: bool) -> Option<io::Result<CallResult>> {
        Some(Ok(CallResult {
            success,
            output: String::from("parser.c:1: error: something"),
        }))
    }

    #[test]
    fn an_installation_names_its_programs_one_at_a_time() {
        let grammar = grammar("1", None);
        let dir = fetched("steps", &grammar);
        let mut ensure = Installation::new(dir.clone(), grammar.clone(), Toolchain::default(), Mode::Ensure);
        let first = ensure.step(None).expect("a step");
        assert!(
            matches!(&first, Step::Compiler(call) if call.args.iter().any(|a| a == "-c" || a == "/c")),
            "{first:?}"
        );
        let link = ensure.step(ran(true)).expect("a step");
        assert!(
            matches!(&link, Step::Compiler(call) if call.args.iter().any(|a| a == "-shared" || a == "/LD")),
            "{link:?}"
        );
        let failed = ensure.step(ran(false));
        assert!(matches!(failed, Err(GrammarError::Build { .. })), "{failed:?}");
        let scratch: Vec<_> = std::fs::read_dir(dir.libraries())
            .expect("the library directory")
            .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
            .filter(|name| name.starts_with(".build-"))
            .collect();
        assert!(scratch.is_empty(), "{scratch:?}");
        assert!(
            matches!(ensure.step(None), Err(GrammarError::Cancelled)),
            "an ended installation stays over"
        );
        let mut rebuild = Installation::new(dir.clone(), grammar, Toolchain::default(), Mode::Rebuild);
        let first = rebuild.step(None).expect("a step");
        assert!(
            matches!(&first, Step::Git(call) if call.args.iter().any(|a| a == "init")),
            "{first:?}"
        );
        let Step::Git(fetch) = rebuild.step(ran(true)).expect("a step") else {
            panic!("the fetch follows the init");
        };
        for option in [
            "maintenance.auto=false",
            "gc.auto=0",
            "http.lowSpeedLimit=1000",
            "http.lowSpeedTime=30",
        ] {
            assert!(
                fetch.args.iter().any(|a| a == option),
                "{option} in {:?}",
                fetch.args
            );
        }
        let url = fetch
            .args
            .iter()
            .position(|a| a == "https://example.org/tree-sitter-typescript")
            .expect("the repository");
        assert_eq!(fetch.args[url - 1], "--", "{:?}", fetch.args);
        rebuild.abandon();
        let _ = std::fs::remove_dir_all(dir.root());
    }

    #[test]
    fn the_first_visit_after_restart_installs_a_pending_rebuild() {
        let grammar = grammar("2", None);
        let dir = fetched("restart", &grammar);
        let tools = Toolchain::default();
        let sources = GrammarSources::find(&grammar.name, &dir.grammar_dir(&grammar)).unwrap();
        let library = dir.libraries().join(sources.library_name(&tools).unwrap());
        let pending = dynamic::pending_library(&library);
        fs::create_dir_all(dir.libraries()).unwrap();
        // The first lookup hashes the sources. The next lookup has a stamp.
        for new in ["first rebuild", "second rebuild"] {
            fs::write(&library, "old").unwrap();
            fs::write(&pending, new).unwrap();
            assert_eq!(
                status(&dir, &grammar, &tools).unwrap(),
                Status::Built(library.clone())
            );
            assert_eq!(fs::read_to_string(&library).unwrap(), new);
            assert!(!pending.exists());
        }
        let _ = fs::remove_dir_all(dir.root());
    }

    struct Stopping {
        cancel: CancelToken,
        runs: std::sync::atomic::AtomicUsize,
    }

    impl Runner for Stopping {
        fn run(&self, _call: &CompilerCall) -> io::Result<CallResult> {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.cancel.cancel();
            Ok(CallResult {
                success: true,
                output: String::new(),
            })
        }
    }

    #[test]
    fn a_stopped_installation_runs_nothing_more_and_removes_its_scratch() {
        let grammar = grammar("4", None);
        let dir = fetched("stop", &grammar);
        let cancel = CancelToken::detached();
        let runner = Stopping {
            cancel: cancel.clone(),
            runs: std::sync::atomic::AtomicUsize::new(0),
        };
        let stopped = install(
            &dir,
            &grammar,
            &Toolchain::default(),
            &runner,
            &cancel,
            Mode::Ensure,
        );
        assert!(matches!(stopped, Err(GrammarError::Cancelled)), "{stopped:?}");
        assert_eq!(
            runner.runs.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the link after the stopped compile never runs"
        );
        let scratch: Vec<_> = std::fs::read_dir(dir.libraries())
            .expect("the library directory")
            .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
            .collect();
        assert!(scratch.is_empty(), "{scratch:?}");
        let _ = std::fs::remove_dir_all(dir.root());
    }

    fn pretend(call: &CompilerCall, parser: &str) -> Option<io::Result<CallResult>> {
        let args: Vec<String> = call
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        if args.iter().any(|a| a == "init") {
            std::fs::create_dir_all(Path::new(args.last().unwrap()).join(".git")).unwrap();
        } else if args.iter().any(|a| a == "switch") {
            let src = Path::new(&args[1]).join("src");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join("parser.c"), parser).unwrap();
        } else if let Some(at) = args.iter().position(|a| a == "-shared" || a == "/LD") {
            let linked = match args[at + 1..].iter().position(|a| a == "-o") {
                Some(o) => args[at + 2 + o].clone(),
                None => args[at + 1].trim_start_matches("/Fe").to_owned(),
            };
            std::fs::write(linked, "library").unwrap();
        }
        ran(true)
    }

    #[test]
    fn a_build_of_the_tree_in_place_keeps_to_its_sources_while_a_rebuild_replaces_it() {
        let grammar = grammar("HEAD", None);
        let dir = fetched("in-place", &grammar);
        let tools = Toolchain::default();
        let tree = dir.grammar_dir(&grammar);
        let sources = GrammarSources::find(&grammar.name, &tree).unwrap();
        let own = dir.libraries().join(sources.library_name(&tools).unwrap());
        let start = |mode| Installation::new(dir.clone(), grammar.clone(), tools.clone(), mode);
        let mut visit = start(Mode::Ensure);
        let mut step = visit.step(None).unwrap();
        assert!(matches!(step, Step::Compiler(_)), "{step:?}");
        let mut rebuild = start(Mode::Rebuild);
        let mut other = rebuild.step(None).unwrap();
        while let Step::Git(call) | Step::Compiler(call) = &other {
            other = rebuild.step(pretend(call, "int second;\n")).unwrap();
        }
        let Step::Built(rebuilt) = other else {
            panic!("the rebuild ends built");
        };
        while let Step::Compiler(call) = &step {
            step = visit.step(pretend(call, "")).unwrap();
        }
        let Step::Built(library) = step else {
            panic!("the visit ends built");
        };
        assert_eq!(library.path, own, "named by the sources it read");
        assert_eq!(
            stamped(&tree, &dir.libraries(), &grammar.name, &tools),
            Some(rebuilt.path),
            "the tree in place keeps the stamp of its own library"
        );
        let scratch = std::fs::read_dir(dir.root().join("sources"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".fetch-"))
            .count();
        assert_eq!(scratch, 0, "the copy is gone");
        let _ = std::fs::remove_dir_all(dir.root());
    }

    #[test]
    fn a_late_failed_or_stopped_rebuild_keeps_the_tree_in_place() {
        for stopped in [false, true] {
            let grammar = grammar("HEAD", None);
            let dir = fetched(if stopped { "late-stop" } else { "late-fail" }, &grammar);
            let tools = Toolchain::default();
            let start = |mode| Installation::new(dir.clone(), grammar.clone(), tools.clone(), mode);
            let mut first = start(Mode::Rebuild);
            let mut step = first.step(None).unwrap();
            while let Step::Git(call) = &step {
                step = first.step(pretend(call, "int first;\n")).unwrap();
            }
            assert!(matches!(step, Step::Compiler(_)), "{step:?}");
            let mut second = start(Mode::Rebuild);
            let mut other = second.step(None).unwrap();
            while let Step::Git(call) | Step::Compiler(call) = &other {
                other = second.step(pretend(call, "int second;\n")).unwrap();
            }
            let Step::Built(rebuilt) = other else {
                panic!("the second rebuild ends built");
            };
            if stopped {
                first.abandon();
            } else {
                assert!(first.step(ran(false)).is_err());
            }
            let tree = dir.grammar_dir(&grammar);
            assert_eq!(
                std::fs::read_to_string(tree.join("src/parser.c")).unwrap(),
                "int second;\n",
                "stopped: {stopped}"
            );
            assert_eq!(
                stamped(&tree, &dir.libraries(), &grammar.name, &tools),
                Some(rebuilt.path)
            );
            let _ = std::fs::remove_dir_all(dir.root());
        }
    }
}
