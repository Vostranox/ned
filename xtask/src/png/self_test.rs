// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Render the same frame twice to check determinism and exercise the PNG comparison.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

use super::FONTS_CONF;
use super::compare::{
    CHANNEL_TOLERANCE, DIFF_BEYOND, DIFF_WITHIN, Image, PIXELS_PER_DIFFERENCE, Rounding, compare, diff_image,
};
use super::render::{Adapter, RenderEnv, Renderers, scene_renderer};
use super::scenes::{Scene, SceneKind};
use crate::repo::Repo;
use crate::report::{self, Status};

/// Anti-aliased text gives hundreds of colours. The quads alone give about five.
const MIN_COLOURS: usize = 32;

const SYNTHETIC_SCENE: &str = r##"{
  "description": "cargo xtask png --self-test: rendered twice, the images must be identical",
  "cols": 48, "rows": 8, "clear": "#181818",
  "styles": [
    { "fg": "#c8c8d5" },
    { "fg": "#f0ca54", "weight": 700 },
    { "fg": "#95a99f", "italic": true },
    { "fg": "#181818", "bg": "#f0ca54" },
    { "fg": "#e4e4ef", "bg": "#453d41" }
  ],
  "views": [{
    "rect": [0, 0, 48, 7], "gutter": 3,
    "rows": [
      { "gutter": { "text": "1", "style": 2 }, "runs": [{ "text": "fn", "style": 1 }, { "text": " main() {" }] },
      { "gutter": { "text": "2", "style": 2 }, "runs": [{ "text": "    // offscreen, twice", "style": 2 }] },
      { "gutter": { "text": "3", "style": 2 }, "runs": [{ "text": "    let same = true;" }] },
      { "gutter": { "text": "4", "style": 2 }, "runs": [{ "text": "}" }] }
    ],
    "mode_line": { "runs": [{ "text": " self-test.rs   3:4", "style": 4 }], "extend": 4 },
    "cursors": [{ "row": 2, "col": 4, "shape": "box", "style": 3 }]
  }],
  "echo": { "rows": [{ "runs": [{ "text": "png --self-test" }] }] }
}
"##;

pub(super) fn run(repo: &Repo) -> Result<Status> {
    let renderer = scene_renderer(repo)?;
    let fonts = repo.path(FONTS_CONF);
    let renderers = Renderers {
        frame: Some(renderer),
        gui: None,
    };
    let mut env = RenderEnv::new(
        repo,
        renderers,
        fonts.is_file().then_some(fonts),
        Adapter::detect(),
    )?;
    println!("png: {}", env.adapter.describe());
    // Keep logs even when a timeout or missing adapter line aborts the test.
    let problems = self_test(&env, &env.renders().join("self-test")).inspect_err(|_| env.keep_renders());
    let problems = problems?;
    if !problems.is_empty() {
        env.keep_renders();
    }
    Ok(report::problems("png self-test", &problems))
}

fn self_test(env: &RenderEnv, dir: &Path) -> Result<Vec<String>> {
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let scene = Scene {
        stem: "synthetic".to_owned(),
        path: dir.join("synthetic.json"),
        kind: SceneKind::Frame,
    };
    fs::write(&scene.path, SYNTHETIC_SCENE)
        .with_context(|| format!("cannot write {}", scene.path.display()))?;
    let first = env.render(&scene, &dir.join("first"))?;
    let second = env.render(&scene, &dir.join("second"))?;
    println!("png: the renderer reported adapter {}", first.adapter);
    let (first, second) = (Image::read(&first.png)?, Image::read(&second.png)?);
    let mut problems = Vec::new();
    match compare(&first, &second, Rounding::None) {
        None => problems.push(format!(
            "the renders differ in size: {}x{} and {}x{}",
            first.width, first.height, second.width, second.height
        )),
        Some(comparison) if comparison.differing > 0 => {
            let diff = dir.join("diff.png");
            if let Some(image) = diff_image(&first, &second) {
                image.write(&diff)?;
            }
            problems.push(format!(
                "the two renders differ: {}; see {}",
                comparison.describe(),
                diff.display()
            ));
        }
        Some(_) => {}
    }
    let colours = first.colours();
    if colours < MIN_COLOURS {
        problems.push(format!(
            "the synthetic frame shows no text: {colours} distinct colour(s), where anti-aliased glyphs give \
             hundreds"
        ));
    }
    problems.extend(check_machinery(&first));
    if problems.is_empty() {
        println!(
            "png self-test: two renders of the synthetic frame ({}x{}, {colours} colours) are identical",
            first.width, first.height
        );
    }
    Ok(problems)
}

fn check_machinery(image: &Image) -> Vec<String> {
    let mut problems = Vec::new();
    match image.encode().and_then(|png| Image::decode(&png)) {
        Ok(decoded) if decoded == *image => {}
        Ok(_) => problems.push("a PNG round trip changed the pixels".to_owned()),
        Err(err) => problems.push(format!("a PNG round trip failed: {err:#}")),
    }
    let allowed = image.pixels().len() / PIXELS_PER_DIFFERENCE;
    let within = image.with_moved(allowed, CHANNEL_TOLERANCE);
    let beyond = image.with_moved(1, CHANNEL_TOLERANCE + 1);
    let cases = [
        (
            format!("{allowed} pixel(s) moved by {CHANNEL_TOLERANCE}"),
            &within,
            true,
        ),
        (
            format!("{} pixel(s) moved by {CHANNEL_TOLERANCE}", allowed + 1),
            &image.with_moved(allowed + 1, CHANNEL_TOLERANCE),
            false,
        ),
        (
            format!("a pixel moved by {}", CHANNEL_TOLERANCE + 1),
            &beyond,
            false,
        ),
        (
            "a recoloured text cell".to_owned(),
            &image.with_recoloured_cell(),
            false,
        ),
    ];
    for (change, changed, passes) in cases {
        if compare(image, changed, Rounding::None).is_none_or(|c| c.passes() != passes) {
            let verdict = if passes { "pass" } else { "fail" };
            problems.push(format!("{change} must {verdict}"));
        }
    }
    let marked = |changed: &Image, mark: [u8; 4]| {
        diff_image(image, changed).map_or(0, |diff| diff.pixels().iter().filter(|p| **p == mark).count())
    };
    if (marked(&within, DIFF_WITHIN), marked(&beyond, DIFF_BEYOND)) != (allowed, 1) {
        problems.push("the diff image marks the wrong pixels".to_owned());
    }
    problems
}
