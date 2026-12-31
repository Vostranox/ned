// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![expect(
    clippy::disallowed_methods,
    reason = "checkout inspection runs on the I/O lane; test fixtures run on their test thread"
)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use ned_base::CancelToken;
use serde_json::Value;

use super::valid_name;

#[derive(Default, Debug, PartialEq, Eq, Clone)]
pub(super) struct Grammar {
    pub parser: bool,
    pub name: Option<String>,
    pub display: Option<String>,
    pub files: Vec<String>,
    pub comment: Option<String>,
    pub braces: bool,
    pub subpath: Option<String>,
    pub injection: Option<String>,
    pub scope: Option<String>,
    pub queries: BTreeMap<String, String>,
}

/// Resolve repository-supplied paths, including symbolic links, inside the checkout.
fn inside(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let resolved = path.canonicalize()?;
    if resolved.starts_with(root) {
        Ok(resolved)
    } else {
        Err(io::Error::other(format!(
            "{} leaves the grammar repository",
            path.display()
        )))
    }
}

fn json(root: &Path, path: PathBuf) -> io::Result<Value> {
    match inside(root, &path) {
        Ok(path) => serde_json::from_slice(&fs::read(&path)?)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(e),
    }
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_str()
        .into_iter()
        .chain(value.as_array().into_iter().flatten().filter_map(Value::as_str))
}

fn file_glob(kind: &str) -> String {
    if kind.starts_with('.')
        || kind.contains(['*', '?', '[', '/'])
        || kind.chars().any(char::is_uppercase) && kind.len() > 1
    {
        kind.to_owned()
    } else {
        format!("*.{kind}")
    }
}

/// Only the start of a token can identify a delimiter, even inside an alternative.
fn comment_start(node: &Value) -> Option<&'static str> {
    const STARTS: [&str; 5] = ["//", "#", "--", ";", "%"];
    match node["type"].as_str()? {
        "STRING" => STARTS.into_iter().find(|s| Some(*s) == node["value"].as_str()),
        "PATTERN" => {
            let pattern = node["value"]
                .as_str()?
                .trim_start_matches('^')
                .replace(r"\/", "/");
            STARTS.into_iter().find(|s| {
                pattern.strip_prefix(s).is_some_and(|rest| {
                    rest.is_empty() || rest.starts_with(['.', '[', '(']) || rest.starts_with(r"\S")
                })
            })
        }
        "CHOICE" => node["members"].as_array()?.iter().find_map(comment_start),
        "SEQ" => comment_start(node["members"].as_array()?.first()?),
        _ => node.get("content").and_then(comment_start),
    }
}

fn braced(node: &Value) -> bool {
    let mut children = node["members"].as_array().into_iter().flatten();
    let literal = |n: &Value, s: &str| n["type"] == "STRING" && n["value"] == s;
    if node["type"] == "SEQ"
        && children.clone().any(|n| literal(n, "{"))
        && children.clone().any(|n| literal(n, "}"))
    {
        return true;
    }
    children.any(braced) || node.get("content").is_some_and(braced)
}

fn queries(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, String>,
    cancel: &CancelToken,
) -> io::Result<()> {
    let dir = match inside(root, &dir.join("queries")) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in fs::read_dir(dir)? {
        cancel.check().map_err(io::Error::other)?;
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "scm") {
            let source = inside(root, &path)?;
            if source.is_file() {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| io::Error::other("Invalid query filename"))?;
                out.insert(name.to_owned(), fs::read_to_string(source)?);
            }
        }
    }
    Ok(())
}

/// Paths in the repository manifest are relative to its root. Older packages also use paths
/// relative to the grammar's own directory.
fn highlight(root: &Path, dir: &Path, path: &str) -> io::Result<String> {
    let path = Path::new(path);
    let resolved = match inside(root, &root.join(path)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => inside(root, &dir.join(path))?,
        resolved => resolved?,
    };
    fs::read_to_string(resolved)
}

/// Many grammars still use nvim-treesitter's older capture names.
const RENAMED_CAPTURES: &[(&str, &str)] = &[
    ("conditional", "keyword.conditional"),
    ("define", "keyword.directive.define"),
    ("exception", "keyword.exception"),
    ("field", "variable.member"),
    ("float", "number.float"),
    ("include", "keyword.import"),
    ("method", "function.method"),
    ("parameter", "variable.parameter"),
    ("preproc", "keyword.directive"),
    ("repeat", "keyword.repeat"),
    ("storageclass", "keyword.storage"),
    ("symbol", "string.special.symbol"),
];

fn current_capture_names(source: &str) -> io::Result<String> {
    static CAPTURE: std::sync::LazyLock<Result<regex::Regex, regex::Error>> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#""(?:\\.|[^"\\])*"|;[^\n]*|@([A-Za-z][\w.]*)"#));
    let capture = CAPTURE.as_ref().map_err(io::Error::other)?;
    Ok(capture
        .replace_all(source, |caps: &regex::Captures<'_>| {
            let Some(name) = caps.get(1).map(|m| m.as_str()) else {
                return caps[0].to_owned();
            };
            let (head, rest) = name.split_once('.').map_or((name, ""), |(h, r)| (h, r));
            match RENAMED_CAPTURES.iter().find(|(old, _)| *old == head) {
                Some((_, new)) if rest.is_empty() => format!("@{new}"),
                Some((_, new)) => format!("@{new}.{rest}"),
                None => caps[0].to_owned(),
            }
        })
        .into_owned())
}

pub(super) fn inspect(
    checkout: &Path,
    preferred_path: Option<&str>,
    cancel: &CancelToken,
) -> io::Result<Grammar> {
    let root = checkout.canonicalize()?;
    let modern = json(&root, root.join("tree-sitter.json"))?;
    let mut package = Value::Null;
    let entries = if modern.is_null() {
        package = json(&root, root.join("package.json"))?;
        &package["tree-sitter"]
    } else {
        &modern["grammars"]
    };
    let grammars = entries
        .as_array()
        .map_or_else(|| std::slice::from_ref(entries), Vec::as_slice);
    let meta = match preferred_path {
        Some(path) => grammars.iter().find(|g| {
            let candidate = g["path"].as_str().unwrap_or(".");
            Path::new(candidate) == Path::new(path)
        }),
        None => grammars.first(),
    }
    .unwrap_or(&Value::Null);
    let subpath = meta["path"].as_str().or(preferred_path).unwrap_or(".");
    if !Path::new(subpath)
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(io::Error::other("Grammar path leaves the repository"));
    }
    let dir = inside(&root, &root.join(subpath))?;
    if !["grammar.js", "src/parser.c"]
        .iter()
        .any(|f| inside(&root, &dir.join(f)).is_ok_and(|p| p.is_file()))
    {
        return Err(io::Error::other(
            "Not a tree-sitter grammar (no grammar.js or src/parser.c)",
        ));
    }
    let rules = json(&root, dir.join("src/grammar.json"))?;
    let package_name = package["name"]
        .as_str()
        .and_then(|s| s.rsplit('/').next())
        .and_then(|s| s.strip_prefix("tree-sitter-"));
    let name = [meta["name"].as_str(), rules["name"].as_str(), package_name]
        .into_iter()
        .flatten()
        .find(|s| valid_name(s));
    let comment = ["line_comment", "comment"]
        .iter()
        .find_map(|name| comment_start(&rules["rules"][*name]));
    let mut files = Vec::new();
    for glob in strings(&meta["file-types"])
        .filter(|s| !s.is_empty())
        .map(file_glob)
    {
        if !files.contains(&glob) {
            files.push(glob);
        }
    }
    let mut imported = BTreeMap::new();
    queries(&root, &root, &mut imported, cancel)?;
    if dir != root {
        queries(&root, &dir, &mut imported, cancel)?;
    }
    let highlights = strings(&meta["highlights"])
        .map(|p| {
            cancel.check().map_err(io::Error::other)?;
            highlight(&root, &dir, p)
        })
        .collect::<io::Result<Vec<_>>>()?;
    if !highlights.is_empty() {
        imported.insert("highlights.scm".into(), highlights.join("\n"));
    }
    if let Some(source) = imported.get_mut("highlights.scm") {
        *source = current_capture_names(source)?;
    }
    Ok(Grammar {
        parser: inside(&root, &dir.join("src/parser.c")).is_ok_and(|p| p.is_file()),
        name: name.map(str::to_owned),
        display: meta["camelcase"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned),
        subpath: (dir != root).then(|| subpath.to_owned()),
        comment: comment.map(|s| format!("{s} ")),
        braces: rules["rules"]
            .as_object()
            .is_some_and(|rules| rules.values().any(braced)),
        scope: meta["scope"].as_str().map(str::to_owned),
        injection: meta["injection-regex"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| meta["scope"].as_str()?.strip_prefix("source.").map(regex::escape)),
        files,
        queries: imported,
    })
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use serde_json::json;

    use super::*;
    use crate::language_new::checkout::Scratch;

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=ned",
                "-c",
                "user.email=test@invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn fixture(files: &[(&str, &str)]) -> Scratch {
        let repo = Scratch::new(&std::env::temp_dir()).expect("scratch repository");
        git(&repo.path, &["init", "--quiet"]);
        for &(name, text) in files {
            let file = repo.path.join(name);
            fs::create_dir_all(file.parent().expect("parent")).expect("directories");
            fs::write(file, text).expect("fixture file");
        }
        git(&repo.path, &["add", "--all"]);
        git(&repo.path, &["commit", "--quiet", "-m", "grammar"]);
        repo
    }

    #[test]
    fn modern_manifest_selects_a_subgrammar_and_combines_its_queries_in_order() {
        let repo = fixture(&[
            (
                "tree-sitter.json",
                r#"{"grammars":[{"name":"other","path":"other"},{"name":"sample","camelcase":"Sample","path":"lang","file-types":["ex","Buildfile","*.ex.in"],"scope":"source.sample","injection-regex":"ex|sample","highlights":["shared/one.scm","lang/q/two.scm"]}]}"#,
            ),
            ("lang/src/parser.c", ""),
            (
                "lang/src/grammar.json",
                r##"{"rules":{"comment":{"type":"TOKEN","content":{"type":"SEQ","members":[{"type":"STRING","value":"#"},{"type":"PATTERN","value":".*"}]}},"block":{"type":"SEQ","members":[{"type":"STRING","value":"{"},{"type":"SYMBOL","name":"body"},{"type":"STRING","value":"}"}]}}}"##,
            ),
            ("shared/one.scm", "; shared"),
            ("lang/q/two.scm", "; grammar"),
            ("queries/tags.scm", "; tags"),
            ("lang/queries/tags.scm", "; local tags"),
        ]);
        let grammar = inspect(&repo.path, Some("lang"), &CancelToken::never()).expect("grammar metadata");
        assert_eq!(grammar.name.as_deref(), Some("sample"));
        assert_eq!(grammar.display.as_deref(), Some("Sample"));
        assert_eq!(grammar.subpath.as_deref(), Some("lang"));
        assert_eq!(grammar.scope.as_deref(), Some("source.sample"));
        assert_eq!(grammar.injection.as_deref(), Some("ex|sample"));
        assert_eq!(grammar.files, ["*.ex", "Buildfile", "*.ex.in"]);
        assert_eq!(grammar.comment.as_deref(), Some("# "));
        assert!(grammar.braces);
        assert_eq!(grammar.queries["highlights.scm"], "; shared\n; grammar");
        assert_eq!(grammar.queries["tags.scm"], "; local tags");
    }

    #[test]
    fn unrelated_repositories_and_paths_outside_the_checkout_are_refused() {
        let repo = fixture(&[("package.json", "{}")]);
        assert!(
            inspect(&repo.path, None, &CancelToken::never())
                .unwrap_err()
                .to_string()
                .contains("Not a tree-sitter grammar")
        );
        let outside = Scratch::new(&std::env::temp_dir()).expect("outside directory");
        let query = outside.path.join("outside.scm");
        fs::write(&query, "; outside").expect("external query");
        fs::write(repo.path.join("grammar.js"), "").expect("grammar marker");
        let metadata = json!({"grammars":[{"highlights":query}]});
        fs::write(repo.path.join("tree-sitter.json"), metadata.to_string()).expect("metadata");
        let error = inspect(&repo.path, None, &CancelToken::never()).unwrap_err();
        assert!(
            error.to_string().contains("leaves the grammar repository"),
            "{error}"
        );
    }
}
