// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Fontification benchmarks count published snapshots as frames. Holding whole-file
//! results isolates chunk highlighting. Once released, the whole-file tree supplies
//! the reference colours for the edits.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod support;

#[path = "../../ned-lang/tests/fontify/corpus.rs"]
mod corpus;

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ned_app::runtime::{StartupInfo, StartupPlan};
use ned_base::InputSeq;
use ned_base::budget::bench_report;
use ned_display::{Rgba, Snapshot};
use support::Private;
use support::core::{CoreUi, echo_text, rows, view_rows};

const BYTES: usize = 10 * 1024 * 1024;

const PREAMBLE: &str = "// Item 0: what the first screen holds.\n\
static const char* name_0 = \"item 0: \\\"quoted\\\"\\n\";\n\
int compute_0(int a, int b) {\n    return a * 2 + b; // scaled\n}\n\n";

fn source() -> String {
    format!("{PREAMBLE}{}", corpus::cpp_corpus(BYTES))
}

const INIT: &str = r#"
ned.command.define("bench-hold", { doc = "Hold whole-file parse results.",
  run = function() ned.syntax.hold { full = true } end })
ned.command.define("bench-release", { doc = "Release held parse results.",
  run = function() ned.syntax.hold {} end })
ned.keymap.set("global", "<f5>", "bench-hold")
ned.keymap.set("global", "<f6>", "bench-release")
"#;

fn goto(key: &str, name: &str, at: usize) -> String {
    format!(
        "ned.command.define({name:?}, {{ doc = \"Point to a bench place.\",\n  run = function() \
         ned.view.current():set_selections({{ {at} }}) end }})\nned.keymap.set(\"global\", {key:?}, {name:?})\n"
    )
}

fn default_fg(s: &Snapshot) -> Rgba {
    s.styles.default_style().fg
}

/// The colour of the first byte of the first `needle` in the window's rows.
fn colour_of(s: &Snapshot, needle: &str) -> Option<Rgba> {
    rows(s).into_iter().find_map(|(text, colours)| {
        let at = text.find(needle)?;
        colours.get(at).copied().flatten()
    })
}

/// The colours of the bytes of the first `needle` in the window's rows.
fn colours_of(s: &Snapshot, needle: &str) -> Option<Vec<Option<Rgba>>> {
    rows(s).into_iter().find_map(|(text, colours)| {
        let at = text.find(needle)?;
        Some(colours[at..(at + needle.len()).min(colours.len())].to_vec())
    })
}

/// Only a tree colours the function name.
fn tree_painted(s: &Snapshot) -> bool {
    colour_of(s, "compute_").is_some_and(|c| c != default_fg(s))
}

fn start(what: &str, source: &str, init: &str) -> (Private, CoreUi) {
    let private = Private::new(what).expect("a private directory");
    private.with_area_keys().expect("Emacs settings");
    private.init_lua(&format!("{INIT}{init}")).expect("init.lua");
    let file = private.file("big.cpp", source).expect("the corpus");
    let plan = StartupPlan {
        info: StartupInfo::default(),
        files: vec![file.into()],
        notice: None,
    };
    let core = CoreUi::start(&private, plan, Box::new(|_| {}));
    (private, core)
}

fn visit_lua(key: &str, path: &std::path::Path) -> String {
    format!(
        "ned.command.define(\"bench-visit\", {{ doc = \"Visit the heavy file.\",\n  run = function() \
         ned.spawn(function() ned.view.current():set_buffer(ned.buffer.visit({:?})) end) end }})\n\
         ned.keymap.set(\"global\", {key:?}, \"bench-visit\")\n",
        path.display().to_string()
    )
}

const WARM: &str = "const char* warm = R\"glsl(\n// warm\nvoid main() {}\n)glsl\";\n";

/// Wait for the embedded GLSL comment to warm up both C++ and GLSL.
fn start_warm(what: &str, name: &str, source: &str, init: &str) -> (Private, CoreUi) {
    let private = Private::new(what).expect("a private directory");
    let big = private.file(name, source).expect("the corpus");
    let warm = private.file("warm.cpp", WARM).expect("a small file");
    private.with_area_keys().expect("Emacs settings");
    private
        .init_lua(&format!("{INIT}{init}{}", visit_lua("<f10>", &big)))
        .expect("init.lua");
    let plan = StartupPlan {
        info: StartupInfo::default(),
        files: vec![warm.into()],
        notice: None,
    };
    let mut core = CoreUi::start(&private, plan, Box::new(|_| {}));
    core.wait(|s| {
        matches!(
            (colour_of(s, "// warm"), colour_of(s, "R\"glsl(")),
            (Some(comment), Some(string)) if comment != string
        )
    });
    let seq = core.keys("<f10>");
    core.wait(|s| s.input_seq >= seq && rows(s).iter().any(|(text, _)| text.contains("compute_")));
    (private, core)
}

fn shown(core: &mut CoreUi, seq: InputSeq) -> Arc<Snapshot> {
    core.wait(|s| s.input_seq >= seq)
}

/// Include every construct the syntax table colours so a new colour identifies a tree.
const CONSTRUCTS: &str = "// The constructs.\n/** doc */\nconst char* s = \"str\\n\";\nchar c = 'x';\nint compute_0() { return 0; }\n";

fn table_colours(s: &Snapshot) -> Vec<Rgba> {
    let mut out = Vec::new();
    for needle in ["// The constructs.", "/** doc", "\"str", "\\n", "'x'"] {
        if let Some(colour) = colour_of(s, needle)
            && !out.contains(&colour)
        {
            out.push(colour);
        }
    }
    out
}

fn tree_coloured(s: &Snapshot, table: &[Rgba]) -> bool {
    let default = default_fg(s);
    rows(s).iter().any(|(_, colours)| {
        colours
            .iter()
            .flatten()
            .any(|c| *c != default && !table.contains(c))
    })
}

fn comment_uncoloured(s: &Snapshot) -> bool {
    let default = default_fg(s);
    rows(s).iter().any(|(text, colours)| {
        let trimmed = text.trim_start();
        let at = text.len() - trimmed.len();
        trimmed.starts_with("//") && colours.get(at).copied().flatten().is_none_or(|c| c == default)
    })
}

fn b42_corpora() -> Vec<(&'static str, &'static str, String)> {
    vec![
        ("cpp_corpus", "corpus.cpp", source()),
        ("cpp_unity", "unity.cpp", corpus::cpp_unity(BYTES)),
        ("cpp_tables", "tables.cpp", corpus::cpp_tables(BYTES)),
        (
            "one_line_json",
            "min.json",
            corpus::one_line_json(5 * 1024 * 1024),
        ),
    ]
}

/// Avoid brackets so show-paren cannot be mistaken for syntax highlighting.
fn jump_target(text: &str, at: usize) -> usize {
    let line = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let from = if at - line > 4 * 1024 { at } else { line };
    from + text[from..]
        .find(|c: char| c.is_ascii_alphanumeric())
        .unwrap_or(0)
}

const CHECKPOINTS_LUA: &str = r#"
ned.command.define("bench-checkpoints", { doc = "Say how many checkpoint builds landed.",
  run = function() ned.message("checkpoints " .. ned.syntax.stats().checkpoint_builds_landed) end })
ned.keymap.set("global", "<f3>", "bench-checkpoints")
"#;

/// Wait for checkpoints to cover the jump target.
fn wait_checkpoints(core: &mut CoreUi) {
    let started = Instant::now();
    loop {
        let seq = core.keys("<f3>");
        let said = core.wait(|s| s.input_seq >= seq && echo_text(s).contains("checkpoints "));
        if !echo_text(&said).contains("checkpoints 0") {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "no checkpoints");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Time to tree colours and number of earlier snapshots with an uncoloured comment.
fn until_tree_faces(core: &mut CoreUi, first: Arc<Snapshot>, table: &[Rgba]) -> (Duration, u32) {
    let shown_at = Instant::now();
    let mut uncoloured = 0;
    let mut last = first;
    while !tree_coloured(&last, table) {
        uncoloured += u32::from(comment_uncoloured(&last));
        let seq = last.seq;
        last = core.wait(|s| s.seq > seq);
    }
    (shown_at.elapsed(), uncoloured)
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B42"]
fn b42_first_colours() {
    for (name, file, text) in b42_corpora() {
        let private = Private::new(&format!("fontify-b42-{name}")).expect("a private directory");
        let big = private.file(file, &text).expect("the corpus");
        let warm = private.file("warm.cpp", CONSTRUCTS).expect("a small file");
        private.with_area_keys().expect("Emacs settings");
        let middle = jump_target(&text, text.len() / 2);
        let end = jump_target(&text, text.len() - 200);
        private
            .init_lua(&format!(
                "{INIT}{CHECKPOINTS_LUA}{}{}{}",
                visit_lua("<f7>", &big),
                goto("<f11>", "bench-middle", middle),
                goto("<f12>", "bench-end", end),
            ))
            .expect("init.lua");
        let plan = StartupPlan {
            info: StartupInfo::default(),
            files: vec![warm.into()],
            notice: None,
        };
        let mut core = CoreUi::start(&private, plan, Box::new(|_| {}));
        let warmed = core.wait(tree_painted);
        let table = table_colours(&warmed);
        let first_row: String = text.chars().take(16).collect();
        core.keys("<f5>");
        let seq = core.keys("<f7>");
        let first =
            core.wait(|s| s.input_seq >= seq && rows(s).iter().any(|(row, _)| row.starts_with(&first_row)));
        let (took, uncoloured) = until_tree_faces(&mut core, first, &table);
        report(name, "top", took, uncoloured);
        wait_checkpoints(&mut core);
        for (key, leg) in [("<f11>", "middle"), ("<f12>", "end")] {
            let seq = core.keys(key);
            let first = shown(&mut core, seq);
            let (took, uncoloured) = until_tree_faces(&mut core, first, &table);
            report(name, leg, took, uncoloured);
        }
    }
}

fn report(corpus: &str, leg: &str, took: Duration, uncoloured: u32) {
    println!("B42 {corpus} {leg}: tree faces after {took:?}, {uncoloured} frames without table faces");
    bench_report("B42", "first_tree_faces", took.as_secs_f64() * 1e3, "ms");
    bench_report(
        "B42",
        "first_frames_without_table_faces",
        f64::from(uncoloured),
        "frames",
    );
}

const SMALL: usize = 100 * 1024;

const ROUNDS: [(Duration, &str); 2] = [
    (Duration::from_millis(100), "B43a"),
    (Duration::from_millis(50), "B43b"),
];

#[derive(Clone, Copy)]
enum Settle {
    /// Wait for the viewport chunk so it cannot arrive mid-trial.
    Chunks,
    Shown,
}

/// About 4 KiB.
const LONG_COMMENT_LINES: usize = 110;

/// About 3 KiB into the comment.
const LONG_COMMENT_PLACE: usize = 83;

const CURSOR_LINES: usize = 80;

fn places_source(bytes: usize) -> String {
    format!(
        "{PREAMBLE}{}{}{}",
        places_text(ROUNDS[0].1),
        places_text(ROUNDS[1].1),
        corpus::cpp_corpus(bytes)
    )
}

fn places_text(tag: &str) -> String {
    let mut out = format!(
        "// {tag}: the places of B43.\n\
         int separated_{tag} = 1'000'000;\n\
         #if 0\n\
         The prose's apostrophe.\n\
         #endif\n\
         const char* raw_{tag} = R\"x(a \"raw\" string with // in it)x\";\n\
         int end_line_{tag} = 1; // {tag} the end of a line comment\n\
         int mid_line_{tag} = 2; // {tag} the middle of a line comment\n\
         int end_block_{tag} = 3; /* {tag} the end of a block comment */\n\
         int mid_block_{tag} = 4; /* {tag} the middle of a block comment */\n\
         int out_{tag} = 5;\n\
         static const char* escaped_{tag} = \"{tag} a tab\\t, a quote \\\" and a line\\n\";\n\
         int new_comment_{tag} = 6;\n\
         /*\n"
    );
    for i in 0..LONG_COMMENT_LINES {
        let _ = writeln!(out, "   line {i} of the long comment {tag}");
    }
    let _ = write!(out, "*/\nconst char* shader_{tag} = R\"glsl(\n");
    for i in 0..20 {
        let _ = writeln!(out, "    // {tag} not a comment {i}");
    }
    let _ = write!(out, ")glsl\";\nint long_{tag}[] = {{");
    let line = out.len();
    for n in 0.. {
        if out.len() - line >= 16 * 1024 {
            break;
        }
        let _ = write!(out, "{n}, ");
    }
    let _ = writeln!(out, "}}; // {tag} the end of a long line");
    for i in 0..CURSOR_LINES {
        let _ = writeln!(out, "int cursors_{i:02}_{tag} = {i};");
    }
    let _ = write!(
        out,
        "int new_view_{tag} = 7;\n\
         int below_{tag} = 8; // {tag} below the edit, in a second view\n\
         static const char* below_string_{tag} = \"{tag} \\\"below\\\" it too\";\n"
    );
    out
}

/// Match `before`, typed text and `after` across rows, allowing for auto-indent.
/// A fixed needle checks `before` alone in the adjacent window.
#[derive(Clone)]
struct Needle {
    before: String,
    after: String,
    fixed: bool,
    /// Unique text used to find the line again after typing.
    landmark: String,
    /// Skip the prefix on an inserted line that only a tree colours (B44).
    check_before: bool,
}

impl Needle {
    fn around(before: impl Into<String>, after: impl Into<String>, landmark: impl Into<String>) -> Self {
        Self {
            before: before.into(),
            after: after.into(),
            fixed: false,
            landmark: landmark.into(),
            check_before: true,
        }
    }

    fn beside(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            before: text.clone(),
            after: String::new(),
            fixed: true,
            landmark: text,
            check_before: true,
        }
    }
}

/// `from` is the byte count at which final colours apply, e.g. after the second `/`.
struct Place {
    name: &'static str,
    lua: String,
    keys: &'static str,
    typed: &'static str,
    from: usize,
    needles: Vec<Needle>,
}

fn places(tag: &str, scroll: usize) -> Vec<Place> {
    let inside = |name, before: String, after: &str| Place {
        name,
        lua: format!("point(past({before:?}))"),
        keys: "",
        typed: " typed",
        from: 1,
        needles: vec![Needle::around(before.clone(), after, before)],
    };
    let below = |name, lua: String, line: String| Place {
        name,
        lua,
        keys: "RET",
        typed: "// note",
        from: 2,
        needles: vec![Needle::around(line.clone(), "", line)],
    };
    let long_comment = format!("line {LONG_COMMENT_PLACE} of the long comment {tag}");
    let cursor_lines: Vec<String> = (0..CURSOR_LINES)
        .map(|i| format!("int cursors_{i:02}_{tag} = {i};"))
        .collect();
    let new_comment = format!("int new_comment_{tag} = 6;");
    let new_view = format!("int new_view_{tag} = 7;");
    let far = format!("int far_{tag} = 9;");
    let mut second_view = below(
        "a second view below an edit",
        format!("beside({new_view:?}, {:?})", format!("int below_{tag} = 8;")),
        new_view,
    );
    second_view.needles.extend([
        Needle::beside(format!(
            "int below_{tag} = 8; // {tag} below the edit, in a second view"
        )),
        Needle::beside(format!(
            "static const char* below_string_{tag} = \"{tag} \\\"below\\\" it too\";"
        )),
    ]);
    vec![
        inside(
            "the end of a // comment",
            format!("// {tag} the end of a line comment"),
            "",
        ),
        inside(
            "the middle of a // comment",
            format!("// {tag} the middle"),
            " of a line comment",
        ),
        inside(
            "the end of a /* */ comment",
            format!("/* {tag} the end of a block comment"),
            " */",
        ),
        inside(
            "the middle of a /* */ comment",
            format!("/* {tag} the middle"),
            " of a block comment */",
        ),
        below(
            "a new // comment",
            format!("point(past({new_comment:?}))"),
            new_comment,
        ),
        Place {
            name: "a line commented out",
            lua: format!("point(start({:?}))", format!("int out_{tag} = 5;")),
            keys: "",
            typed: "// ",
            from: 2,
            needles: vec![Needle::around(
                "",
                format!("int out_{tag} = 5;"),
                format!("int out_{tag} = 5;"),
            )],
        },
        inside(
            "a closed string with escapes",
            format!("\"{tag} a tab\\t"),
            ", a quote \\\" and a line\\n\";",
        ),
        Place {
            name: "3 KiB into a 4 KiB block comment",
            lua: format!("point(start({long_comment:?}) + 14)"),
            keys: "",
            typed: " typed",
            from: 1,
            needles: vec![Needle::around(
                &long_comment[..14],
                &long_comment[14..],
                format!("{} typed{}", &long_comment[..14], &long_comment[14..]),
            )],
        },
        inside(
            "a raw string holding // lines",
            format!("// {tag} not a comment 7"),
            "",
        ),
        inside(
            "the end of a 16 KB line",
            format!("// {tag} the end of a long line"),
            "",
        ),
        Place {
            name: "80 lines commented out at once",
            lua: format!("cursors({:?}, {CURSOR_LINES})", cursor_lines[0]),
            keys: "",
            typed: "// ",
            from: 2,
            needles: cursor_lines
                .into_iter()
                .map(|line| Needle::around("", line.clone(), line))
                .collect(),
        },
        second_view,
        Place {
            needles: vec![Needle {
                check_before: false,
                ..Needle::around(far.clone(), "", far.clone())
            }],
            ..below(
                "a view reached by a long scroll",
                format!("scrolled({scroll}, {far:?})"),
                far,
            )
        },
    ]
}

fn rounds(source: &str) -> Vec<(Duration, Vec<Place>)> {
    let scroll = source.matches('\n').count() * 2 / 5;
    ROUNDS
        .iter()
        .map(|&(pace, tag)| (pace, places(tag, scroll)))
        .collect()
}

const PLACES_LUA: &str = r#"
local places, finals, next_place, next_final = {}, {}, 0, 0
local function text() return ned.buffer.current():text() end
local function start(marker) return text():find(marker, 1, true) - 1 end
local function past(marker) local _, to = text():find(marker, 1, true) return to end
local function point(p)
  local view = ned.view.current()
  ned.window.delete_others(view)
  view:set_selections({ p })
end
local function cursors(first, n)
  local t, p, list = text(), start(first), {}
  for i = 1, n do
    list[i] = p
    p = t:find("\n", p + 1, true)
  end
  point(list[1])
  local view = ned.view.current()
  view:set_selections(list)
  view:recenter()
end
local function beside(marker, other)
  point(past(marker))
  local view = ned.view.current()
  view:split("below"):set_selections({ start(other) })
  view:select()
end
local function scrolled(rows, marker)
  local view = ned.view.current()
  ned.window.delete_others(view)
  view:scroll(rows)
  local blank = text():find("\n\n", view:selections()[1].head + 1, true)
  ned.buffer.current():insert(blank, marker)
  view:set_selections({ blank + #marker })
end
ned.command.define("bench-next", { doc = "Go to the next place of B43.",
  run = function() next_place = next_place + 1; places[next_place]() end })
ned.command.define("bench-final", { doc = "Show the next needle of B43.",
  run = function() next_final = next_final + 1; point(start(finals[next_final])) end })
ned.command.define("bench-fresh", { doc = "Say whether the whole-file tree is of the text.",
  run = function()
    local state = ned.syntax.state()
    local fresh = state and not state.parsing and state.version == ned.buffer.current().version
    ned.message(fresh and "tree fresh" or "tree stale")
  end })
ned.command.define("bench-settled", { doc = "Say whether a view waits for a viewport chunk.",
  run = function() ned.message(ned.syntax.views_settled() and "views settled" or "views waiting") end })
ned.keymap.set("global", "<f4>", "bench-settled")
ned.keymap.set("global", "<f7>", "bench-next")
ned.keymap.set("global", "<f8>", "bench-final")
ned.keymap.set("global", "<f9>", "bench-fresh")
"#;

fn places_init(rounds: &[(Duration, Vec<Place>)]) -> String {
    let mut lua = String::from(PLACES_LUA);
    for place in rounds.iter().flat_map(|(_, places)| places) {
        let _ = writeln!(lua, "places[#places + 1] = function() {} end", place.lua);
        for needle in &place.needles {
            let _ = writeln!(lua, "finals[#finals + 1] = {:?}", needle.landmark);
        }
    }
    lua
}

/// Joined rows with one colour per byte.
type Joined = (String, Vec<Option<Rgba>>);

fn joined(s: &Snapshot, selected: bool) -> Joined {
    let mut joined = (String::new(), Vec::new());
    for (text, colours) in view_rows(s, selected) {
        joined.0.push_str(&text);
        joined.1.extend(colours);
    }
    joined
}

fn needle_colours(rows: &Joined, needle: &Needle, typed: &str) -> Option<Vec<Option<Rgba>>> {
    let (text, colours) = rows;
    let rest = if needle.fixed {
        String::new()
    } else {
        format!("{typed}{}", needle.after)
    };
    if needle.before.is_empty() {
        let at = text.find(&rest)?;
        return Some(colours[at..at + rest.len()].to_vec());
    }
    let mut from = 0;
    while let Some(found) = text[from..].find(&needle.before) {
        let at = from + found;
        let end = at + needle.before.len();
        let blanks = text[end..].len() - text[end..].trim_start_matches(' ').len();
        let next = [end, end + blanks]
            .into_iter()
            .find(|&next| text[next..].starts_with(&rest));
        if let Some(next) = next {
            let mut seen = colours[at..end].to_vec();
            seen.extend_from_slice(&colours[next..next + rest.len()]);
            return Some(seen);
        }
        from = at + 1;
    }
    None
}

struct Frame {
    typed: usize,
    /// One entry per needle, with `None` if the frame did not show it.
    colours: Vec<Option<Vec<Option<Rgba>>>>,
}

fn frame(s: &Snapshot, place: &Place, typed: &str) -> Frame {
    let (selected, beside) = (joined(s, true), joined(s, false));
    let colours = place
        .needles
        .iter()
        .map(|needle| needle_colours(if needle.fixed { &beside } else { &selected }, needle, typed))
        .collect();
    Frame {
        typed: typed.len(),
        colours,
    }
}

struct Trial {
    place: &'static str,
    needles: Vec<Needle>,
    typed: String,
    from: usize,
    frames: Vec<Frame>,
}

/// Record frames between keys too, since chunk trees can arrive then.
fn type_trial(
    core: &mut CoreUi,
    place: &Place,
    pace: Duration,
    check: bool,
    key_core: &mut Vec<u64>,
) -> Trial {
    let frames = RefCell::new(Vec::new());
    let mut typed = String::new();
    for c in place.typed.chars() {
        let seq = core.type_text(&c.to_string());
        let sent = Instant::now();
        typed.push(c);
        let snap = shown(core, seq);
        key_core.push(snap.times.built.saturating_sub(snap.times.core_start));
        if !check {
            thread::sleep(pace.saturating_sub(sent.elapsed()));
            continue;
        }
        let seen = Cell::new(snap.seq);
        frames.borrow_mut().push(frame(&snap, place, &typed));
        core.wait(|s| {
            if s.seq != seen.get() {
                seen.set(s.seq);
                frames.borrow_mut().push(frame(s, place, &typed));
            }
            sent.elapsed() >= pace
        });
    }
    Trial {
        place: place.name,
        needles: place.needles.clone(),
        typed,
        from: place.from,
        frames: frames.into_inner(),
    }
}

fn typed_rounds(
    core: &mut CoreUi,
    rounds: &[(Duration, Vec<Place>)],
    (check, settle): (bool, Settle),
) -> (Vec<Trial>, Vec<u64>) {
    let mut key_core = Vec::new();
    let mut trials = Vec::new();
    for (pace, places) in rounds {
        let seq = core.keys("<f5>");
        shown(core, seq);
        for place in places {
            let mut seq = core.keys("<f7>");
            if !place.keys.is_empty() {
                seq = core.keys(place.keys);
            }
            shown(core, seq);
            if let Settle::Chunks = settle {
                wait_settled(core);
            }
            trials.push(type_trial(core, place, *pace, check, &mut key_core));
        }
        let seq = core.keys("<f6>");
        shown(core, seq);
    }
    (trials, key_core)
}

fn wait_settled(core: &mut CoreUi) {
    let started = Instant::now();
    loop {
        let seq = core.keys("<f4>");
        let said = core.wait(|s| s.input_seq >= seq && echo_text(s).contains("views "));
        if echo_text(&said).contains("views settled") {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the views still wait for a chunk after 60 s"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_fresh(core: &mut CoreUi) {
    let started = Instant::now();
    loop {
        let seq = core.keys("<f9>");
        let said = core.wait(|s| s.input_seq >= seq && echo_text(s).contains("tree "));
        if echo_text(&said).contains("tree fresh") {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "no whole-file tree of the text in 120 s"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn palette(colours: &[Option<Rgba>]) -> String {
    let mut runs: Vec<(Option<Rgba>, usize)> = Vec::new();
    for &c in colours {
        match runs.last_mut() {
            Some((last, n)) if *last == c => *n += 1,
            _ => runs.push((c, 1)),
        }
    }
    runs.iter()
        .map(|(c, n)| match c {
            Some(c) => format!("#{:02x}{:02x}{:02x}×{n}", c.r, c.g, c.b),
            None => format!("-×{n}"),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Compare the suffix at the end of `last`, past any text still to be typed.
fn differs(needle: &Needle, colours: &[Option<Rgba>], typed: usize, last: &[Option<Rgba>]) -> bool {
    if needle.fixed {
        return colours != last;
    }
    let checked = if needle.check_before {
        0
    } else {
        needle.before.len()
    };
    let head = needle.before.len() + typed;
    let tail = needle.after.len();
    colours.len() != head + tail
        || last.len() < head + tail
        || colours[checked..head] != last[checked..head]
        || colours[head..] != last[last.len() - tail..]
}

/// Visit needles in `places_init` order to match the Lua `bench-final` sequence.
fn judge(core: &mut CoreUi, trials: &[Trial], what: &str) -> u32 {
    let seq = core.keys("<f6>");
    shown(core, seq);
    wait_fresh(core);
    let mut wrong = 0;
    for trial in trials {
        let finals: Vec<Vec<Option<Rgba>>> = trial
            .needles
            .iter()
            .map(|needle| {
                let seq = core.keys("<f8>");
                let snap = shown(core, seq);
                let landed = Needle {
                    fixed: false,
                    ..needle.clone()
                };
                let rows = joined(&snap, true);
                needle_colours(&rows, &landed, if needle.fixed { "" } else { &trial.typed }).unwrap_or_else(
                    || {
                        panic!(
                            "{what}, {}: {:?} not shown in {:?} (echo {:?})",
                            trial.place,
                            needle.before,
                            rows.0,
                            echo_text(&snap)
                        )
                    },
                )
            })
            .collect();
        for (k, frame) in trial.frames.iter().enumerate() {
            assert!(
                frame.colours.iter().any(Option::is_some),
                "{what}, {}: frame {k} shows none of its text",
                trial.place
            );
            if frame.typed < trial.from {
                continue;
            }
            let other =
                trial
                    .needles
                    .iter()
                    .zip(&frame.colours)
                    .zip(&finals)
                    .find(|((needle, colours), last)| {
                        colours
                            .as_ref()
                            .is_some_and(|colours| differs(needle, colours, frame.typed, last))
                    });
            if let Some(((needle, colours), last)) = other {
                eprintln!(
                    "B43: {what}, {}: frame {k} ({} bytes typed) drew {:?} as {}, not {}",
                    trial.place,
                    frame.typed,
                    needle.before,
                    palette(colours.as_deref().unwrap_or_default()),
                    palette(last)
                );
                wrong += 1;
            }
        }
    }
    wrong
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B43"]
fn b43_typed_comment() {
    let mut wrong = 0;
    let mut key_core = Vec::new();
    for (bytes, what) in [(BYTES, "10 MB"), (SMALL, "100 KB")] {
        let source = places_source(bytes);
        let rounds = rounds(&source);
        let (_private, mut core) = start_warm(
            &format!("fontify-b43-{bytes}"),
            "big.cpp",
            &source,
            &places_init(&rounds),
        );
        core.wait(tree_painted);
        let (trials, keys) = typed_rounds(&mut core, &rounds, (true, Settle::Chunks));
        wrong += judge(&mut core, &trials, what);
        if bytes == BYTES {
            key_core = keys;
        }
    }
    // Replay the same edits as plain text to estimate the cost of syntax highlighting.
    let source = places_source(BYTES);
    let rounds = rounds(&source);
    let (_plain_private, mut plain) =
        start_warm("fontify-b43-plain", "big.txt", &source, &places_init(&rounds));
    let (_, plain_core) = typed_rounds(&mut plain, &rounds, (false, Settle::Shown));
    let (median, plain_median) = (median_us(key_core), median_us(plain_core));
    bench_report("B43", "frames_other_colour", f64::from(wrong), "frames");
    bench_report("B43", "key_core", median / 1e3, "ms");
    bench_report("B43", "key_syntax", (median - plain_median).max(0.0) / 1e3, "ms");
}

fn median_us(mut times: Vec<u64>) -> f64 {
    times.sort_unstable();
    times.get(times.len() / 2).copied().unwrap_or(0) as f64
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B44"]
fn b44_typed_code() {
    let source = source();
    let mut places: Vec<usize> = source
        .match_indices("int compute_")
        .take(5)
        .map(|(at, _)| at + source[at..].find('\n').expect("a line end"))
        .collect();
    // Work upwards so edits leave the remaining offsets intact.
    places.reverse();
    let init: String = places
        .iter()
        .enumerate()
        .map(|(i, &at)| goto(&format!("<f{}>", 7 + i), &format!("bench-place-{i}"), at))
        .collect();
    let (_private, mut core) = start("fontify-b44", &source, &init);
    let ready = core.wait(|s| tree_painted(s) && colour_of(s, "static const").is_some());
    let keyword = colours_of(&ready, "static const")
        .and_then(|c| c[7])
        .expect("the keyword's colour");
    let seq = core.keys("<f5>");
    shown(&mut core, seq);
    let mut landed = Vec::new();
    for i in 0..places.len() {
        let seq = core.keys(&format!("<f{}> RET", 7 + i));
        shown(&mut core, seq);
        let line = format!("const int value_{i} = {i};");
        let seq = core.type_text(&line);
        let sent = Instant::now();
        shown(&mut core, seq);
        core.wait(|s| {
            rows(s).iter().any(|(text, colours)| {
                let at = text.len() - text.trim_start().len();
                text.trim_start() == line && colours.get(at).copied().flatten() == Some(keyword)
            })
        });
        landed.push(sent.elapsed());
    }
    landed.sort_unstable();
    let quantile = |q: f64| landed[((landed.len() - 1) as f64 * q).round() as usize];
    bench_report(
        "B44",
        "edit_chunk_landed_p50",
        quantile(0.5).as_secs_f64() * 1e3,
        "ms",
    );
    bench_report(
        "B44",
        "edit_chunk_landed_p99",
        quantile(0.99).as_secs_f64() * 1e3,
        "ms",
    );
}
