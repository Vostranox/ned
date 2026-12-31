// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask png`: the offscreen PNG goldens.

mod compare;
mod render;
mod scenes;
mod self_test;

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

pub(crate) use self::render::{Adapter, lavapipe_manifest};

use self::compare::{Comparison, Image, Rounding, compare, diff_image};
use self::render::{RenderEnv, Renderers};
use self::scenes::{Layout, Scene, is_area_name};
use crate::args::Args;
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::tree::file_name;

const USAGE: &str = "usage: png [--bless] (<area>… | --all) | png --self-test";

const FONTS_CONF: &str = "tests/fonts/fonts.conf";

pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    run_on(repo, args, Adapter::detect)
}

/// Bad arguments must give a usage error even when lavapipe is missing.
fn run_on(repo: &Repo, mut args: Args, detect: impl FnOnce() -> Adapter) -> Result<Status> {
    let self_test = args.flag("self-test");
    let all = args.flag("all");
    let bless = args.flag("bless");
    let areas = args.positionals()?;
    if self_test {
        if all || bless || !areas.is_empty() {
            return Err(report::usage(USAGE));
        }
        return self_test::run(repo);
    }
    let areas = match (all, areas.is_empty()) {
        (true, true) => None,
        (false, false) => {
            if let Some(bad) = areas.iter().find(|area| !is_area_name(area)) {
                return Err(report::usage(format!(
                    "`{bad}` is not an area name (lower case letters, digits, `-` and `_`)"
                )));
            }
            Some(areas)
        }
        _ => return Err(report::usage(USAGE)),
    };
    let bless = bless || env::var_os("NED_BLESS").is_some_and(|v| v == "1");
    let adapter = detect();
    if bless {
        may_bless_on(&adapter)?;
    }
    check(repo, areas, bless, adapter)
}

/// CI must ignore `NED_BLESS`.
pub fn compare_all(repo: &Repo) -> Result<Status> {
    check(repo, None, false, Adapter::detect())
}

/// Blessing on another adapter would record its rounding.
fn may_bless_on(adapter: &Adapter) -> Result<()> {
    ensure!(
        matches!(adapter, Adapter::Lavapipe(_)),
        "png: blessing needs lavapipe, where the goldens are made; set NED_LAVAPIPE_ICD to its ICD manifest"
    );
    Ok(())
}

fn check(repo: &Repo, areas: Option<Vec<String>>, bless: bool, adapter: Adapter) -> Result<Status> {
    let layout = Layout::new(repo);
    let areas = match areas {
        Some(areas) => areas,
        None => layout.areas()?,
    };
    if areas.is_empty() {
        println!("png: no scenes yet (no area under {})", layout.scenes.display());
        return Ok(Status::Pass);
    }
    let work = areas
        .into_iter()
        .map(|area| layout.scenes(&area).map(|scenes| (area, scenes)))
        .collect::<Result<Vec<_>>>()?;
    let scenes: Vec<&Scene> = work.iter().flat_map(|(_, scenes)| scenes).collect();
    let fonts = repo.path(FONTS_CONF);
    if !scenes.is_empty() {
        ensure!(
            fonts.is_file(),
            "{} is missing: the PNG goldens need the pinned test fonts",
            fonts.display()
        );
    }
    let mut env = RenderEnv::new(repo, Renderers::build(repo, &scenes)?, Some(fonts), adapter)?;
    println!("png: {}", env.adapter.describe());
    let mut report = AreaReport::default();
    for (area, scenes) in &work {
        check_area(&layout, &env, area, scenes, bless, &mut report)?;
    }
    for adapter in &report.adapters {
        println!("png: the renderer reported adapter {adapter}");
    }
    if !report.problems.is_empty() {
        env.keep_renders();
    }
    Ok(report::problems("png", &report.problems))
}

#[derive(Debug, Default)]
struct AreaReport {
    problems: Vec<String>,
    adapters: BTreeSet<String>,
}

fn check_area(
    layout: &Layout,
    env: &RenderEnv,
    area: &str,
    scenes: &[Scene],
    bless: bool,
    report: &mut AreaReport,
) -> Result<()> {
    let found = layout.orphans(area, scenes)?;
    if scenes.is_empty() && found.orphans.is_empty() && found.clashes.is_empty() {
        report.problems.push(format!(
            "{area}: no scenes in {}",
            layout.scenes.join(area).display()
        ));
        return Ok(());
    }
    for scene in scenes {
        let name = format!("{area}/{}", scene.stem);
        let verdict = env
            .render(scene, &env.renders().join(area).join(&scene.stem))
            .and_then(|render| {
                let filtered_images = area == "image" && scene.kind == scenes::SceneKind::Frame;
                let rounding = Rounding::for_scene(&render.adapter, filtered_images);
                report.adapters.insert(render.adapter);
                judge(&layout.golden(area, &scene.stem), &render.png, rounding, bless)
            });
        match verdict {
            Ok(Verdict::Pass(comparison)) => println!("png {name}: pass ({})", comparison.describe()),
            Ok(Verdict::Blessed(what)) => println!("png {name}: blessed ({what})"),
            Ok(Verdict::Fail(why)) => {
                println!("png {name}: FAIL");
                report.problems.push(format!("{name}: {why}"));
            }
            Err(err) => {
                println!("png {name}: FAIL");
                report.problems.push(format!("{name}: {err:#}"));
            }
        }
    }
    for clash in &found.clashes {
        report.problems.push(format!(
            "{area}/{}: its name differs only in case from a golden or failure image of this area, which is \
             the same file where case is ignored (macOS, Windows); rename or remove it",
            file_name(clash)
        ));
    }
    for orphan in found.orphans {
        let stem = file_stem(&orphan);
        if bless {
            fs::remove_file(&orphan).with_context(|| format!("cannot remove {}", orphan.display()))?;
            FailureImages::of(&orphan).remove()?;
            println!("png {area}/{stem}: removed its golden, the scene is gone");
        } else {
            report.problems.push(format!(
                "{area}/{stem}: {} has no scene; `cargo xtask png --bless {area}` removes it",
                orphan.display()
            ));
        }
    }
    Ok(())
}

#[derive(Debug)]
enum Verdict {
    Pass(Comparison),
    Blessed(String),
    Fail(String),
}

/// Lavapipe repeats pixel for pixel, so blessing records even changes within tolerance.
fn judge(golden: &Path, render: &Path, rounding: Rounding, bless: bool) -> Result<Verdict> {
    let failure = FailureImages::of(golden);
    failure.remove()?;
    let actual = Image::read(render)?;
    let expected = golden.is_file().then(|| Image::read(golden));
    let mismatch = match &expected {
        None => "no golden yet".to_owned(),
        Some(Err(err)) => format!("{err:#}"),
        Some(Ok(expected)) => match compare(expected, &actual, rounding) {
            Some(comparison) if comparison.differing == 0 || (comparison.passes() && !bless) => {
                return Ok(Verdict::Pass(comparison));
            }
            Some(comparison) => comparison.describe(),
            None => format!(
                "the render is {}x{}, its golden {}x{}",
                actual.width, actual.height, expected.width, expected.height
            ),
        },
    };
    if bless {
        replace(render, golden)?;
        return Ok(Verdict::Blessed(match expected {
            None => "new".to_owned(),
            Some(_) => format!("changed: {mismatch}"),
        }));
    }
    replace(render, &failure.actual)?;
    let mut written = failure.actual.display().to_string();
    if let Some(Ok(expected)) = &expected
        && let Some(diff) = diff_image(expected, &actual)
    {
        diff.write(&failure.diff)?;
        written = format!("{written} and {}", failure.diff.display());
    }
    Ok(Verdict::Fail(format!(
        "{mismatch}; wrote {written}{}",
        if expected.is_none() {
            "; `--bless` makes the render the golden"
        } else {
            ""
        }
    )))
}

struct FailureImages {
    actual: PathBuf,
    diff: PathBuf,
}

impl FailureImages {
    fn of(golden: &Path) -> FailureImages {
        FailureImages {
            actual: golden.with_extension("actual.png"),
            diff: golden.with_extension("diff.png"),
        }
    }

    fn remove(&self) -> Result<()> {
        for path in [&self.actual, &self.diff] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err).with_context(|| format!("cannot remove {}", path.display())),
            }
        }
        Ok(())
    }
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("cannot list {}", dir.display())),
    };
    let mut paths = listing
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()
        .with_context(|| format!("cannot list {}", dir.display()))?;
    paths.sort();
    Ok(paths)
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn replace(from: &Path, to: &Path) -> Result<()> {
    let bytes = fs::read(from).with_context(|| format!("cannot read {}", from.display()))?;
    write_file(to, &bytes)
}

/// Replace atomically so concurrent readers and interrupted runs never see half a golden.
fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.part", std::process::id()));
    let partial = path.with_file_name(name);
    fs::write(&partial, bytes).with_context(|| format!("cannot write {}", partial.display()))?;
    fs::rename(&partial, path).with_context(|| format!("cannot replace {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::UsageError;

    #[test]
    fn arguments_are_checked_before_the_adapter() {
        let repo = Repo::locate().unwrap();
        for args in [
            &["--self-test", "--all"][..],
            &["--self-test", "--bless"],
            &["--self-test", "slice"],
            &[],
            &["--bless"],
            &["--all", "slice"],
            &["--bless", "--all", "slice"],
            &["--fast"],
            &["../etc"],
            &["--bless", "../etc"],
        ] {
            let args = Args::new(args.iter().map(|arg| (*arg).to_owned()).collect());
            let err = run_on(&repo, args, || panic!("the adapter was looked at")).unwrap_err();
            assert!(err.downcast_ref::<UsageError>().is_some(), "{err:#}");
        }
        let args = Args::new(vec!["--bless".to_owned(), "slice".to_owned()]);
        let err = run_on(&repo, args, || Adapter::Default).unwrap_err();
        assert!(format!("{err:#}").contains("blessing needs lavapipe"), "{err:#}");
        may_bless_on(&Adapter::Lavapipe(PathBuf::from("/lvp_icd.json"))).unwrap();
    }
}
