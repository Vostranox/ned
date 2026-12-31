// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Text goldens use the first frame. Side-by-side windows are listed sequentially,
//! followed by floats from bottom to top, then the mode line and echo area.

use std::fmt::Write;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use ned_display::icon::SPINNER_STEPS_PER_GLYPH;
use ned_display::{DisplayRow, FrameSnap, Snapshot, TermView, TextView, ViewContent, ViewGeom, ViewSnap};
use ned_layout::screen_text;
use ned_render::TermCopies;

pub(super) fn text(snapshot: &Snapshot, terms: &TermCopies) -> String {
    let Some(frame) = snapshot.frames.first() else {
        return String::new();
    };
    frame_text(snapshot, frame, terms)
}

pub(super) fn frame_text(snapshot: &Snapshot, frame: &FrameSnap, terms: &TermCopies) -> String {
    let mut out = String::new();
    for view in &frame.views {
        out.push_str(&view_text(snapshot, view, terms));
    }
    let mut floats: Vec<_> = frame.floats.iter().collect();
    floats.sort_by_key(|float| float.z);
    for float in floats {
        if let Some((term, _)) = &float.terminal {
            out.push_str(&terminal_text(term, terms));
        } else {
            out.push_str(&rows_text(snapshot, &float.rows));
        }
    }
    if let Some(bar) = &frame.mode_line {
        out.push_str(&rows_text(snapshot, std::slice::from_ref(&bar.row)));
    }
    match (&frame.echo.prompt, frame.echo.over) {
        (Some(prompt), None) => out.push_str(&view_text(snapshot, prompt, terms)),
        // A prompt inside a card leaves the echo message visible.
        (Some(prompt), Some(_)) => {
            out.push_str(&rows_text(snapshot, &frame.echo.rows));
            out.push_str(&view_text(snapshot, prompt, terms));
        }
        (None, _) => out.push_str(&rows_text(snapshot, &frame.echo.rows)),
    }
    out
}

/// Includes the line number. Empty when the selected window has no text cursor.
pub fn cursor_line(snapshot: &Snapshot) -> String {
    let Some((text, geom)) = selected_text(snapshot) else {
        return String::new();
    };
    let row = text
        .cursors
        .iter()
        .find(|c| c.primary)
        .and_then(|c| text.rows.get(c.row as usize));
    row.map_or_else(String::new, |row| {
        shown(snapshot, std::slice::from_ref(row), geom)
            .trim_end_matches('\n')
            .to_owned()
    })
}

/// The renderer's damage keys include text, faces, marks and row backgrounds.
pub(super) fn row_hashes(snapshot: &Snapshot) -> Vec<i64> {
    selected_text(snapshot).map_or_else(Vec::new, |(text, _)| {
        text.rows.iter().map(|row| row.hash.cast_signed()).collect()
    })
}

/// Pair with the text recorded at presentation time. Exclude the characters
/// themselves but keep their positions, styles and the highlighted rows.
pub(super) fn layout(snapshot: &Snapshot) -> String {
    let Some(frame) = snapshot.frames.first() else {
        return String::new();
    };
    let mut out = format!("{:?} {:?} echo={:?}", frame.id, frame.size_px, frame.echo.rect);
    let mut ink = DefaultHasher::new();
    snapshot.styles.epoch.hash(&mut ink);
    let mut rows = |rows: &[Arc<DisplayRow>]| {
        rows.len().hash(&mut ink);
        for row in rows {
            (
                row.kind,
                row.height,
                row.baseline,
                row.band,
                row.shape,
                row.extend,
                row.faded,
                &row.runs,
            )
                .hash(&mut ink);
        }
    };
    for view in frame.views.iter().chain(&frame.echo.prompt) {
        let _ = write!(
            out,
            " {:?} {:?} selected={}",
            view.id, view.geom.rect, view.selected
        );
        rows(view.header.as_slice());
        rows(view.mode_line.as_slice());
        match &view.content {
            ViewContent::Text(text) => {
                let first = text.rows.first().map(|r| r.kind);
                let _ = write!(
                    out,
                    " {:?} top={first:?}+{} {:?}",
                    text.buffer, text.top_px, text.cursors
                );
                rows(&text.rows);
            }
            ViewContent::Terminal(term) => {
                let _ = write!(out, " {:?} {term:?} {:?}", term.buffer, term.overlay);
            }
        }
    }
    for float in &frame.floats {
        let _ = write!(
            out,
            " {:?} {:?} scroll={:?}",
            float.view,
            float.content_box(),
            float.scrollbar
        );
        for (line, row) in float
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.shape.is_some())
        {
            let _ = write!(out, " highlight={line}/{:?}", row.kind);
        }
        if let Some((term, grid)) = &float.terminal {
            let _ = write!(out, " {:?} {term:?} {grid:?} {:?}", term.buffer, term.overlay);
        }
        rows(&float.rows);
    }
    if let Some(bar) = &frame.mode_line {
        rows(std::slice::from_ref(&bar.row));
    }
    rows(&frame.echo.rows);
    let _ = write!(out, " styles={:016x}", ink.finish());
    out
}

fn selected_text(snapshot: &Snapshot) -> Option<(&TextView, &ViewGeom)> {
    let view = snapshot.frames.first()?.views.iter().find(|view| view.selected)?;
    match &view.content {
        ViewContent::Text(text) => Some((text, &view.geom)),
        ViewContent::Terminal(_) => None,
    }
}

fn view_text(snapshot: &Snapshot, view: &ViewSnap, terms: &TermCopies) -> String {
    let mut out = view.header.as_ref().map_or_else(String::new, |header| {
        rows_text(snapshot, std::slice::from_ref(header))
    });
    out.push_str(&match &view.content {
        ViewContent::Text(text) => shown(snapshot, &text.rows, &view.geom),
        ViewContent::Terminal(term) => terminal_text(term, terms),
    });
    out
}

fn terminal_text(term: &TermView, terms: &TermCopies) -> String {
    let Some((rows, top)) = terms.view_rows(term) else {
        return "\n".repeat(usize::from(term.rows));
    };
    (0..term.rows).fold(String::new(), |mut out, y| {
        out.push_str(&rows.row_prefix(top.saturating_add(y), term.cols));
        out.push('\n');
        out
    })
}

/// Rows without a gutter (mode lines, echo rows).
pub fn rows_text(snapshot: &Snapshot, rows: &[Arc<DisplayRow>]) -> String {
    let cell_w = rows
        .iter()
        .flat_map(|r| r.runs.iter())
        .find(|run| run.cells > 0)
        .map_or(8, |run| u16::try_from(run.w / u32::from(run.cells)).unwrap_or(8));
    let geom = ViewGeom {
        cell_w,
        ..ViewGeom::default()
    };
    shown(snapshot, rows, &geom)
}

fn shown(snapshot: &Snapshot, rows: &[Arc<DisplayRow>], geom: &ViewGeom) -> String {
    match snapshot.frames.first().and_then(|frame| frame.spinner) {
        Some(step) => screen_text::with_spinner(
            rows,
            geom,
            &snapshot.styles,
            usize::from(step / SPINNER_STEPS_PER_GLYPH),
        ),
        None => screen_text(rows, geom),
    }
}

pub(super) fn check_golden(path: &Path, screen: &str) -> Result<(), String> {
    if std::env::var_os("NED_BLESS").is_some_and(|v| v == "1") {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        return fs::write(path, screen).map_err(|e| format!("cannot bless {}: {e}", path.display()));
    }
    let expected = fs::read_to_string(path).map_err(|e| {
        format!(
            "cannot read the golden {} ({e}); bless it with NED_BLESS=1\n--- screen ---\n{screen}",
            path.display()
        )
    })?;
    if screen == expected {
        Ok(())
    } else {
        Err(format!(
            "the screen differs from {}\n--- expected ---\n{expected}--- actual ---\n{screen}",
            path.display()
        ))
    }
}
