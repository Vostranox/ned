// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The static core loads without I/O. Build and load dynamic grammars on the CPU pool.
//! Libraries stay open for the lifetime of the process so old trees survive reloads.
//! Keep all unsafe grammar loading in this module.

pub mod builtin;
pub mod dynamic;
mod fetch;
pub mod install;
pub mod libs;

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use ned_base::{CancelToken, Cancelled, CpuPool, ErrorKind, Kinded, Prio};
use parking_lot::Mutex;
use tree_sitter::Language;

use crate::def::{GrammarSource, GrammarSpec, Link};
use dynamic::{GrammarSources, Runner, Toolchain};

#[derive(Clone)]
pub struct Grammar(Arc<Loaded>);

struct Loaded {
    name: Arc<str>,
    language: Language,
    origin: Origin,
    serial: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    Static,
    Library(PathBuf),
}

impl Grammar {
    fn new(name: Arc<str>, language: Language, origin: Origin) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(Arc::new(Loaded {
            name,
            language,
            origin,
            serial: NEXT.fetch_add(1, Ordering::Relaxed),
        }))
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn language(&self) -> &Language {
        &self.0.language
    }

    pub fn origin(&self) -> &Origin {
        &self.0.origin
    }

    pub fn abi(&self) -> usize {
        self.0.language.abi_version()
    }

    /// Unique per load so query caches can distinguish rebuilt grammars.
    pub fn serial(&self) -> u64 {
        self.0.serial
    }
}

impl fmt::Debug for Grammar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Grammar")
            .field("name", &self.0.name)
            .field("abi", &self.abi())
            .field("origin", &self.0.origin)
            .field("serial", &self.0.serial)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GrammarError {
    #[error("no grammar {0} in the static core")]
    NotStatic(Arc<str>),
    #[error("no sources for grammar {name} (searched {searched})")]
    NoSources { name: Arc<str>, searched: String },
    #[error("no grammar cache to build grammar {0} into")]
    NoCache(Arc<str>),
    #[error("cannot run {program} to build grammar {name}: {source}")]
    Compiler {
        name: Arc<str>,
        program: String,
        #[source]
        source: io::Error,
    },
    #[error("cannot run git to fetch grammar {name}: {source}")]
    Git {
        name: Arc<str>,
        #[source]
        source: io::Error,
    },
    #[error("cannot fetch grammar {name}: {message}")]
    Fetch { name: Arc<str>, message: String },
    #[error("cannot build grammar {name}: {message}")]
    Build { name: Arc<str>, message: String },
    #[error("cannot load {}: {message}", path.display())]
    Load { path: PathBuf, message: String },
    #[error("{what}: grammar ABI {abi} is not supported (tree-sitter runs {min} to {max})")]
    Abi {
        what: String,
        abi: usize,
        min: usize,
        max: usize,
    },
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("the grammar load was cancelled")]
    Cancelled,
    #[error("grammar {name} did not load earlier ({message}); reload it to try again")]
    Failed {
        name: Arc<str>,
        kind: ErrorKind,
        message: String,
    },
}

impl Kinded for GrammarError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NotStatic(_) | Self::NoSources { .. } => ErrorKind::NotFound,
            Self::NoCache(_) | Self::Abi { .. } => ErrorKind::Unsupported,
            Self::Compiler { source, .. } | Self::Git { source, .. } => ErrorKind::of_io(source),
            Self::Fetch { .. } => ErrorKind::Io,
            Self::Build { .. } => ErrorKind::Internal,
            Self::Load { .. } => ErrorKind::Io,
            Self::Io { source, .. } => ErrorKind::of_io(source),
            Self::Cancelled => ErrorKind::Cancelled,
            Self::Failed { kind, .. } => *kind,
        }
    }
}

impl From<Cancelled> for GrammarError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

#[derive(Clone)]
pub struct GrammarConfig {
    /// Search `<root>/<dir>/src/parser.c` in order. An empty list uses [`source_roots`].
    pub sources: Vec<PathBuf>,
    /// Without a cache only static and prebuilt grammars load.
    pub cache: Option<PathBuf>,
    pub tools: Toolchain,
    pub runner: Arc<dyn Runner>,
}

impl GrammarConfig {
    pub fn new(cache: Option<PathBuf>, runner: Arc<dyn Runner>) -> Self {
        Self {
            sources: Vec::new(),
            cache,
            tools: Toolchain::default(),
            runner,
        }
    }
}

impl fmt::Debug for GrammarConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrammarConfig")
            .field("sources", &self.sources)
            .field("cache", &self.cache)
            .field("tools", &self.tools)
            .finish_non_exhaustive()
    }
}

/// The name, upstream git URL, directory and revision of each vendored grammar.
pub const VENDORED_UPSTREAMS: &[(&str, &str, &str, &str)] =
    include!(concat!(env!("OUT_DIR"), "/upstreams.rs"));

/// The repository's vendored grammar trees, available only in development builds.
pub fn vendored_dir() -> Option<PathBuf> {
    Some(ned_platform::path::checkout_root()?.join("vendor/grammars"))
}

const INSTALLED_TREES: &str = "share/ned/grammars";

/// Search the Linux archive, portable Windows zip and macOS bundle layouts
/// before falling back to the development checkout.
/// Follow executable symlinks so a link outside the installation still finds its grammars.
pub fn source_roots() -> &'static [PathBuf] {
    static ROOTS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    ROOTS.get_or_init(|| source_roots_for(ned_platform::path::current_exe().as_deref(), vendored_dir()))
}

fn source_roots_for(exe: Option<&Path>, checkout: Option<PathBuf>) -> Vec<PathBuf> {
    let dir = exe.and_then(Path::parent);
    let parent = dir.and_then(Path::parent);
    let mut prefixes = [
        parent.map(Path::to_path_buf),
        dir.map(Path::to_path_buf),
        parent.map(|contents| contents.join("Resources")),
    ];
    // A portable zip may be unpacked inside another installation.
    if exe
        .and_then(Path::extension)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        prefixes.swap(0, 1);
    }
    let installed = prefixes
        .into_iter()
        .flatten()
        .map(|prefix| prefix.join(INSTALLED_TREES))
        .find(|trees| trees.is_dir());
    installed
        .into_iter()
        .chain(checkout.filter(|dir| dir.is_dir()))
        .collect()
}

/// Clones share a cache. Loads of the same grammar serialize.
/// Cache failures until reload to avoid retrying a missing compiler on every parse.
/// Cancellation does not count as a failure.
#[derive(Clone)]
pub struct Grammars(Arc<Shared>);

struct Shared {
    config: GrammarConfig,
    loaded: Mutex<HashMap<GrammarSpecKey, Grammar>>,
    building: Mutex<HashMap<GrammarSpecKey, Arc<Mutex<()>>>>,
    failed: Mutex<HashMap<GrammarSpecKey, (ErrorKind, String)>>,
}

/// Grammars with the same name can come from different sources or export different symbols.
type GrammarSpecKey = (Arc<str>, GrammarSource, Option<Arc<str>>);

impl Grammars {
    pub fn new(config: GrammarConfig) -> Self {
        Self(Arc::new(Shared {
            config,
            loaded: Mutex::default(),
            building: Mutex::default(),
            failed: Mutex::default(),
        }))
    }

    pub fn config(&self) -> &GrammarConfig {
        &self.0.config
    }

    /// Returns static or already loaded grammars without I/O.
    pub fn get(&self, spec: &GrammarSpec) -> Option<Grammar> {
        if spec.link == Link::Static {
            return self.load_static(spec).ok();
        }
        self.0.loaded.lock().get(&key(spec)).cloned()
    }

    /// A failed grammar's injections are no longer pending.
    pub fn failed(&self, spec: &GrammarSpec) -> bool {
        spec.link == Link::Dynamic && self.0.failed.lock().contains_key(&key(spec))
    }

    /// Blocking. Use [`Grammars::load_on`] from the core.
    pub fn load(&self, spec: &GrammarSpec) -> Result<Grammar, GrammarError> {
        self.load_while(spec, &CancelToken::never())
    }

    /// Recheck both caches under the build lock in case another load finished while we waited.
    fn load_while(&self, spec: &GrammarSpec, cancel: &CancelToken) -> Result<Grammar, GrammarError> {
        if spec.link == Link::Static {
            return self.load_static(spec);
        }
        if let Some(grammar) = self.get(spec) {
            return Ok(grammar);
        }
        self.check_failed(spec)?;
        let lock = self.lock_for(spec);
        let _building = lock.lock();
        cancel.check()?;
        if let Some(grammar) = self.get(spec) {
            return Ok(grammar);
        }
        self.check_failed(spec)?;
        let grammar = self.remember(spec, self.open_dynamic(spec, cancel))?;
        self.0.loaded.lock().insert(key(spec), grammar.clone());
        Ok(grammar)
    }

    /// Rebuild changed sources under a new versioned name. A failed reload leaves
    /// the old grammar cached. Blocks like [`Grammars::load`].
    pub fn reload(&self, spec: &GrammarSpec) -> Result<Grammar, GrammarError> {
        if spec.link == Link::Static {
            return self.load_static(spec);
        }
        let lock = self.lock_for(spec);
        let _building = lock.lock();
        self.0.failed.lock().remove(&key(spec));
        let grammar = self.remember(spec, self.open_dynamic(spec, &CancelToken::never()))?;
        let mut loaded = self.0.loaded.lock();
        match loaded.get(&key(spec)) {
            Some(old) if old.origin() == grammar.origin() => Ok(old.clone()),
            _ => {
                loaded.insert(key(spec), grammar.clone());
                Ok(grammar)
            }
        }
    }

    /// A build checks for cancellation between compiler runs.
    pub fn load_on(
        &self,
        pool: &CpuPool,
        prio: Prio,
        spec: GrammarSpec,
        tok: CancelToken,
    ) -> impl Future<Output = Result<Grammar, GrammarError>> + Send + 'static {
        let this = self.clone();
        let job = pool.run(prio, tok, move |tok| {
            tok.check()?;
            this.load_while(&spec, tok)
        });
        async move { job.await? }
    }

    fn lock_for(&self, spec: &GrammarSpec) -> Arc<Mutex<()>> {
        self.0.building.lock().entry(key(spec)).or_default().clone()
    }

    fn check_failed(&self, spec: &GrammarSpec) -> Result<(), GrammarError> {
        match self.0.failed.lock().get(&key(spec)) {
            Some((kind, message)) => Err(GrammarError::Failed {
                name: spec.name.clone(),
                kind: *kind,
                message: message.clone(),
            }),
            None => Ok(()),
        }
    }

    fn remember(
        &self,
        spec: &GrammarSpec,
        loaded: Result<Grammar, GrammarError>,
    ) -> Result<Grammar, GrammarError> {
        if let Err(error) = &loaded
            && !matches!(error, GrammarError::Cancelled)
        {
            self.0
                .failed
                .lock()
                .insert(key(spec), (error.kind(), error.to_string()));
        }
        loaded
    }

    fn load_static(&self, spec: &GrammarSpec) -> Result<Grammar, GrammarError> {
        self.load_static_within(spec, supported_abi())
    }

    fn load_static_within(
        &self,
        spec: &GrammarSpec,
        supported: RangeInclusive<usize>,
    ) -> Result<Grammar, GrammarError> {
        let k = key(spec);
        if let Some(grammar) = self.0.loaded.lock().get(&k) {
            return Ok(grammar.clone());
        }
        let language =
            builtin::language(&spec.name).ok_or_else(|| GrammarError::NotStatic(spec.name.clone()))?;
        check_abi_within(&language, &spec.name, supported)?;
        let grammar = Grammar::new(spec.name.clone(), language, Origin::Static);
        Ok(self.0.loaded.lock().entry(k).or_insert(grammar).clone())
    }

    fn open_dynamic(&self, spec: &GrammarSpec, cancel: &CancelToken) -> Result<Grammar, GrammarError> {
        let library = match &spec.source {
            GrammarSource::Library(path) => path.clone(),
            GrammarSource::Vendored(dir) => self.build(spec, &self.find_vendored(spec, dir)?, cancel)?,
            GrammarSource::Dir(dir) => self.build(spec, dir, cancel)?,
        };
        let language = libs::language(&library, &spec.symbol)?;
        Ok(Grammar::new(
            spec.name.clone(),
            language,
            Origin::Library(library),
        ))
    }

    fn build(&self, spec: &GrammarSpec, dir: &Path, cancel: &CancelToken) -> Result<PathBuf, GrammarError> {
        let config = &self.0.config;
        let cache = config
            .cache
            .as_deref()
            .ok_or_else(|| GrammarError::NoCache(spec.name.clone()))?;
        let sources = GrammarSources::find(&spec.name, dir)?;
        let tools = config.runner.toolchain(&config.tools);
        dynamic::build(&sources, cache, &tools, config.runner.as_ref(), cancel)
    }

    fn find_vendored(&self, spec: &GrammarSpec, dir: &str) -> Result<PathBuf, GrammarError> {
        let roots = match self.0.config.sources.as_slice() {
            [] => source_roots(),
            roots => roots,
        };
        roots
            .iter()
            .map(|root| root.join(dir))
            .find(|tree| tree.join("src/parser.c").is_file())
            .ok_or_else(|| GrammarError::NoSources {
                name: spec.name.clone(),
                searched: roots
                    .iter()
                    .map(|r| r.join(dir).display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            })
    }
}

impl fmt::Debug for Grammars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Grammars")
            .field("config", &self.0.config)
            .field("loaded", &self.0.loaded.lock().len())
            .finish()
    }
}

fn key(spec: &GrammarSpec) -> GrammarSpecKey {
    (
        spec.name.clone(),
        spec.source.clone(),
        (spec.link == Link::Dynamic).then(|| spec.symbol.clone()),
    )
}

fn supported_abi() -> RangeInclusive<usize> {
    tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION..=tree_sitter::LANGUAGE_VERSION
}

pub(crate) fn check_abi(language: &Language, what: &str) -> Result<(), GrammarError> {
    check_abi_within(language, what, supported_abi())
}

fn check_abi_within(
    language: &Language,
    what: &str,
    supported: RangeInclusive<usize>,
) -> Result<(), GrammarError> {
    let abi = language.abi_version();
    let (min, max) = (*supported.start(), *supported.end());
    if supported.contains(&abi) {
        Ok(())
    } else {
        Err(GrammarError::Abi {
            what: what.to_owned(),
            abi,
            min,
            max,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn the_windows_zip_prefers_its_own_trees_to_an_older_installation() {
        let parent = ned_platform::test_tools::Scratch::new("grammar-zip").expect("scratch prefix");
        let top = parent.join("New");
        fs::create_dir_all(parent.join(INSTALLED_TREES)).expect("an older installation");
        fs::create_dir_all(top.join(INSTALLED_TREES)).expect("a scratch zip");
        let roots = source_roots_for(Some(&top.join("ned-editor.exe")), None);
        assert_eq!(roots, [top.join(INSTALLED_TREES)]);
    }

    #[test]
    fn the_macos_bundle_keeps_its_trees_in_its_resources() {
        let app = std::env::temp_dir().join(format!("ned-grammar-app-{}/ned.app", std::process::id()));
        let trees = app.join("Contents/Resources").join(INSTALLED_TREES);
        fs::create_dir_all(&trees).expect("a scratch bundle");
        let roots = source_roots_for(Some(&app.join("Contents/MacOS/ned-editor")), None);
        fs::remove_dir_all(app.parent().expect("its directory")).expect("the scratch bundle goes");
        assert_eq!(roots, [trees]);
    }

    #[test]
    fn every_vendored_grammar_loads_from_the_static_core_without_a_cache() {
        let grammars = Grammars::new(GrammarConfig::new(None, Arc::new(dynamic::LocalRunner)));
        let vendored: Vec<_> = VENDORED_UPSTREAMS.iter().map(|&(name, ..)| name).collect();
        assert_eq!(builtin::names().collect::<Vec<_>>(), vendored);
        for name in vendored {
            let spec = GrammarSpec::new(name);
            assert_eq!(spec.link, Link::Static, "{name}");
            let grammar = grammars.load(&spec).expect("a built-in grammar");
            assert_eq!(grammar.origin(), &Origin::Static, "{name}");
        }
    }

    #[test]
    fn a_static_grammar_of_an_unsupported_abi_is_refused() {
        let grammars = Grammars::new(GrammarConfig::new(None, Arc::new(dynamic::LocalRunner)));
        let spec = GrammarSpec::new("c");
        let abi = builtin::language("c").expect("in the static core").abi_version();
        let refused = grammars
            .load_static_within(&spec, abi + 1..=abi + 2)
            .expect_err("an ABI outside the supported range");
        assert!(matches!(refused, GrammarError::Abi { .. }), "{refused:?}");
        assert!(grammars.0.loaded.lock().is_empty(), "nothing was loaded");
        assert!(grammars.load_static(&spec).is_ok(), "the real range runs it");
    }
}
