// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Layout goldens, scenarios and agents read these rows through `view:screen_text()`.

use std::sync::Arc;

use ned_display::{Advance, DisplayRow, Icon, IconShape, StyleId, StyleTable, ViewGeom};

use unicode_segmentation::UnicodeSegmentation;

use crate::view::ViewLayout;

pub fn screen_text(rows: &[Arc<DisplayRow>], geom: &ViewGeom) -> String {
    let grid = geom.grid();
    render(rows, grid.col_at(u32::from(geom.gutter_w)), grid, None)
}

pub fn with_spinner(rows: &[Arc<DisplayRow>], geom: &ViewGeom, styles: &StyleTable, frame: usize) -> String {
    let grid = geom.grid();
    render(
        rows,
        grid.col_at(u32::from(geom.gutter_w)),
        grid,
        Some((styles, frame)),
    )
}

impl ViewLayout {
    pub fn screen_text(&self) -> String {
        render(
            self.shown(),
            self.gutter_cols(),
            self.layout_params().grid(),
            None,
        )
    }

    pub fn screen_with_spinner(&self, styles: &StyleTable, frame: usize) -> String {
        render(
            self.shown(),
            self.gutter_cols(),
            self.layout_params().grid(),
            Some((styles, frame)),
        )
    }
}

fn render(
    rows: &[Arc<DisplayRow>],
    gutter_cols: u32,
    grid: Advance,
    spinner: Option<(&StyleTable, usize)>,
) -> String {
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        if gutter_cols > 0 {
            let digits = gutter_cols.saturating_sub(1) as usize;
            match &row.gutter {
                Some(g) if g.left => line.push_str(&format!("{:<digits$} ", g.text)),
                Some(g) => line.push_str(&format!("{:>digits$} ", g.text)),
                None => line.push_str(&" ".repeat(gutter_cols as usize)),
            }
        }
        let mut col = 0;
        for run in row.runs.iter() {
            let at = grid.col_at(run.x);
            if at > col {
                line.push_str(&" ".repeat((at - col) as usize));
                col = at;
            }
            let text = row.run_text(run);
            if let Some((styles, frame)) = spinner
                && frame != 0
                && styles.get(run.style).icon == Some(IconShape::Spinner)
            {
                // Keep the blank cells that give a panel icon its width.
                for cluster in text.graphemes(true) {
                    line.push_str(if cluster.trim().is_empty() {
                        cluster
                    } else {
                        Icon::SPINNER.frame(frame)
                    });
                }
            } else if run.marks != StyleId::DEFAULT {
                line.extend(text.chars().map(|c| if c == ' ' { '·' } else { c }));
            } else {
                line.push_str(text);
            }
            col += u32::from(run.cells);
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}
