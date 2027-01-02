// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Builds the static tree-sitter grammars and embeds language data.
//! Reuse C archives so query edits don't recompile the grammars.

#![expect(
    clippy::expect_used,
    reason = "a build script stops at the first failure, and cargo shows its message"
)]

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Keep in sync with the `extern` declarations in `src/grammar/builtin.rs`.
const STATIC_CORE: &[(&str, &str)] = &[
    ("bash", "bash"),
    ("c", "c"),
    ("cmake", "cmake"),
    ("comment", "comment"),
    ("cpp", "cpp"),
    ("diff", "diff"),
    ("gitcommit", "gitcommit"),
    ("glsl", "glsl"),
    ("go", "go"),
    ("hlsl", "hlsl"),
    ("json", "json"),
    ("lua", "lua"),
    ("markdown", "markdown/tree-sitter-markdown"),
    ("markdown_inline", "markdown/tree-sitter-markdown-inline"),
    ("python", "python"),
    ("regex", "regex"),
    ("rust", "rust"),
    ("slang", "slang"),
    ("toml", "toml"),
    ("yaml", "yaml"),
    ("zig", "zig"),
];

/// Bumped whenever the way grammars are compiled changes, so no stamp of an older build matches.
const BUILD_FORMAT: &str = "ned-static-grammar-3";

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let target = env::var("TARGET").expect("cargo sets TARGET");
    let root = manifest.join("../..");

    let vendor = root.join("vendor/grammars");
    println!("cargo:rerun-if-changed={}", vendor.display());
    embed_upstreams(&vendor, &out.join("upstreams.rs"));
    let settings = settings(&target);
    println!("cargo:rustc-link-search=native={}", out.display());
    for (name, dir) in STATIC_CORE {
        compile_grammar(name, &vendor.join(dir), &out, &target, &settings);
    }

    let languages = root.join("runtime/languages");
    embed_queries(&root.join("runtime/queries"), &languages, &out.join("queries.rs"));
    embed_flat(&languages, "toml", &out.join("languages.rs"));
    embed_packs(&languages, &out.join("packs.rs"));

    // The background build of dynamic grammars compiles for the target this crate is built for.
    println!("cargo:rustc-env=NED_LANG_TARGET={target}");
}

/// Cargo installations can outlive the source tree that records the URLs and revisions.
fn embed_upstreams(vendor: &Path, out: &Path) {
    let mut entries = Vec::new();
    for entry in fs::read_dir(vendor).expect("the vendored grammars") {
        let provenance = entry.expect("a grammar tree").path().join("PROVENANCE.toml");
        if !provenance.is_file() {
            continue;
        }
        let record: toml::Table = fs::read_to_string(provenance)
            .expect("readable provenance")
            .parse()
            .expect("TOML provenance");
        let url = record["upstream"].as_str().expect("an upstream URL");
        let rev = record["rev"].as_str().expect("a pinned revision");
        for grammar in record["grammar"].as_array().expect("grammar records") {
            let name = grammar["name"].as_str().expect("a grammar name");
            let path = grammar["dir"].as_str().expect("a grammar directory");
            entries.push((name.to_owned(), url.to_owned(), path.to_owned(), rev.to_owned()));
        }
    }
    entries.sort();
    fs::write(out, format!("&{entries:?}")).expect("OUT_DIR is writable");
}

/// Include the environment variables `cc` reads in the build stamp.
fn settings(target: &str) -> String {
    let underscored = target.replace('-', "_");
    let mut settings = format!("{BUILD_FORMAT}\n{target}\n");
    for base in ["CC", "CFLAGS", "AR", "ARFLAGS", "CRATE_CC_NO_DEFAULTS"] {
        for var in [
            base.to_owned(),
            format!("{base}_{target}"),
            format!("{base}_{underscored}"),
            format!("TARGET_{base}"),
        ] {
            println!("cargo:rerun-if-env-changed={var}");
            let value = env::var(&var).unwrap_or_default();
            writeln!(settings, "{var}={value}").expect("writing to a String");
        }
    }
    settings
}

/// Each grammar needs its own `tree_sitter/parser.h` because the headers differ across ABIs.
/// Always build C++ scanners through `cc` so it links the C++ runtime.
fn compile_grammar(name: &str, dir: &Path, out: &Path, target: &str, settings: &str) {
    let src = dir.join("src");
    let parser = src.join("parser.c");
    assert!(parser.is_file(), "{} is missing", parser.display());
    let library = format!("ned-grammar-{name}");
    let archive = if target.contains("msvc") {
        out.join(format!("{library}.lib"))
    } else {
        out.join(format!("lib{library}.a"))
    };
    let stamp_file = out.join(format!("{library}.stamp"));
    let stamp = stamp(&src, settings);
    let fresh = archive.is_file() && fs::read_to_string(&stamp_file).is_ok_and(|old| old == stamp);
    if !fresh {
        let mut c = build(&src, target);
        c.cargo_metadata(false).std("c11").file(&parser);
        let scanner = src.join("scanner.c");
        if scanner.is_file() {
            c.file(&scanner);
        }
        c.compile(&library);
        fs::write(&stamp_file, &stamp).expect("OUT_DIR is writable");
    }
    println!("cargo:rustc-link-lib=static={library}");

    let scanner_cc = src.join("scanner.cc");
    if scanner_cc.is_file() {
        build(&src, target)
            .cpp(true)
            .std("c++14")
            .file(&scanner_cc)
            .compile(&format!("{library}-scanner"));
    }
}

fn build(src: &Path, target: &str) -> cc::Build {
    let mut b = cc::Build::new();
    b.include(src)
        // Like other dependencies, grammars stay optimised in dev builds.
        .opt_level(2)
        .debug(false)
        .warnings(false)
        .cargo_warnings(false)
        // Strict aliasing at `-O2` miscompiles the scanners' `tree_sitter/array.h` casts.
        .flag_if_supported("-fno-strict-aliasing");
    if target.contains("msvc") {
        // MSVC otherwise encodes node names in the local code page, which can make
        // tree-sitter panic when it reads them as UTF-8.
        b.flag_if_supported("/utf-8");
    }
    b
}

fn stamp(src: &Path, settings: &str) -> String {
    let mut files = Vec::new();
    list(src, &mut files);
    files.sort();
    let mut stamp = settings.to_owned();
    for file in files {
        let meta = fs::metadata(&file).expect("a listed source exists");
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        writeln!(stamp, "{} {} {modified}", file.display(), meta.len()).expect("writing to a String");
    }
    stamp
}

fn list(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("the grammar directory is readable") {
        let path = entry.expect("the grammar directory is readable").path();
        if path.is_dir() {
            list(&path, files);
        } else {
            files.push(path);
        }
    }
}

/// Pack query paths must match `ned_lang::pack::PACK_QUERIES`.
fn embed_queries(queries: &Path, packs: &Path, out: &Path) {
    println!("cargo:rerun-if-changed={}", queries.display());
    println!("cargo:rerun-if-changed={}", packs.display());
    let mut files = Vec::new();
    collect(queries, queries, "scm", &mut files);
    for entry in fs::read_dir(packs).expect("the runtime directory is readable") {
        let pack = entry.expect("the runtime directory is readable").path();
        let own = pack.join("queries");
        if !own.is_dir() {
            continue;
        }
        let name = pack
            .file_name()
            .expect("a pack directory has a name")
            .to_string_lossy()
            .into_owned();
        let mut found = Vec::new();
        collect(&own, &own, "scm", &mut found);
        files.extend(
            found
                .into_iter()
                .map(|(kind, file)| (format!("pack/{name}/{kind}"), file)),
        );
    }
    write_table(files, out);
}

fn embed_flat(dir: &Path, extension: &str, out: &Path) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).expect("the runtime directory is readable") {
        let path = entry.expect("the runtime directory is readable").path();
        if path.is_file() && path.extension().is_some_and(|e| e == extension) {
            let name = path
                .file_name()
                .expect("a listed file has a name")
                .to_string_lossy()
                .into_owned();
            files.push((name, path));
        }
    }
    write_table(files, out);
}

/// Read startup keys here so the editor can defer parsing each manifest until first use.
fn embed_packs(dir: &Path, out: &Path) {
    let mut packs = Vec::new();
    for entry in fs::read_dir(dir).expect("the runtime directory is readable") {
        let path = entry.expect("the runtime directory is readable").path();
        let manifest = path.join("language.toml");
        if path.is_dir() && manifest.is_file() {
            let name = path
                .file_name()
                .expect("a pack directory has a name")
                .to_string_lossy()
                .into_owned();
            packs.push((name, manifest, path.join("indent.lua")));
        }
    }
    packs.sort();
    let mut table = String::from("[\n");
    for (name, manifest, indent) in &packs {
        let manifest = manifest.canonicalize().expect("a listed pack manifest exists");
        let indent = match indent.canonicalize() {
            Ok(indent) => format!("Some(include_str!({:?}))", indent.display()),
            Err(_) => "None".to_owned(),
        };
        let head = head_fields(&manifest);
        writeln!(
            table,
            "    Builtin {{ name: {name:?}, manifest: include_str!({:?}), indent: {indent}, {head} }},",
            manifest.display()
        )
        .expect("writing to a String");
    }
    table.push_str("]\n");
    fs::write(out, table).expect("OUT_DIR is writable");
}

fn head_fields(file: &Path) -> String {
    let text = fs::read_to_string(file).expect("a pack manifest is readable");
    let manifest: toml::Table = text.parse().unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    let bad = |key: &str, what: &str| -> ! { panic!("{}: `{key}` must be {what}", file.display()) };
    if manifest.contains_key("sniff") {
        panic!(
            "{}: a pack has no content rules (`[sniff]`): the editor detects a pack's files before it reads \
             the rest of its manifest",
            file.display()
        );
    }
    let section = |key: &str| match manifest.get(key) {
        None => toml::Table::new(),
        Some(toml::Value::Table(table)) => table.clone(),
        Some(_) => bad(key, "a table"),
    };
    let string = |table: &toml::Table, key: &str| match table.get(key) {
        None => "None".to_owned(),
        Some(toml::Value::String(s)) => format!("Some({s:?})"),
        Some(_) => bad(key, "a string"),
    };
    let strings = |key: &str| match manifest.get(key) {
        None => "&[]".to_owned(),
        Some(toml::Value::Array(items)) => {
            let items: Vec<String> = items
                .iter()
                .map(|item| match item {
                    toml::Value::String(s) => format!("{s:?}"),
                    _ => bad(key, "a list of strings"),
                })
                .collect();
            format!("&[{}]", items.join(", "))
        }
        Some(_) => bad(key, "a list of strings"),
    };
    let boolean = |table: &toml::Table, key: &str| match table.get(key) {
        None => "None".to_owned(),
        Some(toml::Value::Boolean(b)) => format!("Some({b})"),
        Some(_) => bad(key, "true or false"),
    };
    let number = |table: &toml::Table, key: &str| match table.get(key) {
        None => "None".to_owned(),
        Some(toml::Value::Integer(n)) if u32::try_from(*n).is_ok() => format!("Some({n})"),
        Some(_) => bad(key, "a number of columns"),
    };
    let mode = section("mode");
    let parent = match mode.get("parent") {
        None => "Parent::Code",
        Some(toml::Value::String(p)) if p == "code" => "Parent::Code",
        Some(toml::Value::String(p)) if p == "text" => "Parent::Text",
        Some(toml::Value::String(p)) if p == "plain" => "Parent::Plain",
        Some(_) => bad("parent", "\"code\", \"text\" or \"plain\""),
    };
    let indent = section("indent");
    let fetched = section("grammar").contains_key("git");
    format!(
        "display_name: {}, files: {}, interpreters: {}, first_line: {}, injection: {}, injectable: {}, \
         mode: {}, parent: {parent}, fetched: {fetched}, offset: {}, tab_width: {}, use_tabs: {}",
        string(&manifest, "display_name"),
        strings("files"),
        strings("interpreters"),
        string(&manifest, "first_line"),
        string(&manifest, "injection"),
        boolean(&manifest, "injectable"),
        string(&mode, "name"),
        number(&indent, "offset"),
        number(&indent, "tab_width"),
        boolean(&indent, "use_tabs"),
    )
}

fn write_table(mut files: Vec<(String, PathBuf)>, out: &Path) {
    files.sort();
    let mut table = String::from("&[\n");
    for (name, path) in files {
        let path = path.canonicalize().expect("a listed runtime file exists");
        writeln!(table, "    ({name:?}, include_str!({:?})),", path.display()).expect("writing to a String");
    }
    table.push_str("]\n");
    fs::write(out, table).expect("OUT_DIR is writable");
}

fn collect(root: &Path, dir: &Path, extension: &str, files: &mut Vec<(String, PathBuf)>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("the runtime directory is readable").path();
        if path.is_dir() {
            collect(root, &path, extension, files);
        } else if path.extension().is_some_and(|e| e == extension) {
            let relative = path
                .strip_prefix(root)
                .expect("entries lie below the root")
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            files.push((relative, path));
        }
    }
}
