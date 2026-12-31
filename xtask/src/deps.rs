// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask deps` checks the dependency rules in the manifests, Rust sources and Clippy configs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use regex::Regex;
use toml::{Table, Value};

use crate::args::Args;
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::tree;
use crate::workspace::{self, CRATES, SAME_LAYER_EDGES};

/// Additional approved pins live under `[workspace.metadata.ned.approved-dependencies]`.
const PINNED_DEPENDENCIES: &[(&str, &str)] = &[
    ("mlua", "0.12.2"),
    ("tokio", "1.53.3"),
    ("tokio-util", "0.7.20"),
    ("futures-util", "0.3.34"),
    ("crossbeam-channel", "0.5.17"),
    ("arc-swap", "1.9.2"),
    ("parking_lot", "0.12.5"),
    ("rayon", "1.12.0"),
    ("libc", "0.2.190"),
    ("ropey", "1.6.1"),
    ("regex-cursor", "0.1.5"),
    ("regex", "1.13.1"),
    ("regex-automata", "0.4.18"),
    ("regex-syntax", "0.8.11"),
    ("memchr", "2.8.3"),
    ("fancy-regex", "0.19.2"),
    ("pcre2", "0.2.11"),
    ("grep-pcre2", "0.1.10"),
    ("ignore", "0.4.33"),
    ("globset", "0.4.20"),
    ("grep-searcher", "0.1.17"),
    ("grep-regex", "0.1.14"),
    ("grep-matcher", "0.1.9"),
    ("unicode-segmentation", "1.13.3"),
    ("unicode-width", "0.2.2"),
    ("encoding_rs", "0.8.42"),
    ("xxhash-rust", "0.8.19"),
    ("smallvec", "1.16.3"),
    ("slotmap", "1.1.1"),
    ("rustc-hash", "2.1.3"),
    ("tree-sitter", "0.27.1"),
    ("tree-sitter-language", "0.1.9"),
    ("streaming-iterator", "0.1.9"),
    ("libloading", "0.8.9"),
    ("gix", "0.89.0"),
    ("imara-diff", "0.2.0"),
    ("portable-pty", "0.9.0"),
    ("vte", "0.15.0"),
    ("winit", "0.30.13"),
    ("wgpu", "30.0.1"),
    ("pollster", "1.0.1"),
    ("bytemuck", "1.25.2"),
    ("raw-window-handle", "0.6.2"),
    ("swash", "0.2.10"),
    ("harfrust", "0.14.0"),
    ("fontconfig", "0.11.0"),
    ("yeslogic-fontconfig-sys", "6.0.1"),
    ("etagere", "0.3.0"),
    ("memmap2", "0.9.11"),
    ("smithay-clipboard", "0.7.2"),
    ("arboard", "3.6.1"),
    ("png", "0.18.1"),
    ("flate2", "1.1.10"),
    ("lsp-types", "0.97.0"),
    ("serde", "1.0.229"),
    ("serde_json", "1.0.154"),
    ("schemars", "1.2.3"),
    ("tokio-tungstenite", "0.30.0"),
    ("agent-client-protocol-schema", "1.26.1"),
    ("rmcp", "3.5.1"),
    ("getrandom", "0.4.3"),
    ("subtle", "2.6.1"),
    ("percent-encoding", "2.3.2"),
    ("notify-rust", "4.18.2"),
    ("process-wrap", "10.0.1"),
    ("trash", "5.2.9"),
    ("etcetera", "0.11.0"),
    ("toml", "1.1.8"),
    ("toml_edit", "0.25.17"),
    ("ec4rs", "1.2.0"),
    ("semver", "1.0.28"),
    ("tracing", "0.1.44"),
    ("tracing-subscriber", "0.3.23"),
    ("anyhow", "1.0.104"),
    ("thiserror", "2.0.21"),
    ("bitflags", "2.13.2"),
    ("proptest", "1.12.0"),
    ("dwrote", "0.11.5"),
    ("objc2-core-text", "0.3.2"),
];

const NATIVE_OWNERS: &[(&str, &str)] = &[
    ("mlua", "ned-lua"),
    ("pcre2", "ned-search"),
    ("grep-pcre2", "ned-search"),
    ("wgpu", "ned-render"),
    ("ned-vt-sys", "ned-vt"),
];

/// The crates that may enable `ned-platform/gui` (rule 4).
const GUI_CRATES: &[&str] = &["ned-platform", "ned-render", "ned-ui", "ned"];

const UI_STACK: &[(&str, &[&str])] = &[
    (
        "ned-render",
        &["ned-base", "ned-text", "ned-display", "ned-platform"],
    ),
    (
        "ned-ui",
        &[
            "ned-base",
            "ned-text",
            "ned-display",
            "ned-render",
            "ned-platform",
        ],
    ),
];

/// Only `ned-lua` may create the Lua VM.
const LUA_ONLY_BAN: &str = "mlua::Lua::new";

const EDITOR_CRATES: &[&str] = &["ned-core", "ned-lua"];

/// Keep the Zig build behind `ned-vt/ghostty`.
const NOT_DEFAULT: &str = "ned-vt-sys";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Normal,
    Dev,
    Build,
}

#[derive(Debug)]
struct Dep {
    /// The name the manifest declares it under: the package's, or its rename.
    key: String,
    package: String,
    kind: Kind,
    path: bool,
    workspace: bool,
    default_features: bool,
    features: Vec<String>,
}

#[derive(Debug)]
struct Member {
    name: String,
    dir: PathBuf,
    deps: Vec<Dep>,
    features: BTreeMap<String, Vec<String>>,
    target_cfgs: Vec<String>,
}

impl Member {
    fn internal(&self) -> impl Iterator<Item = &Dep> {
        self.deps.iter().filter(|d| d.path)
    }
}

pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    args.finish()?;
    Ok(report::problems("deps", &check(repo)?))
}

pub fn check(repo: &Repo) -> Result<Vec<String>> {
    let root = read_table(&repo.path("Cargo.toml"))?;
    let members = members(repo)?;
    let mut problems = Vec::new();
    crate_set(&members, &mut problems);
    default_members(repo, &root, &members, &mut problems);
    for member in &members {
        edges(member, &mut problems);
        externals(member, &root, &mut problems);
        gui_features(member, &mut problems);
    }
    engine_purity(&members, &mut problems);
    native_owners(&members, &mut problems);
    thin_client(repo, &members, &mut problems)?;
    pins(&root, &mut problems);
    for member in members
        .iter()
        .filter(|m| m.name != "ned-platform" && m.name != "xtask")
    {
        target_os(repo, member, &mut problems)?;
    }
    clippy_configs(repo, &mut problems)?;
    Ok(problems)
}

fn read_table(path: &Path) -> Result<Table> {
    let text = fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    text.parse()
        .with_context(|| format!("malformed {}", path.display()))
}

fn members(repo: &Repo) -> Result<Vec<Member>> {
    let mut members = Vec::new();
    let crates = repo.path("crates");
    let mut dirs: Vec<PathBuf> = tree::dir_entries(&crates)?
        .into_iter()
        .filter(|dir| dir.join("Cargo.toml").is_file())
        .collect();
    dirs.push(repo.path("xtask"));
    for dir in dirs {
        members.push(member(&dir)?);
    }
    Ok(members)
}

fn member(dir: &Path) -> Result<Member> {
    let manifest = dir.join("Cargo.toml");
    let table = read_table(&manifest)?;
    let name = table
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .with_context(|| format!("{} has no package name", manifest.display()))?
        .to_owned();
    let mut deps = Vec::new();
    collect_deps(&table, &mut deps);
    let mut target_cfgs = Vec::new();
    if let Some(targets) = table.get("target").and_then(Value::as_table) {
        for (cfg, section) in targets {
            target_cfgs.push(cfg.clone());
            if let Some(section) = section.as_table() {
                collect_deps(section, &mut deps);
            }
        }
    }
    let features = table
        .get("features")
        .and_then(Value::as_table)
        .map(|features| {
            features
                .iter()
                .map(|(name, list)| (name.clone(), string_list(list)))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    Ok(Member {
        name,
        dir: dir.to_path_buf(),
        deps,
        features,
        target_cfgs,
    })
}

fn collect_deps(table: &Table, deps: &mut Vec<Dep>) {
    for (key, kind) in [
        ("dependencies", Kind::Normal),
        ("dev-dependencies", Kind::Dev),
        ("build-dependencies", Kind::Build),
    ] {
        let Some(section) = table.get(key).and_then(Value::as_table) else {
            continue;
        };
        for (name, spec) in section {
            deps.push(dep(name, spec, kind));
        }
    }
}

fn dep(name: &str, spec: &Value, kind: Kind) -> Dep {
    let field = |key: &str| spec.as_table().and_then(|t| t.get(key));
    let flag = |key: &str| field(key).and_then(Value::as_bool);
    Dep {
        key: name.to_owned(),
        package: field("package")
            .and_then(Value::as_str)
            .unwrap_or(name)
            .to_owned(),
        kind,
        path: field("path").is_some(),
        workspace: flag("workspace") == Some(true),
        default_features: flag("default-features")
            .or_else(|| flag("default_features"))
            .unwrap_or(true),
        features: field("features").map(string_list).unwrap_or_default(),
    }
}

fn string_list(value: &Value) -> Vec<String> {
    value.as_array().map_or_else(Vec::new, |items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

fn crate_set(members: &[Member], problems: &mut Vec<String>) {
    for info in CRATES {
        if !members.iter().any(|m| m.name == info.name) {
            problems.push(format!(
                "crate {} listed in `xtask/src/workspace.rs` is missing",
                info.name
            ));
        }
    }
    for member in members.iter().filter(|m| m.name != "xtask") {
        if workspace::find(&member.name).is_none() {
            problems.push(format!(
                "crate {} is not in `xtask/src/workspace.rs`",
                member.name
            ));
        }
        if member.dir.file_name().and_then(|n| n.to_str()) != Some(member.name.as_str()) {
            problems.push(format!("crate {} lives in {}", member.name, member.dir.display()));
        }
    }
}

/// Match the fast shard so `cargo tree` covers the same packages without `--workspace`.
fn default_members(repo: &Repo, root: &Table, members: &[Member], problems: &mut Vec<String>) {
    let listed: BTreeSet<String> = root
        .get("workspace")
        .and_then(|w| w.get("default-members"))
        .map(string_list)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let expected: BTreeSet<String> = members
        .iter()
        .filter(|m| m.name != NOT_DEFAULT)
        .filter_map(|m| m.dir.strip_prefix(&repo.root).ok().map(tree::slash_path))
        .collect();
    for missing in expected.difference(&listed) {
        problems.push(format!(
            "[workspace] default-members lacks {missing}; it holds every member but {NOT_DEFAULT}"
        ));
    }
    for extra in listed.difference(&expected) {
        problems.push(format!(
            "[workspace] default-members holds {extra}; it holds every member but {NOT_DEFAULT}"
        ));
    }
}

fn edges(member: &Member, problems: &mut Vec<String>) {
    for dep in member
        .deps
        .iter()
        .filter(|d| workspace::find(&d.package).is_some())
    {
        if !dep.path || dep.workspace {
            problems.push(format!(
                "{} -> {}: declare intra-workspace edges as path dependencies (rule 7)",
                member.name, dep.package
            ));
        }
        if dep.default_features {
            problems.push(format!(
                "{} -> {}: needs `default-features = false` (rule 7)",
                member.name, dep.package
            ));
        }
    }
    if member.name == "xtask" {
        for dep in member.internal() {
            if dep.package != "ned-platform" || !dep.features.is_empty() {
                problems.push(format!(
                    "xtask -> {}: xtask uses only ned-platform, without features",
                    dep.package
                ));
            }
        }
        return;
    }
    let Some(info) = workspace::find(&member.name) else {
        return;
    };
    for dep in member.internal().filter(|d| d.kind != Kind::Dev) {
        let Some(target) = workspace::find(&dep.package) else {
            continue;
        };
        let same_layer_ok = SAME_LAYER_EDGES.contains(&(info.name, target.name));
        if target.layer > info.layer || (target.layer == info.layer && !same_layer_ok) {
            problems.push(format!(
                "{} (L{}) -> {} (L{}): edges go down the layers or along an allowed same-layer edge (rule 1)",
                info.name, info.layer, target.name, target.layer
            ));
        }
    }
    if let Some((_, allowed)) = UI_STACK.iter().find(|(name, _)| *name == member.name) {
        for dep in member.internal().filter(|d| d.kind != Kind::Dev) {
            if !allowed.contains(&dep.package.as_str()) {
                problems.push(format!(
                    "{} -> {}: the UI stack stays off the editor (rule 3)",
                    member.name, dep.package
                ));
            }
        }
    }
}

fn externals(member: &Member, root: &Table, problems: &mut Vec<String>) {
    let pinned = workspace_deps(root);
    for dep in member.deps.iter().filter(|d| !d.path) {
        if workspace::find(&dep.package).is_some() {
            continue;
        }
        if !dep.workspace {
            problems.push(format!(
                "{} -> {}: inherit external dependencies with `workspace = true` (rule 6)",
                member.name, dep.package
            ));
        } else if !pinned.contains_key(&dep.package) {
            problems.push(format!(
                "{} -> {}: not in [workspace.dependencies] (rule 6)",
                member.name, dep.package
            ));
        }
    }
}

fn gui_features(member: &Member, problems: &mut Vec<String>) {
    if GUI_CRATES.contains(&member.name.as_str()) {
        return;
    }
    let is_gui = |feature: &str| feature == "gui";
    for dep in member.internal().filter(|d| d.package == "ned-platform") {
        if dep.features.iter().any(|f| is_gui(f)) {
            problems.push(format!(
                "{} enables ned-platform's GUI half (rule 4)",
                member.name
            ));
        }
    }
    // A feature forwards to ned-platform through the name the manifest gives it, which a rename changes.
    let keys: BTreeSet<&str> = member
        .deps
        .iter()
        .filter(|d| d.package == "ned-platform")
        .map(|d| d.key.as_str())
        .chain(["ned-platform"])
        .collect();
    for (feature, enables) in &member.features {
        for enabled in enables {
            let forwarded = enabled.split_once('/').and_then(|(key, feature)| {
                keys.contains(key.strip_suffix('?').unwrap_or(key))
                    .then_some(feature)
            });
            if forwarded.is_some_and(is_gui) {
                problems.push(format!(
                    "{}: feature `{feature}` enables `{enabled}` (rule 4)",
                    member.name
                ));
            }
        }
    }
}

/// The layer rule exempts dev-dependencies, but engine tests must still stay free
/// of editor crates, even indirectly.
fn engine_purity(members: &[Member], problems: &mut Vec<String>) {
    let engines = members
        .iter()
        .filter(|m| workspace::find(&m.name).is_some_and(|c| c.layer <= 2));
    for member in engines {
        for dep in member.internal().filter(|d| d.kind == Kind::Dev) {
            let linked = closure(members, &dep.package);
            let editor = EDITOR_CRATES
                .iter()
                .find(|e| **e == dep.package)
                .or_else(|| EDITOR_CRATES.iter().find(|e| linked.contains(**e)));
            if let Some(editor) = editor {
                problems.push(format!(
                    "{} -> {} (dev): the engines never link {editor}, not even in their tests (rule 2)",
                    member.name, dep.package
                ));
            }
        }
    }
}

/// `name` and every member it reaches through normal dependencies.
fn closure(members: &[Member], name: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::from([name.to_owned()]);
    let mut queue = vec![name.to_owned()];
    while let Some(current) = queue.pop() {
        let Some(member) = members.iter().find(|m| m.name == current) else {
            continue;
        };
        for dep in member.internal().filter(|d| d.kind == Kind::Normal) {
            if seen.insert(dep.package.clone()) {
                queue.push(dep.package.clone());
            }
        }
    }
    seen
}

fn native_owners(members: &[Member], problems: &mut Vec<String>) {
    for member in members {
        for dep in &member.deps {
            if let Some((_, owner)) = NATIVE_OWNERS.iter().find(|(native, _)| *native == dep.package)
                && member.name != *owner
            {
                problems.push(format!(
                    "{} -> {}: only {owner} may depend on it (rules 2 and 5)",
                    member.name, dep.package
                ));
            }
        }
    }
}

fn thin_client(repo: &Repo, members: &[Member], problems: &mut Vec<String>) -> Result<()> {
    for name in closure(members, "ned-cli").iter().filter(|n| *n != "ned-cli") {
        let Some(info) = workspace::find(name) else {
            continue;
        };
        if info.layer >= 3 || matches!(info.name, "ned-render" | "ned-ui") {
            problems.push(format!(
                "ned-cli links {name}; the thin client links no editor or GUI crate (rule 4)"
            ));
        }
    }
    // The binary shares a manifest with the editor, so check its entire entry point too.
    let dir = repo.path("crates/ned");
    let manifest = read_table(&dir.join("Cargo.toml"))?;
    let path = manifest
        .get("bin")
        .and_then(Value::as_array)
        .and_then(|bins| {
            bins.iter()
                .find(|bin| bin.get("name").and_then(Value::as_str) == Some("ned"))
        })
        .and_then(|bin| bin.get("path"))
        .and_then(Value::as_str)
        .context("crates/ned/Cargo.toml must name the ned binary's entry point (rule 4)")?;
    let source = fs::read_to_string(dir.join(path))?;
    let code = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"));
    let main = "fn main() -> std::process::ExitCode { ned_cli::main() }";
    if !code.flat_map(str::split_whitespace).eq(main.split_whitespace()) {
        problems.push(format!(
            "crates/ned/{path}: main must only call ned_cli::main() (rule 4)"
        ));
    }
    Ok(())
}

fn pins(root: &Table, problems: &mut Vec<String>) {
    let approved = root
        .get("workspace")
        .and_then(|w| w.get("metadata"))
        .and_then(|m| m.get("ned"))
        .and_then(|n| n.get("approved-dependencies"))
        .and_then(Value::as_table);
    for (name, spec) in workspace_deps(root) {
        let version = spec
            .as_str()
            .or_else(|| spec.get("version").and_then(Value::as_str));
        let expected = PINNED_DEPENDENCIES
            .iter()
            .find(|(pinned, _)| *pinned == name)
            .map(|(_, version)| *version)
            .or_else(|| approved.and_then(|a| a.get(&name)).and_then(Value::as_str));
        let Some(expected) = expected else {
            problems.push(format!(
                "[workspace.dependencies] {name}: neither in xtask's PINNED_DEPENDENCIES nor in \
                 [workspace.metadata.ned.approved-dependencies] (rule 6)"
            ));
            continue;
        };
        let pinned = format!("={expected}");
        if version != Some(pinned.as_str()) {
            problems.push(format!(
                "[workspace.dependencies] {name}: pin `{pinned}` exactly, not {} (rule 6)",
                version.map_or_else(|| "no version".to_owned(), |v| format!("`{v}`"))
            ));
        }
    }
    let lua_features = workspace_deps(root)
        .get("mlua")
        .and_then(|mlua| mlua.get("features"))
        .map(string_list)
        .unwrap_or_default();
    for feature in lua_features.iter().filter(|f| f.starts_with("lua")) {
        problems.push(format!(
            "[workspace.dependencies] mlua enables `{feature}`; the entry names no Lua version, ned-lua \
             chooses the backend"
        ));
    }
}

fn workspace_deps(root: &Table) -> BTreeMap<String, &Value> {
    root.get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(Value::as_table)
        .map(|t| t.iter().map(|(k, v)| (k.clone(), v)).collect())
        .unwrap_or_default()
}

/// Rule 5: OS conditions only in `ned-platform` (manifest target tables and `cfg`s in the sources).
fn target_os(repo: &Repo, member: &Member, problems: &mut Vec<String>) -> Result<()> {
    let os_word = Regex::new(r"\b(target_os|target_family|unix|windows)\b")?;
    for cfg in &member.target_cfgs {
        if os_word.is_match(cfg) {
            problems.push(format!(
                "{}: target table `{cfg}`; OS conditions belong in ned-platform",
                member.name
            ));
        }
    }
    let mut files = Vec::new();
    for sources in ["src", "tests", "benches", "examples"] {
        rust_files(&member.dir.join(sources), &mut files)?;
    }
    files.push(member.dir.join("build.rs"));
    for file in files.iter().filter(|f| f.is_file()) {
        let source = fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?;
        for condition in cfg_conditions(&source) {
            if os_word.is_match(condition) {
                problems.push(format!(
                    "{}: `cfg({condition})`; OS conditions belong in ned-platform (rule 5)",
                    repo.display_path(file)
                ));
            }
        }
    }
    Ok(())
}

fn cfg_conditions(source: &str) -> Vec<&str> {
    let mut conditions = Vec::new();
    for prefix in ["cfg(", "cfg!(", "cfg_attr("] {
        let mut from = 0;
        while let Some(at) = source[from..].find(prefix) {
            let start = from + at + prefix.len();
            let mut depth = 1usize;
            let mut end = start;
            for (offset, c) in source[start..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    end = start + offset;
                    break;
                }
            }
            conditions.push(&source[start..end.max(start)]);
            from = start;
        }
    }
    conditions
}

fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for path in tree::dir_entries(dir)? {
        if tree::is_dir(&path)? {
            rust_files(&path, files)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            files.push(path);
        }
    }
    Ok(())
}

fn clippy_bans(path: &Path) -> Result<BTreeSet<String>> {
    let table = read_table(path)?;
    let mut bans = BTreeSet::new();
    for key in ["disallowed-methods", "disallowed-types"] {
        for entry in table.get(key).and_then(Value::as_array).into_iter().flatten() {
            if let Some(path) = entry
                .get("path")
                .and_then(Value::as_str)
                .or_else(|| entry.as_str())
            {
                bans.insert(path.to_owned());
            }
        }
    }
    Ok(bans)
}

/// Crate-level `clippy.toml` files replace the root's `.clippy.toml`, so they must repeat its bans.
fn clippy_configs(repo: &Repo, problems: &mut Vec<String>) -> Result<()> {
    let workspace_bans = clippy_bans(&repo.path(".clippy.toml"))?;
    let reference = clippy_bans(&repo.path("crates/ned-core/clippy.toml")).ok();
    for info in CRATES {
        let path = repo.path(&format!("crates/{}/clippy.toml", info.name));
        if !path.is_file() {
            if info.core_thread {
                problems.push(format!(
                    "{} runs on the core or UI thread but has no clippy.toml banning blocking calls",
                    info.name
                ));
            }
            continue;
        }
        let exempt = |ban: &String| info.name == "ned-lua" && ban == LUA_ONLY_BAN;
        let bans = clippy_bans(&path)?;
        for missing in workspace_bans.difference(&bans).filter(|b| !exempt(b)) {
            problems.push(format!(
                "crates/{}/clippy.toml drops the workspace ban on `{missing}`",
                info.name
            ));
        }
        if let (true, Some(reference)) = (info.core_thread, &reference) {
            for missing in reference.difference(&bans).filter(|b| !exempt(b)) {
                problems.push(format!(
                    "crates/{}/clippy.toml misses the core-thread ban on `{missing}`",
                    info.name
                ));
            }
        }
    }
    Ok(())
}
