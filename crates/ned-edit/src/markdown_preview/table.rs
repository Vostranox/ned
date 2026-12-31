// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Fit pipe tables to the window so soft wrapping won't split borders.
//! Stack rows as records when even the minimum column widths won't fit.

use tree_sitter::Node;

use super::inline::Inline;
use super::render::{Mark, fitted, text_cells};

const MIN_COLUMN: usize = 8;

/// Cap the minimum width imposed by long words such as URLs.
const MAX_WORD: usize = 16;

const HANG: usize = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Align {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Style {
    Border,
    Header,
    Cell,
}

pub(super) type Line = Vec<(Inline, Style)>;

pub(super) fn aligns(row: Node<'_>) -> Vec<Align> {
    let mut cursor = row.walk();
    row.children(&mut cursor)
        .filter(|c| c.kind() == "pipe_table_delimiter_cell")
        .map(|cell| {
            let mut inner = cell.walk();
            let kinds: Vec<&str> = cell.children(&mut inner).map(|c| c.kind()).collect();
            let left = kinds.contains(&"pipe_table_align_left");
            let right = kinds.contains(&"pipe_table_align_right");
            match (left, right) {
                (true, true) => Align::Center,
                (false, true) => Align::Right,
                _ => Align::Left,
            }
        })
        .collect()
}

/// GFM uses the header's column count. Missing cells are empty and extra cells are ignored.
pub(super) fn draw(rows: &[Vec<Inline>], aligns: &[Align], room: usize) -> Vec<Line> {
    let columns = rows.first().map_or(0, Vec::len);
    if columns == 0 {
        return Vec::new();
    }
    let rows: Vec<&[Inline]> = rows.iter().map(|row| &row[..row.len().min(columns)]).collect();
    match widths(&rows, columns, room) {
        Some(widths) => grid(&rows, aligns, &widths),
        None => stacked(&rows, room),
    }
}

/// Find the largest shared width that fits after clamping each column to its minimum
/// and natural widths. Distribute spare cells among columns still at that width.
fn widths(rows: &[&[Inline]], columns: usize, room: usize) -> Option<Vec<usize>> {
    let mut natural = vec![1; columns];
    let mut word = vec![1; columns];
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            for line in cell.text.split('\n') {
                natural[i] = natural[i].max(text_cells(line));
            }
            for w in cell.text.split_whitespace() {
                word[i] = word[i].max(text_cells(w));
            }
        }
    }
    // Each column needs two spaces and a right border. The first also needs a left border.
    let free = room.checked_sub(3 * columns + 1)?;
    if natural.iter().sum::<usize>() <= free {
        return Some(natural);
    }
    let least: Vec<usize> = natural
        .iter()
        .zip(&word)
        .map(|(&natural, &word)| natural.min(word.clamp(MIN_COLUMN, MAX_WORD)))
        .collect();
    if least.iter().sum::<usize>() > free {
        return None;
    }
    let at = |level: usize| -> Vec<usize> {
        least
            .iter()
            .zip(&natural)
            .map(|(&least, &natural)| level.clamp(least, natural))
            .collect()
    };
    // `low` fits all columns at their minimum widths. `high` exceeds the available space.
    let (mut low, mut high) = (0, natural.iter().copied().max().unwrap_or(1));
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        if at(mid).iter().sum::<usize>() <= free {
            low = mid;
        } else {
            high = mid;
        }
    }
    let mut widths = at(low);
    let mut left = free - widths.iter().sum::<usize>();
    for (width, natural) in widths.iter_mut().zip(&natural) {
        if left > 0 && *width == low && low < *natural {
            *width += 1;
            left -= 1;
        }
    }
    Some(widths)
}

fn grid(rows: &[&[Inline]], aligns: &[Align], widths: &[usize]) -> Vec<Line> {
    let cells: Vec<Vec<Vec<Inline>>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .zip(widths)
                .map(|(cell, &width)| wrap(cell, width))
                .collect()
        })
        .collect();
    let ruled = cells
        .iter()
        .skip(1)
        .any(|row| row.iter().any(|cell| cell.len() > 1));
    let rule = |left: &str, join: &str, right: &str| {
        let mut text = String::from(left);
        for (i, width) in widths.iter().enumerate() {
            if i > 0 {
                text.push_str(join);
            }
            text.push_str(&"─".repeat(width + 2));
        }
        text.push_str(right);
        vec![(plain(text), Style::Border)]
    };
    let empty = Inline::default();
    let mut lines = vec![rule("╭", "┬", "╮")];
    for (n, row) in cells.iter().enumerate() {
        if n > 1 && ruled {
            lines.push(rule("├", "┼", "┤"));
        }
        let style = if n == 0 { Style::Header } else { Style::Cell };
        let height = row.iter().map(Vec::len).max().unwrap_or(1);
        for k in 0..height {
            let mut parts = vec![(plain("│ ".to_owned()), Style::Border)];
            for (i, width) in widths.iter().enumerate() {
                if i > 0 {
                    parts.push((plain(" │ ".to_owned()), Style::Border));
                }
                let align = aligns.get(i).copied().unwrap_or_default();
                let line = row.get(i).and_then(|cell| cell.get(k)).unwrap_or(&empty);
                parts.push((padded(line, *width, align), style));
            }
            parts.push((plain(" │".to_owned()), Style::Border));
            lines.push(parts);
        }
        if n == 0 {
            lines.push(rule("├", "┼", "┤"));
        }
    }
    lines.push(rule("╰", "┴", "╯"));
    lines
}

fn stacked(rows: &[&[Inline]], room: usize) -> Vec<Line> {
    if room == 0 {
        return Vec::new();
    }
    let Some((header, body)) = rows.split_first() else {
        return Vec::new();
    };
    if body.is_empty() {
        return header.iter().flat_map(|label| field(label, None, room)).collect();
    }
    let empty = Inline::default();
    let mut lines = Vec::new();
    for (n, row) in body.iter().enumerate() {
        if n > 0 {
            lines.push(vec![(plain("─".repeat(room)), Style::Border)]);
        }
        for (i, label) in header.iter().enumerate() {
            lines.extend(field(label, Some(row.get(i).unwrap_or(&empty)), room));
        }
    }
    lines
}

fn field(label: &Inline, value: Option<&Inline>, room: usize) -> Vec<Line> {
    // Replacing newlines with spaces preserves mark offsets.
    let mut joined = Inline {
        text: label.text.replace('\n', " "),
        marks: label.marks.clone(),
        pictures: Vec::new(),
    };
    if let Some(value) = value {
        if !joined.text.is_empty() {
            joined.text.push_str(": ");
        }
        let base = joined.text.len();
        joined.text.push_str(&value.text);
        joined.marks.extend(value.marks.iter().map(|m| Mark {
            range: m.range.start + base..m.range.end + base,
            ..m.clone()
        }));
    }
    let labelled = label.text.len() + usize::from(value.is_some() && !label.text.is_empty());
    let mut lines = Vec::new();
    let hang = HANG.min(room.saturating_sub(1));
    for (k, line) in fitted(&joined.text, room - hang).into_iter().enumerate() {
        let mut parts = Vec::new();
        if k > 0 {
            parts.push((plain(" ".repeat(hang)), Style::Cell));
        }
        let split = labelled.clamp(line.start, line.end);
        if line.start < split {
            parts.push((joined.slice(line.start..split), Style::Header));
        }
        if split < line.end {
            parts.push((joined.slice(split..line.end), Style::Cell));
        }
        lines.push(parts);
    }
    lines
}

fn wrap(cell: &Inline, width: usize) -> Vec<Inline> {
    fitted(&cell.text, width)
        .into_iter()
        .map(|range| cell.slice(range))
        .collect()
}

fn plain(text: String) -> Inline {
    Inline {
        text,
        marks: Vec::new(),
        pictures: Vec::new(),
    }
}

fn padded(cell: &Inline, width: usize, align: Align) -> Inline {
    let free = width.saturating_sub(text_cells(&cell.text));
    let (left, right) = match align {
        Align::Left => (0, free),
        Align::Right => (free, 0),
        Align::Center => (free / 2, free - free / 2),
    };
    let mut text = " ".repeat(left);
    text.push_str(&cell.text);
    text.push_str(&" ".repeat(right));
    let marks = cell
        .marks
        .iter()
        .map(|m| Mark {
            range: m.range.start + left..m.range.end + left,
            ..m.clone()
        })
        .collect();
    Inline {
        text,
        marks,
        pictures: Vec::new(),
    }
}
