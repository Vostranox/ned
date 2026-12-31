// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Check the module tree against `xtask/data/modules.txt`. `--write` only creates missing files.
//! Crates supply their own build scripts, even when the listing includes `build.rs`.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::args::Args;
use crate::license;
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::workspace::{self, CrateInfo};

const MODULES: &str = include_str!("../data/modules.txt");

/// The registry is written by hand and gets no registration hook.
const REGISTRY_CRATE: &str = "ned-core";
const REGISTRY_MODULE: &str = "registry";

/// `perf_counter` stays unconditional because xtask uses it without features.
const PLATFORM_CFGS: &[(&str, &str)] = &[
    ("desktop_windows", "windows"),
    ("dirs", r#"feature = "sys""#),
    ("thread_signal", r#"feature = "sys""#),
    ("trash", r#"feature = "sys""#),
    ("notify", r#"feature = "sys""#),
    ("fs", r#"feature = "sys""#),
    ("watch", r#"feature = "sys""#),
    ("proc", r#"feature = "sys""#),
    ("pty", r#"feature = "sys""#),
    ("ipc", r#"feature = "sys""#),
    ("env", r#"feature = "sys""#),
    ("remote", r#"feature = "sys""#),
    ("audit", r#"feature = "test-hooks""#),
    ("gui", r#"feature = "gui""#),
    ("fonts", r#"feature = "gui""#),
    ("watch::linux", r#"target_os = "linux""#),
    ("watch::macos", r#"target_os = "macos""#),
    ("watch::windows", "windows"),
    ("proc::inspect_linux", r#"target_os = "linux""#),
    ("proc::inspect_macos", r#"target_os = "macos""#),
    ("proc::inspect_windows", "windows"),
    ("pty::actor_unix", "unix"),
    ("pty::actor_windows", "windows"),
    ("ipc::unix", "unix"),
    ("ipc::windows", "windows"),
    ("fonts::fontconfig", r#"all(unix, not(target_os = "macos"))"#),
    ("fonts::coretext", r#"target_os = "macos""#),
    ("fonts::directwrite", "windows"),
    ("gui::macos", r#"target_os = "macos""#),
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    Root { main: bool },
    Module { path: Vec<String>, dir: bool },
    Bin { name: String },
    Asset { file: String },
}

impl Item {
    fn file(&self) -> String {
        match self {
            Item::Root { main: true } => "src/main.rs".to_owned(),
            Item::Root { main: false } => "src/lib.rs".to_owned(),
            Item::Module { path, dir: true } => format!("src/{}/mod.rs", path.join("/")),
            Item::Module { path, dir: false } => format!("src/{}.rs", path.join("/")),
            Item::Bin { name } => format!("src/bin/{name}.rs"),
            Item::Asset { file } => file.clone(),
        }
    }

    /// A module listed without children may become a directory module when it gains children.
    fn is_in(&self, krate: &Path) -> bool {
        match self {
            Item::Module { path, dir: false } => {
                krate.join(self.file()).is_file()
                    || krate.join(format!("src/{}/mod.rs", path.join("/"))).is_file()
            }
            _ => krate.join(self.file()).is_file(),
        }
    }
}

#[derive(Debug)]
struct CrateTree {
    name: String,
    items: Vec<Item>,
}

impl CrateTree {
    fn modules(&self) -> impl Iterator<Item = &[String]> {
        self.items.iter().filter_map(|item| match item {
            Item::Module { path, .. } => Some(path.as_slice()),
            _ => None,
        })
    }

    fn is_dir_module(&self, path: &[String]) -> bool {
        self.items
            .iter()
            .any(|item| matches!(item, Item::Module { path: p, dir: true } if p == path))
    }

    /// Match rustfmt's order for `mod` declarations.
    fn children(&self, parent: &[String]) -> Vec<&str> {
        let mut children: Vec<&str> = self
            .modules()
            .filter(|path| path.len() == parent.len() + 1 && path.starts_with(parent))
            .map(|path| path[parent.len()].as_str())
            .collect();
        children.sort_unstable();
        children
    }

    fn is_binary(&self) -> bool {
        self.items.contains(&Item::Root { main: true })
    }

    fn parent_file(&self, path: &[String]) -> String {
        let parent = &path[..path.len() - 1];
        let item = if parent.is_empty() {
            Item::Root {
                main: self.is_binary(),
            }
        } else {
            Item::Module {
                path: parent.to_vec(),
                dir: true,
            }
        };
        item.file()
    }
}

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let write = args.flag("write");
    let check_only = args.flag("check");
    args.finish()?;
    if write && check_only {
        return Err(report::usage("give either --write or --check"));
    }
    if write {
        let created = write_missing(repo)?;
        println!("skeleton: created {created} file(s)");
    }
    Ok(report::problems("skeleton", &check(repo)?))
}

pub fn check(repo: &Repo) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    for tree in parse(MODULES)? {
        let crate_file = |file: &str| repo.path(&format!("crates/{}/{file}", tree.name));
        let krate = repo.path(&format!("crates/{}", tree.name));
        for item in &tree.items {
            if !item.is_in(&krate) {
                problems.push(format!("missing crates/{}/{}", tree.name, item.file()));
            }
        }
        for path in tree.modules() {
            let parent = tree.parent_file(path);
            // A missing parent is reported with the missing files above.
            let file = crate_file(&parent);
            let Some(source) = crate::tree::read_optional(&file)? else {
                continue;
            };
            let source =
                String::from_utf8(source).with_context(|| format!("{} is not UTF-8", file.display()))?;
            let name = &path[path.len() - 1];
            if !declares(&source, name) {
                problems.push(format!(
                    "crates/{}/{parent} does not declare `mod {name}`",
                    tree.name
                ));
            }
        }
        problems.extend(unlisted_files(&krate, &tree)?);
    }
    Ok(problems)
}

/// A listed leaf may split into unlisted submodules (`self_named_module_files`).
fn unlisted_files(krate: &Path, tree: &CrateTree) -> Result<Vec<String>> {
    let src = krate.join("src");
    let leaves: Vec<&[String]> = tree
        .modules()
        .filter(|path| tree.children(path).is_empty())
        .collect();
    let mut problems = Vec::new();
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))?;
        for entry in entries {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Ok(relative) = path.strip_prefix(&src) else {
                continue;
            };
            let relative = crate::tree::slash_path(relative);
            let Some(text) = relative.strip_suffix(".rs") else {
                continue;
            };
            let segments: Vec<String> = text
                .split('/')
                .filter(|s| *s != "mod")
                .map(str::to_owned)
                .collect();
            let root = matches!(segments.as_slice(), [only] if only == "lib" || only == "main");
            let binary = segments.first().is_some_and(|s| s == "bin");
            let listed = tree.modules().any(|m| m == segments.as_slice())
                || leaves.iter().any(|leaf| segments.starts_with(leaf));
            if !root && !binary && !listed {
                problems.push(format!(
                    "{}/src/{} is not in `xtask/data/modules.txt`",
                    krate.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
                    relative
                ));
            }
        }
    }
    problems.sort();
    Ok(problems)
}

fn declares(source: &str, name: &str) -> bool {
    let declaration = format!("mod {name};");
    source.lines().map(str::trim).any(|line| {
        let restricted = line
            .strip_prefix("pub(")
            .and_then(|rest| rest.split_once(')'))
            .and_then(|(_, rest)| rest.strip_prefix(' '));
        let line = restricted.or_else(|| line.strip_prefix("pub ")).unwrap_or(line);
        line == declaration
    })
}

fn write_missing(repo: &Repo) -> Result<usize> {
    let trees = parse(MODULES)?;
    let mut created = 0;
    for tree in &trees {
        let info = workspace::find(&tree.name)
            .with_context(|| format!("{} is not in the crate table", tree.name))?;
        let krate = repo.path(&format!("crates/{}", tree.name));
        for item in &tree.items {
            if item.is_in(&krate) {
                continue;
            }
            let file = krate.join(item.file());
            create(&file, &render(tree, info, item, &trees)?)?;
            created += 1;
        }
    }
    Ok(created)
}

fn create(file: &Path, text: &str) -> Result<()> {
    let dir = file.parent().context("a skeleton file has no parent directory")?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    fs::write(file, text).with_context(|| format!("cannot write {}", file.display()))
}

struct Block {
    tree: usize,
    prefix: String,
    text: String,
}

fn parse(listing: &str) -> Result<Vec<CrateTree>> {
    let mut trees: Vec<CrateTree> = Vec::new();
    let mut blocks: Vec<Block> = Vec::new();
    for line in listing.lines() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let body = strip_annotation(line.trim())?;
        let (head, rest) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
        match indent {
            0 => {
                let (name, base) = head
                    .split_once('/')
                    .context("a crate line must start with `<crate>/`")?;
                trees.push(CrateTree {
                    name: name.to_owned(),
                    items: Vec::new(),
                });
                blocks.push(Block {
                    tree: trees.len() - 1,
                    prefix: base.to_owned(),
                    text: rest.to_owned(),
                });
            }
            2 => {
                let tree = trees
                    .len()
                    .checked_sub(1)
                    .context("a subdirectory block before any crate")?;
                if !head.ends_with('/') {
                    bail!("a line indented by two spaces must start a subdirectory block: `{line}`");
                }
                // The block header also declares a directory module.
                let prefix = format!("src/{head}");
                blocks.push(Block {
                    tree,
                    text: format!("{prefix} {rest}"),
                    prefix,
                });
            }
            _ => {
                let block = blocks
                    .last_mut()
                    .context("a continuation line before any crate")?;
                block.text.push(' ');
                block.text.push_str(body);
            }
        }
    }
    for block in blocks {
        for token in split_top_level(&block.text, char::is_whitespace)? {
            let path = if token.starts_with("src/") {
                token
            } else {
                format!("{}{token}", block.prefix)
            };
            for path in expand(&path)? {
                if let Some(item) = classify(&path)? {
                    let items = &mut trees[block.tree].items;
                    if !items.contains(&item) {
                        items.push(item);
                    }
                }
            }
        }
    }
    for tree in &trees {
        validate(tree)?;
    }
    Ok(trees)
}

/// Crates supply their own build scripts and name their binaries in Cargo.toml.
fn strip_annotation(line: &str) -> Result<&str> {
    let Some(open) = line.rfind('(').filter(|_| line.ends_with(')')) else {
        return Ok(line);
    };
    let note = &line[open + 1..line.len() - 1];
    if note != "+ build.rs" && !note.starts_with("bin ") {
        bail!("unknown note `({note})` in the module listing");
    }
    Ok(line[..open].trim_end())
}

fn split_top_level(text: &str, separator: impl Fn(char) -> bool) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth = depth
                    .checked_sub(1)
                    .context("unbalanced `}` in the module listing")?
            }
            _ => {}
        }
        if depth == 0 && separator(c) {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if depth != 0 {
        bail!("unbalanced `{{` in `{text}`");
    }
    if !current.is_empty() {
        parts.push(current);
    }
    Ok(parts)
}

/// Expands `a/{b,c/{d}}` into `a/mod`, `a/b`, `a/c/mod`, `a/c/d`, and `a/` into `a/mod`.
fn expand(token: &str) -> Result<Vec<String>> {
    let Some(open) = token.find('{') else {
        return Ok(vec![if token.ends_with('/') {
            format!("{token}mod")
        } else {
            token.to_owned()
        }]);
    };
    let prefix = &token[..open];
    if !token.ends_with('}') || !prefix.ends_with('/') {
        bail!("braces must follow a directory and end the entry: `{token}`");
    }
    let mut paths = vec![format!("{prefix}mod")];
    // A brace group may span listing lines, so alternatives can carry the joining whitespace.
    for alternative in split_top_level(&token[open + 1..token.len() - 1], |c| c == ',')? {
        paths.extend(expand(&format!("{prefix}{}", alternative.trim()))?);
    }
    Ok(paths)
}

fn classify(path: &str) -> Result<Option<Item>> {
    if path == "build.rs" {
        return Ok(None);
    }
    let rest = path
        .strip_prefix("src/")
        .with_context(|| format!("`{path}` is outside src/"))?;
    let item = match rest {
        "lib" | "lib.rs" => Item::Root { main: false },
        "main" => Item::Root { main: true },
        _ if rest.starts_with("bin/") => Item::Bin {
            name: rest["bin/".len()..].to_owned(),
        },
        _ if rest.rsplit('/').next().is_some_and(|name| name.contains('.')) => Item::Asset {
            file: path.to_owned(),
        },
        _ => {
            let mut segments: Vec<String> = rest.split('/').map(str::to_owned).collect();
            let dir = segments.last().is_some_and(|s| s == "mod");
            if dir {
                segments.pop();
            }
            Item::Module { path: segments, dir }
        }
    };
    Ok(Some(item))
}

fn validate(tree: &CrateTree) -> Result<()> {
    if !tree.items.iter().any(|item| matches!(item, Item::Root { .. })) {
        bail!("{} has no crate root in the module listing", tree.name);
    }
    for path in tree.modules() {
        let parent = &path[..path.len() - 1];
        if !parent.is_empty() && !tree.is_dir_module(parent) {
            bail!(
                "{}: module {} has no parent directory module",
                tree.name,
                path.join("::")
            );
        }
    }
    Ok(())
}

fn render(tree: &CrateTree, info: &CrateInfo, item: &Item, trees: &[CrateTree]) -> Result<String> {
    let mut sections = vec![header()];
    match item {
        Item::Root { main } => {
            sections.push(crate_doc(info));
            sections.push(declarations(tree, &[], !main));
            if *main {
                sections.push("fn main() {}\n".to_owned());
            } else if info.registers {
                sections.extend(call_list(tree, info));
            }
        }
        Item::Module { path, .. } if is_feature_module(info, path) => sections.extend(feature_module(info)),
        Item::Module { path, .. } if info.name == "ned-app" && path == &["features"] => {
            sections.extend(feature_list(trees)?);
        }
        Item::Module { path, dir } => {
            sections.push(format!(
                "//! The `{}` module of `{}`.\n",
                path.join("::"),
                info.name
            ));
            if *dir {
                sections.push(declarations(tree, path, !tree.is_binary()));
            }
            if has_hook(info, path) {
                sections.push(format!(
                    "use {}::{{RegisterError, Registrar}};\n",
                    registry_path(info)
                ));
                sections.push(MODULE_HOOK.to_owned());
            }
        }
        Item::Bin { name } => {
            sections.push(format!("//! The `{name}` binary of `{}`.\n", info.name));
            sections.push("fn main() {}\n".to_owned());
        }
        Item::Asset { file } => {
            sections.push(format!("// `{file}` of `{}`.\n", info.name));
        }
    }
    sections.retain(|s| !s.is_empty());
    Ok(sections.join("\n"))
}

fn header() -> String {
    license::ned_header("//")
}

fn crate_doc(info: &CrateInfo) -> String {
    let mut text = wrap(info.purpose, "//! ");
    text.push_str("//!\n");
    text.push_str(&wrap(
        &format!(
            "Layer L{} ({}). Threads: {}. Main types: {}.",
            info.layer,
            workspace::LAYER_NAMES[usize::from(info.layer)],
            info.threads,
            info.types
        ),
        "//! ",
    ));
    if info.registers {
        text.push_str("//!\n");
        text.push_str(&wrap(
            "Every module registers its definitions through an `install` hook; `INSTALL_HOOKS` is the \
             crate's single call list of them.",
            "//! ",
        ));
    }
    text
}

fn declarations(tree: &CrateTree, parent: &[String], public: bool) -> String {
    let mut out = String::new();
    for child in tree.children(parent) {
        let mut path: Vec<&str> = parent.iter().map(String::as_str).collect();
        path.push(child);
        if tree.name == "ned-platform" {
            let key = path.join("::");
            if let Some((_, cfg)) = PLATFORM_CFGS.iter().find(|(module, _)| *module == key) {
                let _ = writeln!(out, "#[cfg({cfg})]");
            }
        }
        if parent.last().is_some_and(|p| p == child) {
            out.push_str("#[allow(clippy::module_inception)] // a module may share its parent's name\n");
        }
        let _ = writeln!(out, "{}mod {child};", if public { "pub " } else { "" });
    }
    out
}

fn call_list(tree: &CrateTree, info: &CrateInfo) -> Vec<String> {
    let mut hooks = String::new();
    for path in tree.modules() {
        if has_hook(info, path) {
            let _ = writeln!(hooks, "    {}::install,", path.join("::"));
        }
    }
    vec![
        format!("use {}::{{RegisterError, Registrar}};\n", registry_path(info)),
        HOOK_TYPE.to_owned(),
        format!("{CALL_LIST_DOC}const INSTALL_HOOKS: &[InstallHook] = &[\n{hooks}];\n"),
        CRATE_INSTALL.to_owned(),
    ]
}

fn has_hook(info: &CrateInfo, path: &[String]) -> bool {
    info.registers
        && !is_feature_module(info, path)
        && !(info.name == REGISTRY_CRATE && path == [REGISTRY_MODULE])
}

fn is_feature_module(info: &CrateInfo, path: &[String]) -> bool {
    info.feature && path == ["feature"]
}

fn registry_path(info: &CrateInfo) -> &'static str {
    if info.name == REGISTRY_CRATE {
        "crate::registry"
    } else {
        "ned_core::registry"
    }
}

fn feature_type(info: &CrateInfo) -> String {
    let recorded = info
        .types
        .split('`')
        .skip(1)
        .step_by(2)
        .find(|name| name.ends_with("Feature") && name.chars().all(|c| c.is_ascii_alphanumeric()));
    if let Some(recorded) = recorded {
        return recorded.to_owned();
    }
    let short = info.name.trim_start_matches("ned-");
    let mut chars = short.chars();
    let capitalized: String = chars
        .next()
        .map(|c| c.to_ascii_uppercase())
        .into_iter()
        .chain(chars)
        .collect();
    capitalized + "Feature"
}

fn feature_module(info: &CrateInfo) -> Vec<String> {
    let short = info.name.trim_start_matches("ned-");
    let ty = feature_type(info);
    vec![
        format!("//! The `{short}` feature: `ned-app` registers it at startup.\n"),
        "use ned_core::registry::{Feature, RegisterError, Registrar};\n".to_owned(),
        format!(
            "/// The `{short}` feature of `{}`.\npub struct {ty};\n",
            info.name
        ),
        format!(
            "impl Feature for {ty} {{\n    \
                 fn name(&self) -> &'static str {{\n        \"{short}\"\n    }}\n\n    \
                 fn register(&self, reg: &mut Registrar<'_>) -> Result<(), RegisterError> {{\n        \
                     crate::install(reg)\n    \
                 }}\n\
             }}\n"
        ),
    ]
}

fn feature_list(trees: &[CrateTree]) -> Result<Vec<String>> {
    let mut entries = String::new();
    for tree in trees {
        let info =
            workspace::find(&tree.name).with_context(|| format!("{} is not a known crate", tree.name))?;
        if info.feature {
            let _ = writeln!(
                entries,
                "    &{}::feature::{},",
                info.name.replace('-', "_"),
                feature_type(info)
            );
        }
    }
    Ok(vec![
        "//! The feature list: every feature crate's `Feature`, in registration order.\n".to_owned(),
        "use ned_core::registry::Feature;\n".to_owned(),
        format!("{FEATURES_DOC}pub const FEATURES: &[&dyn Feature] = &[\n{entries}];\n"),
    ])
}

fn wrap(text: &str, prefix: &str) -> String {
    let mut out = String::new();
    let mut line = String::from(prefix);
    for word in text.split_whitespace() {
        if line.len() > prefix.len() && line.len() + 1 + word.len() > 110 {
            out.push_str(line.trim_end());
            out.push('\n');
            line = String::from(prefix);
        }
        if line.len() > prefix.len() {
            line.push(' ');
        }
        line.push_str(word);
    }
    out.push_str(line.trim_end());
    out.push('\n');
    out
}

const MODULE_HOOK: &str = "\
/// Registers this module's definitions; empty until the module defines something.
pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
";

const HOOK_TYPE: &str = "\
/// A module's registration hook.
type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;
";

const CALL_LIST_DOC: &str = "\
/// The crate's single call list of module hooks, in registration order.
";

const CRATE_INSTALL: &str = "\
/// Registers every module of the crate, in the order of the call list.
///
/// # Errors
///
/// The first error a hook returns; the registrar's unit rollback undoes the hooks that ran.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
";

const FEATURES_DOC: &str = "\
/// Every feature, in the order `assemble` registers them; a feature comes after the features it
/// depends on.
";
