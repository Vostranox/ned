// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Create and register a statically linked feature crate from `examples/feature-rust/`.

use std::fs;

use anyhow::{Context, Result, bail};

use crate::args::Args;
use crate::repo::Repo;
use crate::report::{Status, usage};

const EXAMPLE: &str = "examples/feature-rust";

const FILES: [&str; 4] = ["Cargo.toml", "src/lib.rs", "src/feature.rs", "src/count.rs"];

const CLIPPY: &str = "crates/ned-core/clippy.toml";

const EXAMPLE_NAME: &str = "wordcount";

pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    let names = args.positionals()?;
    let [name] = names.as_slice() else {
        return Err(usage("usage: cargo xtask new-feature <name>"));
    };
    let names = Names::of(name).ok_or_else(|| {
        usage(format!(
            "`{name}` is no feature name: lowercase ASCII letters, digits and `_`, starting with a letter"
        ))
    })?;
    let dir = repo.path(&format!("crates/{}", names.krate));
    if dir.exists() {
        bail!("{} exists already", dir.display());
    }
    // Prepare all changes first so a missing anchor leaves the tree untouched.
    let mut crate_files = Vec::with_capacity(FILES.len() + 1);
    for file in FILES {
        let source = fs::read_to_string(repo.path(&format!("{EXAMPLE}/{file}")))
            .with_context(|| format!("cannot read {EXAMPLE}/{file}"))?;
        crate_files.push((dir.join(file), names.apply(&source)));
    }
    let clippy = fs::read_to_string(repo.path(CLIPPY)).with_context(|| format!("cannot read {CLIPPY}"))?;
    crate_files.push((dir.join("clippy.toml"), clippy));
    let mut wired = Vec::with_capacity(WIRING.len());
    for (path, change) in WIRING {
        let file = repo.path(path);
        let text = fs::read_to_string(&file).with_context(|| format!("cannot read {path}"))?;
        let changed =
            change(&names, &text).with_context(|| format!("{path} is not as new-feature expects"))?;
        wired.push((file, changed));
    }
    for (target, text) in crate_files.into_iter().chain(wired) {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::write(&target, text).with_context(|| format!("cannot write {}", target.display()))?;
    }
    println!(
        "new-feature: crates/{} made from {EXAMPLE} and added to the workspace, ned-app's FEATURES, \
         xtask's crate table and module trees. Rebuild ned (`cargo build -p ned`)",
        names.krate
    );
    Ok(Status::Pass)
}

type Wiring = fn(&Names, &str) -> Option<String>;

const WIRING: [(&str, Wiring); 5] = [
    ("Cargo.toml", Names::default_member),
    ("crates/ned-app/Cargo.toml", Names::app_dependency),
    ("crates/ned-app/src/features.rs", Names::feature_entry),
    ("xtask/src/workspace.rs", Names::crate_row),
    ("xtask/data/modules.txt", Names::module_tree),
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Names {
    name: String,
    krate: String,
    path: String,
    feature: String,
}

impl Names {
    fn of(name: &str) -> Option<Names> {
        let valid = name.starts_with(|c: char| c.is_ascii_lowercase())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !valid {
            return None;
        }
        let camel: String = name
            .split('_')
            .map(|part| {
                let mut chars = part.chars();
                chars.next().map_or_else(String::new, |first| {
                    first.to_ascii_uppercase().to_string() + chars.as_str()
                })
            })
            .collect();
        Some(Names {
            name: name.to_owned(),
            krate: format!("ned-{}", name.replace('_', "-")),
            path: format!("ned_{name}"),
            feature: format!("{camel}Feature"),
        })
    }

    /// Replace in one pass so a new name like `wordcount2` cannot match again.
    fn apply(&self, source: &str) -> String {
        let forms = [
            ("ned-wordcount", self.krate.as_str()),
            ("ned_wordcount", self.path.as_str()),
            ("WordcountFeature", self.feature.as_str()),
            (EXAMPLE_NAME, self.name.as_str()),
        ];
        let mut out = String::with_capacity(source.len());
        let mut rest = source;
        while let Some((at, (old, new))) = forms
            .iter()
            .filter_map(|form| rest.find(form.0).map(|at| (at, form)))
            .min_by_key(|(at, (old, _))| (*at, usize::MAX - old.len()))
        {
            out.push_str(&rest[..at]);
            out.push_str(new);
            rest = &rest[at + old.len()..];
        }
        out.push_str(rest);
        out
    }

    fn default_member(&self, text: &str) -> Option<String> {
        let anchor = "    \"crates/ned-ui\",\n";
        let start = text.find("default-members")?;
        let at = start + text[start..].find(anchor)?;
        Some(format!(
            "{}    \"crates/{}\",\n{}",
            &text[..at],
            self.krate,
            &text[at..]
        ))
    }

    fn app_dependency(&self, text: &str) -> Option<String> {
        let anchor = "ned-agents = { path = \"../ned-agents\", default-features = false }\n";
        let at = text.find(anchor)? + anchor.len();
        Some(format!(
            "{}{} = {{ path = \"../{}\", default-features = false }}\n{}",
            &text[..at],
            self.krate,
            self.krate,
            &text[at..]
        ))
    }

    fn feature_entry(&self, text: &str) -> Option<String> {
        let start = text.find("pub const FEATURES")?;
        let at = start + text[start..].find("];")?;
        Some(format!(
            "{}    &{}::feature::{},\n{}",
            &text[..at],
            self.path,
            self.feature,
            &text[at..]
        ))
    }

    fn crate_row(&self, text: &str) -> Option<String> {
        let anchor = "    CrateInfo {\n        name: \"ned-ui\",";
        let at = text.find(anchor)?;
        let row = format!(
            r#"    feature(
        "{}",
        "Count lines, words and characters in the current buffer.",
        "`{}`",
    ),
"#,
            self.krate, self.feature
        );
        let mut text = format!("{}{row}{}", &text[..at], &text[at..]);
        for assertion in [
            "assert_eq!(CRATES.len(), ",
            "assert_eq!(CRATES.iter().filter(|c| c.feature).count(), ",
        ] {
            let start = text.find(assertion)? + assertion.len();
            let end = start + text[start..].find(");")?;
            let count = text[start..end].parse::<usize>().ok()?;
            text.replace_range(start..end, &(count + 1).to_string());
        }
        Some(text)
    }

    fn module_tree(&self, text: &str) -> Option<String> {
        let at = text.find("\nned-ui/src/")? + 1;
        // A space after the path even when it fills the column (`ned-word-stats/src/`).
        let line = format!("{:<18} lib feature count\n", format!("{}/src/", self.krate));
        Some(format!("{}{line}{}", &text[..at], &text[at..]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn the_wiring_lands_in_each_file() {
        let dir = TestDir::new("new-feature");
        let mut repo = Repo::locate().unwrap();
        for file in FILES {
            let path = format!("{EXAMPLE}/{file}");
            dir.write(
                &dir.path().join(&path),
                &fs::read_to_string(repo.path(&path)).unwrap(),
            );
        }
        dir.write(&dir.path().join(CLIPPY), "# shared rules for wordcount\n");
        for (path, _) in WIRING {
            let mut text = fs::read_to_string(repo.path(path)).unwrap();
            if path == "xtask/src/workspace.rs" {
                text = text
                    .lines()
                    .filter(|line| !line.starts_with("///"))
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            dir.write(&dir.path().join(path), &text);
        }
        repo.root = dir.path().to_path_buf();
        assert_eq!(run(&repo, Args::new(vec!["tally".into()])).unwrap(), Status::Pass);
        let read = |path: &str| fs::read_to_string(repo.path(path)).unwrap();
        assert_eq!(read("crates/ned-tally/clippy.toml"), read(CLIPPY));
        assert!(read("crates/ned-tally/src/feature.rs").contains("pub struct TallyFeature;"));
        let manifest = read("Cargo.toml");
        assert!(manifest.contains("    \"crates/ned-tally\",\n    \"crates/ned-ui\",\n"));
        let app = read("crates/ned-app/Cargo.toml");
        assert!(app.contains("ned-tally = { path = \"../ned-tally\", default-features = false }\n"));
        let features = read("crates/ned-app/src/features.rs");
        assert!(features.contains("    &ned_tally::feature::TallyFeature,\n];"));
        let rows = read("xtask/src/workspace.rs");
        let count = crate::workspace::CRATES.len();
        assert!(rows.contains("    feature(\n        \"ned-tally\",\n"));
        assert!(rows.contains("        \"`TallyFeature`\",\n    ),"));
        assert!(rows.contains(&format!("assert_eq!(CRATES.len(), {});", count + 1)));
        let features = crate::workspace::CRATES.iter().filter(|c| c.feature).count();
        assert!(rows.contains(&format!("filter(|c| c.feature).count(), {});", features + 1)));
        let trees = read("xtask/data/modules.txt");
        assert!(
            trees.contains("ned-tally/src/     lib feature count\nned-ui/src/"),
            "{trees}"
        );
    }
}
