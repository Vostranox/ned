// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep grammar libraries mapped for the process lifetime. Workers run their scanners,
//! and trees waiting for `ned-reaper` still reference their parse tables.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use libloading::Library;
use parking_lot::Mutex;
use tree_sitter::Language;
use tree_sitter_language::LanguageFn;

use super::GrammarError;

/// The signature of a grammar's `tree_sitter_<name>` function: `const TSLanguage *(void)`.
type GrammarFn = unsafe extern "C" fn() -> *const ();

static LIBRARIES: LazyLock<Mutex<HashMap<PathBuf, &'static Library>>> = LazyLock::new(Mutex::default);

/// Blocking file I/O (`dlopen`): run it on the CPU pool, never on the core.
pub(crate) fn language(path: &Path, symbol: &str) -> Result<Language, GrammarError> {
    let library = open(path)?;
    let function = grammar_fn(library, path, symbol)?;
    // SAFETY: the trusted grammar must return a non-null pointer to a valid static
    // TSLanguage from the selected function. Its library stays mapped for the process.
    #[allow(unsafe_code, reason = "LanguageFn::from_raw")]
    let language = Language::new(unsafe { LanguageFn::from_raw(function) });
    super::check_abi(&language, &path.display().to_string())?;
    Ok(language)
}

pub fn loaded() -> Vec<PathBuf> {
    LIBRARIES.lock().keys().cloned().collect()
}

fn open(path: &Path) -> Result<&'static Library, GrammarError> {
    let mut libraries = LIBRARIES.lock();
    if let Some(library) = libraries.get(path) {
        return Ok(library);
    }
    // SAFETY: opening a library runs its initialisers, which can do anything. Grammar libraries are
    // tree-sitter grammars that `grammar::dynamic` built from the vendored, pinned sources or from a
    // grammar tree the configuration names, or prebuilt libraries the configuration names: code the
    // user chose to trust, as they trust the sources ned is built from. Opening them runs nothing else.
    #[allow(unsafe_code, reason = "loading the grammar library")]
    let library = unsafe { Library::new(path) }.map_err(|e| GrammarError::Load {
        path: path.to_owned(),
        message: e.to_string(),
    })?;
    let library: &'static Library = Box::leak(Box::new(library));
    libraries.insert(path.to_owned(), library);
    Ok(library)
}

fn grammar_fn(library: &'static Library, path: &Path, symbol: &str) -> Result<GrammarFn, GrammarError> {
    // SAFETY: we trust the pack or configuration to select a function with exactly
    // the GrammarFn signature, including for custom symbols. Lookup cannot check its type.
    // The library stays mapped for the lifetime of the copied function pointer.
    #[allow(unsafe_code, reason = "looking up the grammar's C entry point")]
    let found = unsafe { library.get::<GrammarFn>(symbol.as_bytes()) };
    found.map(|f| *f).map_err(|e| GrammarError::Load {
        path: path.to_owned(),
        message: format!("no grammar function {symbol}: {e}"),
    })
}
