// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use golden::{bless, repo_path};
use ned_vt::{
    Effects, RenderBackend, Rgb, TermColors, TermConfig, TermSize, TerminalBackend, VtCell, VtCellFlags,
    VtFrame, VtRenderState, VtTerminal,
};

#[path = "support/golden.rs"]
mod golden;

/// Each recording's name, columns and rows at capture time.
const RECORDINGS: &[(&str, u16, u16)] = &[
    ("agent-stand-in", 100, 30),
    ("bash-legacy-ghostty", 80, 12),
    ("fish133", 90, 20),
    ("htop-ghostty", 120, 36),
    ("nvim-ghostty", 80, 12),
];

/// Smaller chunks can split sequences or isolate cursor moves and mode changes.
const CHUNKS: [usize; 2] = [1024, 64];

/// The test terminal uses ned's `#181818` background so dumps show which cells kept the default.
fn config(cols: u16, rows: u16) -> TermConfig {
    TermConfig {
        size: TermSize::new(cols, rows, 8, 20),
        colors: TermColors {
            foreground: Some(Rgb::new(0xe4, 0xe4, 0xe4)),
            background: Some(Rgb::new(0x18, 0x18, 0x18)),
            ..TermColors::default()
        },
        ..TermConfig::default()
    }
}

fn full_frame(terminal: &VtTerminal) -> VtFrame {
    let mut state = VtRenderState::new().unwrap();
    let mut frame = VtFrame::default();
    state.begin_update(terminal).unwrap();
    state.end_update().unwrap();
    state.extract(&mut frame, true).unwrap();
    frame.dirty.fill(false);
    frame
}

/// Use a second terminal for full extraction. Sharing one would consume its dirty flags.
fn replay<'a>(pieces: impl IntoIterator<Item = &'a [u8]>, cols: u16, rows: u16) -> Result<VtFrame, String> {
    let mut live = VtTerminal::new(&config(cols, rows)).unwrap();
    let mut shadow = VtTerminal::new(&config(cols, rows)).unwrap();
    let mut state = VtRenderState::new().unwrap();
    let mut incremental = VtFrame::default();
    let mut effects = Effects::default();
    let mut full = full_frame(&shadow);
    for (n, piece) in pieces.into_iter().enumerate() {
        live.feed(piece, &mut effects);
        shadow.feed(piece, &mut effects);
        effects.clear();
        state.begin_update(&live).unwrap();
        state.end_update().unwrap();
        state.extract(&mut incremental, false).unwrap();
        incremental.dirty.fill(false);
        full = full_frame(&shadow);
        if incremental != full {
            return Err(format!(
                "after piece {n} {:?}: the kept frame differs from a full extraction\n{}",
                String::from_utf8_lossy(piece),
                first_difference(&incremental, &full)
            ));
        }
    }
    Ok(full)
}

fn first_difference(kept: &VtFrame, full: &VtFrame) -> String {
    if (kept.cols, kept.rows, kept.colors) != (full.cols, full.rows, full.colors) {
        return format!(
            "size or colours: {}x{} {:?} vs {}x{} {:?}",
            kept.cols, kept.rows, kept.colors, full.cols, full.rows, full.colors
        );
    }
    if kept.cursor != full.cursor {
        return format!("cursor: {:?} vs {:?}", kept.cursor, full.cursor);
    }
    (0..full.rows)
        .find(|&y| {
            kept.row(y) != full.row(y) || kept.clusters[usize::from(y)] != full.clusters[usize::from(y)]
        })
        .map_or_else(String::new, |y| {
            format!("row {y}: {:?} vs {:?}", kept.row_text(y), full.row_text(y))
        })
}

fn sequences(stream: &[u8]) -> Vec<&[u8]> {
    let mut pieces = Vec::new();
    let mut start = 0;
    for (at, byte) in stream.iter().enumerate() {
        if *byte == 0x1b && at > start {
            pieces.push(&stream[start..at]);
            start = at;
        }
    }
    pieces.push(&stream[start..]);
    pieces
}

fn replay_feeds(
    name: &str,
    feeds: Vec<(String, Vec<&[u8]>)>,
    cols: u16,
    rows: u16,
    problems: &mut Vec<String>,
) -> Option<VtFrame> {
    let mut finals = Vec::new();
    for (feed, pieces) in feeds {
        match replay(pieces, cols, rows) {
            Ok(full) => finals.push((feed, full)),
            Err(problem) => problems.push(format!("{name} in {feed}: {problem}")),
        }
    }
    let (last, full) = finals.pop()?;
    for (feed, other) in &finals {
        if *other != full {
            problems.push(format!(
                "{name}: the final frames in {feed} and in {last} differ: {}",
                first_difference(other, &full)
            ));
        }
    }
    Some(full)
}

fn screen_text(frame: &VtFrame) -> String {
    let mut out = String::new();
    for y in 0..frame.rows {
        writeln!(out, "{y:>3}|{}", frame.row_text(y)).unwrap();
    }
    out
}

fn hex(color: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
}

fn flag_names(flags: VtCellFlags) -> String {
    let names = [
        (VtCellFlags::BOLD, "bold"),
        (VtCellFlags::ITALIC, "italic"),
        (VtCellFlags::UNDERLINE, "underline"),
        (VtCellFlags::INVERSE, "inverse"),
        (VtCellFlags::DIM, "dim"),
        (VtCellFlags::STRIKE, "strike"),
        (VtCellFlags::WIDE, "wide"),
        (VtCellFlags::SPACER, "spacer"),
        (VtCellFlags::HYPERLINK, "link"),
        (VtCellFlags::INVISIBLE, "invisible"),
        (VtCellFlags::CLUSTER, "cluster"),
    ];
    names
        .iter()
        .filter(|(flag, _)| flags.contains(*flag))
        .map(|(_, name)| *name)
        .collect::<Vec<_>>()
        .join(",")
}

fn dump(frame: &VtFrame) -> String {
    let c = frame.cursor;
    let mut out = format!(
        "size {}x{} fg {} bg {}\ncursor {},{} visible={} shape={:?}\n",
        frame.cols,
        frame.rows,
        hex(frame.colors.foreground),
        hex(frame.colors.background),
        c.col,
        c.row,
        c.visible,
        c.shape
    );
    for y in 0..frame.rows {
        let runs = styled_runs(frame.row(y), frame);
        let text = frame.row_text(y);
        if text.is_empty() && runs.is_empty() {
            continue;
        }
        writeln!(out, "row {y} |{text}|").unwrap();
        for (col, cluster) in &frame.clusters[usize::from(y)] {
            writeln!(out, "  cluster {col} {cluster}").unwrap();
        }
        for run in runs {
            writeln!(out, "  {run}").unwrap();
        }
    }
    out
}

fn styled_runs(row: &[VtCell], frame: &VtFrame) -> Vec<String> {
    let style = |cell: &VtCell| (cell.fg, cell.bg, cell.flags);
    let default = (
        frame.colors.foreground,
        frame.colors.background,
        VtCellFlags::empty(),
    );
    let mut runs = Vec::new();
    let mut start = 0;
    while start < row.len() {
        let current = style(&row[start]);
        let end = (start..row.len())
            .find(|&x| style(&row[x]) != current)
            .unwrap_or(row.len());
        if current != default {
            let (fg, bg, flags) = current;
            let run = format!(
                "{start}-{} fg={} bg={} {}",
                end - 1,
                hex(fg),
                hex(bg),
                flag_names(flags)
            );
            runs.push(run.trim_end().to_owned());
        }
        start = end;
    }
    runs
}

fn check_golden(path: &Path, actual: &str) -> Option<String> {
    if bless() {
        fs::write(path, actual).unwrap();
        return None;
    }
    match fs::read_to_string(path) {
        Ok(expected) if expected == actual => None,
        Ok(expected) => Some(format!(
            "{} differs:\n--- golden\n{expected}\n--- actual\n{actual}",
            path.display()
        )),
        Err(_) => Some(format!("{} is missing (bless with NED_BLESS=1)", path.display())),
    }
}

#[test]
fn recorded_programs_end_on_the_research_screens() {
    let out = repo_path("tests/data/oracles/term/out");
    let goldens = repo_path("tests/data/vt/extract");
    let mut problems = Vec::new();
    for &(name, cols, rows) in RECORDINGS {
        let stream = fs::read(out.join(format!("{name}.raw"))).unwrap();
        let feeds = CHUNKS
            .map(|chunk| (format!("{chunk}-byte chunks"), stream.chunks(chunk).collect()))
            .to_vec();
        let Some(full) = replay_feeds(name, feeds, cols, rows, &mut problems) else {
            continue;
        };
        let oracle = fs::read_to_string(out.join(format!("{name}.final.primary.txt"))).unwrap();
        let text = screen_text(&full);
        if text != oracle {
            problems.push(format!(
                "{name}: final screen differs\n--- oracle\n{oracle}\n--- ned\n{text}"
            ));
        }
        problems.extend(check_golden(
            &goldens.join(format!("{name}.golden")),
            &dump(&full),
        ));
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Only escaped newlines are part of the stream.
fn unescape(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chars = text.chars().filter(|c| *c != '\n');
    let push = |out: &mut Vec<u8>, c: char| {
        let mut buf = [0; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    };
    while let Some(c) = chars.next() {
        if c != '\\' {
            push(&mut out, c);
            continue;
        }
        match chars.next() {
            Some('e') => out.push(0x1b),
            Some('a') => out.push(0x07),
            Some('r') => out.push(b'\r'),
            Some('n') => out.push(b'\n'),
            Some('x') => {
                let digits: String = chars.by_ref().take(2).collect();
                out.push(u8::from_str_radix(&digits, 16).expect("two hex digits after \\x"));
            }
            Some('u') => {
                let code: String = chars.by_ref().skip(1).take_while(|c| *c != '}').collect();
                push(
                    &mut out,
                    char::from_u32(u32::from_str_radix(&code, 16).unwrap()).unwrap(),
                );
            }
            Some(other) => push(&mut out, other),
            None => {}
        }
    }
    out
}

#[test]
fn synthetic_streams_extract_as_their_goldens() {
    let dir = repo_path("tests/data/vt/extract");
    let mut streams: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "vt"))
        .collect();
    streams.sort();
    assert!(!streams.is_empty(), "no streams in {}", dir.display());
    let mut problems = Vec::new();
    for path in streams {
        let text = fs::read_to_string(&path).unwrap();
        let (header, body) = text.split_once('\n').unwrap();
        let size = header
            .strip_prefix("# size ")
            .expect("a `# size COLSxROWS` first line");
        let (cols, rows) = size.trim().split_once('x').unwrap();
        let stream = unescape(body);
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let feeds = vec![
            ("single bytes".to_owned(), stream.chunks(1).collect()),
            ("whole sequences".to_owned(), sequences(&stream)),
        ];
        let (cols, rows) = (cols.parse().unwrap(), rows.parse().unwrap());
        if let Some(full) = replay_feeds(&name, feeds, cols, rows, &mut problems) {
            problems.extend(check_golden(&path.with_extension("golden"), &dump(&full)));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
