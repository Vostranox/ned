// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use common::TestCore;
use ned_base::FaceId;
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::face::contrast::{DEFAULT_MINIMUM, MINIMUM_CONTRAST, contrast_ratio, oklab, wanted};
use ned_core::face::{self as faces, FaceRemap};
use ned_core::option::store::{self, SetRequest};
use ned_core::option::{OptScope, Source};
use ned_core::value::Value;
use ned_display::Rgba;

/// Git diffs and inline gutter hunks share the comparison's background colours.
const BACKGROUNDS: [&[&str]; 6] = [
    &["compare-added"],
    &["compare-removed"],
    &["compare-added", "compare-word-added"],
    &["compare-removed", "compare-word-removed"],
    &["diff-refine-added"],
    &["diff-refine-removed"],
];

/// The code faces, with the comment first and the text last (plain variables take its colour).
const FACES: [&str; 11] = [
    "syntax-comment",
    "syntax-doc",
    "syntax-keyword",
    "syntax-string",
    "syntax-type",
    "syntax-function-name",
    "syntax-number",
    "syntax-constant",
    "syntax-punctuation",
    "syntax-preprocessor",
    "syntax-variable-use",
];

fn drawn(ed: &mut Editor, stack: &[&str]) -> (Rgba, Rgba) {
    let ids: Vec<FaceId> = stack.iter().map(|n| ed.reg.faces.id(n).expect(n)).collect();
    let id = faces::realize(ed, &ids, &FaceRemap::default());
    let realizer = faces::realizer(ed);
    let style = *realizer.style(id).expect("realized");
    let page = realizer.style(faces::single(FaceId(0))).and_then(|s| s.bg);
    (style.fg, style.bg.or(page).expect("a background"))
}

fn on(ed: &mut Editor, bg: &[&str], face: &str) -> (Rgba, Rgba) {
    let mut stack = bg.to_vec();
    stack.push(face);
    drawn(ed, &stack)
}

fn set_minimum(cx: &mut Cx<'_>, minimum: f64) {
    let id = cx
        .editor()
        .reg
        .options
        .id(MINIMUM_CONTRAST.name)
        .expect("the option");
    store::set_now(
        cx,
        SetRequest {
            option: id,
            scope: OptScope::Global,
            value: Some(Value::Num(minimum)),
            source: Source::Session,
        },
    )
    .expect("a number");
}

/// Oklch's hue of `c` in radians, and its chroma.
fn hue(c: Rgba) -> (f64, f64) {
    let [_, a, b] = oklab(c);
    (b.atan2(a), a.hypot(b))
}

fn hue_distance(a: f64, b: f64) -> f64 {
    let difference = (a - b).abs();
    difference.min(std::f64::consts::TAU - difference)
}

fn audit(cx: &mut Cx<'_>, name: &str, failures: &mut Vec<String>) {
    faces::switch_theme(cx.editor(), name).expect("binds");
    set_minimum(cx, 0.0);
    let ed = cx.editor();
    let page: Vec<(Rgba, Rgba)> = FACES.iter().map(|f| drawn(ed, &[f])).collect();
    let raw: Vec<Vec<Rgba>> = BACKGROUNDS
        .iter()
        .map(|bg| FACES.iter().map(|f| on(ed, bg, f).0).collect())
        .collect();
    set_minimum(cx, DEFAULT_MINIMUM);
    let ed = cx.editor();
    for (bg, raw) in BACKGROUNDS.iter().zip(&raw) {
        let mut ratios = Vec::new();
        for ((face, &(fg, paper)), &theirs) in FACES.iter().zip(&page).zip(raw) {
            let (shown, under) = on(ed, bg, face);
            let ratio = contrast_ratio(shown, under);
            // Cap the target at the contrast attainable with black or white.
            let reach = contrast_ratio(Rgba::rgb(255, 255, 255), under)
                .max(contrast_ratio(Rgba::rgb(0, 0, 0), under));
            let want = wanted(contrast_ratio(fg, paper), DEFAULT_MINIMUM).min(reach - 0.1);
            if ratio < want - 0.01 {
                failures.push(format!("{name}: {face} on {bg:?} {ratio:.2}:1, under {want:.2}"));
            }
            let ((was, chroma), (now, _)) = (hue(theirs), hue(shown));
            if chroma > 0.02 && hue_distance(now, was) > 0.1 {
                failures.push(format!(
                    "{name}: {face} on {bg:?} changed its hue, {was:.2} to {now:.2}"
                ));
            }
            ratios.push(ratio);
        }
        let (comment, text) = (ratios[0], ratios[FACES.len() - 1]);
        if comment > text - 0.5 {
            failures.push(format!(
                "{name}: on {bg:?} the comment ({comment:.2}:1) is not dimmer than the text ({text:.2}:1)"
            ));
        }
    }
}

#[test]
fn code_reads_on_every_diff_background_of_every_bundled_theme() {
    let t = TestCore::new();
    t.core
        .update(|cx| {
            let mut failures = Vec::new();
            for name in faces::builtin_names() {
                audit(cx, name, &mut failures);
            }
            assert!(failures.is_empty(), "{}", failures.join("\n"));
        })
        .expect("the core");
}
