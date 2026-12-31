// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Match JSON and Lua scenes with goldens by area and file stem.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};

use super::{entries, file_stem};
use crate::repo::Repo;
use crate::tree::{self, file_name};

pub(super) struct Layout {
    pub(super) scenes: PathBuf,
    pub(super) goldens: PathBuf,
}

impl Layout {
    pub(super) fn new(repo: &Repo) -> Layout {
        Layout {
            scenes: repo.path("tests/scenes"),
            goldens: repo.path("tests/golden/png"),
        }
    }

    /// Include areas that lost their last scene so their orphaned goldens are still found.
    pub(super) fn areas(&self) -> Result<Vec<String>> {
        let mut areas = BTreeSet::new();
        for root in [&self.scenes, &self.goldens] {
            for path in entries(root)? {
                if tree::is_dir(&path)? {
                    let area = file_name(&path);
                    ensure!(
                        is_area_name(&area),
                        "{} is not an area directory: use lower case letters, digits, `-` and `_`",
                        path.display()
                    );
                    areas.insert(area);
                }
            }
        }
        Ok(areas.into_iter().collect())
    }

    pub(super) fn scenes(&self, area: &str) -> Result<Vec<Scene>> {
        let mut scenes: Vec<Scene> = Vec::new();
        for path in entries(&self.scenes.join(area))? {
            if !tree::is_file(&path)? {
                continue;
            }
            let kind = match path.extension().and_then(|e| e.to_str()) {
                Some("json") => SceneKind::Frame,
                Some("lua") => {
                    let source = fs::read_to_string(&path)
                        .with_context(|| format!("cannot read {}", path.display()))?;
                    let params = lua_params(&source).with_context(|| format!("in {}", path.display()))?;
                    SceneKind::Lua(params)
                }
                _ => continue,
            };
            let stem = file_stem(&path);
            // Cleaning up after `a.lua` would delete the golden for `a.actual.lua`.
            if is_failure_stem(&stem) {
                bail!(
                    "{}: a scene name may not end in `.actual` or `.diff` (in any case), which name the failure \
                     images; rename it",
                    path.display()
                );
            }
            if let Some(twin) = scenes.iter().find(|s| portable(&s.stem) == portable(&stem)) {
                bail!(
                    "{} and {} share the golden {area}/{stem}.png; rename one",
                    twin.path.display(),
                    path.display()
                );
            }
            scenes.push(Scene { stem, path, kind });
        }
        scenes.sort_by(|a, b| a.stem.cmp(&b.stem));
        Ok(scenes)
    }

    pub(super) fn golden(&self, area: &str, stem: &str) -> PathBuf {
        self.goldens.join(area).join(format!("{stem}.png"))
    }

    /// On a case-insensitive file system a case-only clash may be a live golden or failure
    /// image. Never delete it as an orphan.
    pub(super) fn orphans(&self, area: &str, scenes: &[Scene]) -> Result<Orphans> {
        let mut found = Orphans::default();
        for path in entries(&self.goldens.join(area))? {
            let name = file_name(&path);
            let Some(stem) = name.strip_suffix(".png") else {
                continue;
            };
            if stem.ends_with(".actual") || stem.ends_with(".diff") || scenes.iter().any(|s| s.stem == stem) {
                continue;
            }
            if is_failure_stem(stem) || scenes.iter().any(|s| portable(&s.stem) == portable(stem)) {
                found.clashes.push(path);
            } else {
                found.orphans.push(path);
            }
        }
        Ok(found)
    }
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Orphans {
    pub(super) orphans: Vec<PathBuf>,
    pub(super) clashes: Vec<PathBuf>,
}

fn portable(name: &str) -> String {
    name.to_lowercase()
}

fn is_failure_stem(stem: &str) -> bool {
    let stem = portable(stem);
    stem.ends_with(".actual") || stem.ends_with(".diff")
}

pub(super) fn is_area_name(area: &str) -> bool {
    !area.is_empty()
        && area
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

#[derive(Debug)]
pub(super) struct Scene {
    pub(super) stem: String,
    pub(super) path: PathBuf,
    pub(super) kind: SceneKind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum SceneKind {
    Frame,
    Lua(LuaParams),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LuaParams {
    pub(super) cols: u16,
    /// Rows of the frame, the echo area included.
    pub(super) rows: u16,
    pub(super) scale: f32,
}

impl Default for LuaParams {
    fn default() -> LuaParams {
        LuaParams {
            cols: 120,
            rows: 40,
            scale: 1.0,
        }
    }
}

/// Only leading comments can set `-- size: 80x24` and `-- scale: 2`. Blank lines are allowed.
fn lua_params(source: &str) -> Result<LuaParams> {
    let mut params = LuaParams::default();
    for line in source.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        let Some(comment) = line.strip_prefix("--") else {
            break;
        };
        let comment = comment.trim();
        if let Some(size) = comment.strip_prefix("size:") {
            let (cols, rows) = size
                .trim()
                .split_once('x')
                .with_context(|| format!("`{line}`: the size is <cols>x<rows>, as in 80x24"))?;
            params.cols = positive(cols, line)?;
            params.rows = positive(rows, line)?;
        } else if let Some(scale) = comment.strip_prefix("scale:") {
            let scale: f32 = scale
                .trim()
                .parse()
                .with_context(|| format!("`{line}`: the scale is a number, as in 2 or 1.5"))?;
            ensure!(
                scale.is_finite() && scale > 0.0,
                "`{line}`: the scale must be positive"
            );
            params.scale = scale;
        }
    }
    Ok(params)
}

fn positive(value: &str, line: &str) -> Result<u16> {
    value
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|n| *n > 0)
        .with_context(|| format!("`{line}`: `{value}` is not a positive cell count"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn a_scene_may_not_take_a_failure_image_name() {
        let dir = TestDir::new("png-reserved");
        let layout = Layout {
            scenes: dir.path().join("tests/scenes"),
            goldens: dir.path().join("tests/golden/png"),
        };
        for name in ["a.actual.lua", "a.ACTUAL.lua", "a.Diff.json"] {
            let scene = layout.scenes.join("demo").join(name);
            dir.write(&scene, "");
            let err = format!("{:#}", layout.scenes("demo").unwrap_err());
            assert!(
                err.contains("may not end in `.actual` or `.diff`"),
                "{name}: {err}"
            );
            fs::remove_file(&scene).unwrap();
        }
    }

    #[test]
    fn names_that_differ_only_in_case_clash() {
        let dir = TestDir::new("png-case");
        let layout = Layout {
            scenes: dir.path().join("tests/scenes"),
            goldens: dir.path().join("tests/golden/png"),
        };
        let area = layout.scenes.join("demo");
        dir.write(&area.join("a.json"), "{}");
        dir.write(&area.join("A.lua"), "");
        let err = format!("{:#}", layout.scenes("demo").unwrap_err());
        assert!(err.contains("share the golden"), "{err}");
        fs::remove_file(area.join("A.lua")).unwrap();
        let scenes = layout.scenes("demo").unwrap();
        let goldens = layout.goldens.join("demo");
        for name in ["a.png", "B.png", "a.actual.png", "z.Actual.png"] {
            dir.write(&goldens.join(name), "");
        }
        let found = layout.orphans("demo", &scenes).unwrap();
        assert_eq!(found.orphans, [goldens.join("B.png")]);
        assert_eq!(found.clashes, [goldens.join("z.Actual.png")]);
        let case_twin = goldens.join("A.png");
        fs::remove_file(goldens.join("a.png")).unwrap();
        dir.write(&case_twin, "");
        let found = layout.orphans("demo", &scenes).unwrap();
        assert_eq!(found.clashes, [case_twin, goldens.join("z.Actual.png")]);
    }
}
