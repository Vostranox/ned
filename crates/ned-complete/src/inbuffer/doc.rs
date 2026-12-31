// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The documentation card of the completion popup.
//! Widths count cells. Style ranges count bytes in the text after Markdown markers are stripped.

use std::ops::Range;

use ned_base::FaceId;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::presenter::canvas::Canvas;
use crate::presenter::render::Shown;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DocFaces {
    pub(super) code: Option<FaceId>,
    pub(super) bold: Option<FaceId>,
    pub(super) italic: Option<FaceId>,
    pub(super) link: Option<FaceId>,
    pub(super) rule: Option<FaceId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Block {
    Code {
        lang: String,
        lines: Vec<String>,
    },
    Heading(String),
    Rule,
    Item(String),
    /// A paragraph: its lines joined, hard breaks as line feeds.
    Para(String),
    Blank,
}

/// Highlights `code` of the language a fence names (empty: the buffer's): faces over byte ranges.
pub(super) type Highlight<'a> = dyn FnMut(&str, &str) -> Vec<(Range<usize>, FaceId)> + 'a;

/// Unwrapped width in cells, including the card's margins.
pub(super) fn natural_width(markdown: &str) -> usize {
    let widest = blocks(markdown)
        .iter()
        .map(|block| match block {
            Block::Code { lines, .. } => lines.iter().map(|l| l.width()).max().unwrap_or(0),
            Block::Heading(text) | Block::Para(text) => {
                text.split('\n').map(|l| inline(l).0.width()).max().unwrap_or(0)
            }
            Block::Item(text) => 2 + inline(text).0.width(),
            Block::Rule | Block::Blank => 0,
        })
        .max()
        .unwrap_or(0);
    widest + 2
}

pub(super) fn layout(
    markdown: &str,
    width: usize,
    rows: usize,
    faces: &DocFaces,
    highlight: &mut Highlight<'_>,
) -> Canvas {
    let inner = width.saturating_sub(2).max(1);
    // One extra line detects truncation.
    let laid = rows.max(1) + 1;
    let mut lines: Vec<Line> = Vec::new();
    for block in blocks(markdown) {
        if lines.len() >= laid {
            break;
        }
        match block {
            Block::Code { lang, lines: code } => {
                // Fenced code never wraps, so highlight only the remaining rows and one extra.
                let code = &code[..code.len().min(laid - lines.len())];
                let text = code.join("\n");
                let runs = highlight(&lang, &text);
                let mut start = 0;
                for line in code {
                    let range = start..start + line.len();
                    let mut faces: Vec<(Range<usize>, FaceId)> =
                        faces.code.map(|f| (0..line.len(), f)).into_iter().collect();
                    faces.extend(runs.iter().filter_map(|(r, face)| {
                        let (s, e) = (r.start.max(range.start), r.end.min(range.end));
                        (s < e).then(|| (s - range.start..e - range.start, *face))
                    }));
                    lines.push(Line::cut(line, &faces, inner));
                    start = range.end + 1;
                }
            }
            Block::Heading(text) => {
                let (text, mut styles) = inline(&text);
                if let Some(bold) = faces.bold {
                    styles.insert(0, (0..text.len(), Style::Face(bold)));
                }
                wrap_into(&mut lines, &text, &styles, faces, inner, "");
            }
            Block::Rule => lines.push(Line {
                text: "─".repeat(inner),
                faces: faces
                    .rule
                    .map(|f| (0..inner * "─".len(), f))
                    .into_iter()
                    .collect(),
            }),
            Block::Item(text) => {
                let (text, styles) = inline(&text);
                wrap_into(&mut lines, &text, &styles, faces, inner, "• ");
            }
            Block::Para(text) => {
                let (text, styles) = inline(&text);
                wrap_into(&mut lines, &text, &styles, faces, inner, "");
            }
            Block::Blank => lines.push(Line::default()),
        }
    }
    let cut = lines.len() > rows;
    lines.truncate(rows.max(1));
    if cut && let Some(last) = lines.last_mut() {
        last.ellipsis(inner);
    }
    let mut canvas = Canvas::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            canvas.newline();
        }
        canvas.push(" ", None);
        canvas.push_styled(&line.text, line.faces.iter().cloned());
    }
    canvas
}

#[derive(Clone, Debug, Default)]
struct Line {
    text: String,
    faces: Vec<(Range<usize>, FaceId)>,
}

impl Line {
    fn cut(text: &str, faces: &[(Range<usize>, FaceId)], width: usize) -> Line {
        let shown = Shown::of(text, width, false);
        let faces = faces
            .iter()
            .filter_map(|(r, face)| Some((shown.range(r)?, *face)))
            .collect();
        Line {
            text: shown.text,
            faces,
        }
    }

    fn ellipsis(&mut self, width: usize) {
        while self.text.width() + 1 > width {
            self.text.pop();
        }
        let end = self.text.len();
        self.faces.retain(|(r, _)| r.start < end);
        for (r, _) in &mut self.faces {
            r.end = r.end.min(end);
        }
        self.text.push('…');
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Code,
    Bold,
    Italic,
    Link,
    Face(FaceId),
}

impl Style {
    fn face(self, faces: &DocFaces) -> Option<FaceId> {
        match self {
            Style::Code => faces.code,
            Style::Bold => faces.bold,
            Style::Italic => faces.italic,
            Style::Link => faces.link,
            Style::Face(face) => Some(face),
        }
    }
}

fn wrap_into(
    lines: &mut Vec<Line>,
    text: &str,
    styles: &[(Range<usize>, Style)],
    faces: &DocFaces,
    width: usize,
    bullet: &str,
) {
    let indent = bullet.width();
    for (k, range) in wrap(text, width.saturating_sub(indent).max(1))
        .into_iter()
        .enumerate()
    {
        let lead = if k == 0 {
            bullet.to_owned()
        } else {
            " ".repeat(indent)
        };
        let mut line = Line {
            text: format!("{lead}{}", &text[range.clone()]),
            faces: Vec::new(),
        };
        for (r, style) in styles {
            let (s, e) = (r.start.max(range.start), r.end.min(range.end));
            if s < e
                && let Some(face) = style.face(faces)
            {
                let at = |byte| lead.len() + (byte - range.start);
                line.faces.push((at(s)..at(e), face));
            }
        }
        lines.push(line);
    }
}

fn wrap(text: &str, width: usize) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut offset = 0;
    for hard in text.split('\n') {
        let mut start = offset;
        let mut cells = 0;
        let mut last_blank: Option<usize> = None;
        let mut at = offset;
        for c in hard.chars() {
            let w = c.width().unwrap_or(0);
            if c == ' ' {
                last_blank = Some(at);
            }
            if cells + w > width && at > start {
                let end = last_blank.filter(|b| *b > start).unwrap_or(at);
                out.push(start..end);
                start = if text[end..].starts_with(' ') {
                    end + 1
                } else {
                    end
                };
                last_blank = None;
                if start > at {
                    // The blank that overflows is the wrap itself: dropped, the next line starts after it.
                    cells = 0;
                    at += c.len_utf8();
                    continue;
                }
                cells = text[start..at].width();
            }
            cells += w;
            at += c.len_utf8();
        }
        out.push(start..offset + hard.len());
        offset += hard.len() + 1;
    }
    out
}

fn inline(src: &str) -> (String, Vec<(Range<usize>, Style)>) {
    let mut text = String::with_capacity(src.len());
    let mut styles = Vec::new();
    let mut open: Vec<(&str, usize)> = Vec::new();
    let mut rest = src;
    while let Some(c) = rest.chars().next() {
        if c == '\\'
            && let Some(next) = rest[1..].chars().next().filter(char::is_ascii_punctuation)
        {
            text.push(next);
            rest = &rest[1 + next.len_utf8()..];
        } else if c == '`' {
            let ticks = rest.len() - rest.trim_start_matches('`').len();
            let fence = &rest[..ticks];
            match rest[ticks..].find(fence) {
                Some(end) => {
                    let start = text.len();
                    text.push_str(rest[ticks..ticks + end].trim());
                    styles.push((start..text.len(), Style::Code));
                    rest = &rest[2 * ticks + end..];
                }
                None => {
                    text.push_str(fence);
                    rest = &rest[ticks..];
                }
            }
        } else if rest.starts_with("**") || rest.starts_with("__") {
            toggle(&mut open, &mut styles, &rest[..2], text.len());
            rest = &rest[2..];
        } else if c == '*' && (!rest[1..].starts_with(' ') || open.iter().any(|(s, _)| *s == "*")) {
            toggle(&mut open, &mut styles, "*", text.len());
            rest = &rest[1..];
        } else if c == '['
            && let Some(close) = rest[1..].find(['[', ']']).map(|at| at + 1)
            && rest[close..].starts_with("](")
            && let Some(end) = rest[close..].find(')')
        {
            let start = text.len();
            text.push_str(&rest[1..close]);
            styles.push((start..text.len(), Style::Link));
            rest = &rest[close + end + 1..];
        } else if c == '&'
            && let Some((entity, ch)) = [
                ("&lt;", '<'),
                ("&gt;", '>'),
                ("&amp;", '&'),
                ("&quot;", '"'),
                ("&#39;", '\''),
            ]
            .into_iter()
            .find(|(entity, _)| rest.starts_with(entity))
        {
            text.push(ch);
            rest = &rest[entity.len()..];
        } else {
            text.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    // Only matched pairs are markup. Restore any literal openers in reverse byte order.
    for (marker, at) in open.into_iter().rev() {
        text.insert_str(at, marker);
        for (range, _) in &mut styles {
            if range.start >= at {
                range.start += marker.len();
            }
            if range.end > at {
                range.end += marker.len();
            }
        }
    }
    styles.sort_by_key(|(r, _)| r.start);
    (text, styles)
}

fn toggle<'a>(
    open: &mut Vec<(&'a str, usize)>,
    styles: &mut Vec<(Range<usize>, Style)>,
    marker: &'a str,
    at: usize,
) {
    match open.iter().rposition(|(s, _)| *s == marker) {
        Some(i) => {
            let (_, start) = open.remove(i);
            if start < at {
                let style = if marker.len() == 2 {
                    Style::Bold
                } else {
                    Style::Italic
                };
                styles.push((start..at, style));
            }
        }
        None => open.push((marker, at)),
    }
}

fn blocks(markdown: &str) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut lines = markdown.lines();
    let mut para: Option<String> = None;
    let flush = |out: &mut Vec<Block>, para: &mut Option<String>| {
        if let Some(text) = para.take() {
            out.push(Block::Para(text));
        }
    };
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        let fence = ["```", "~~~"].into_iter().find(|f| trimmed.starts_with(f));
        if let Some(fence) = fence {
            flush(&mut out, &mut para);
            let lang = trimmed[fence.len()..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_owned();
            let code = lines
                .by_ref()
                .take_while(|l| !l.trim_start().starts_with(fence))
                .map(str::to_owned)
                .collect();
            out.push(Block::Code { lang, lines: code });
        } else if trimmed.is_empty() {
            flush(&mut out, &mut para);
            if !matches!(out.last(), None | Some(Block::Blank)) {
                out.push(Block::Blank);
            }
        } else if let Some(heading) = heading(trimmed) {
            flush(&mut out, &mut para);
            out.push(Block::Heading(heading.to_owned()));
        } else if is_rule(trimmed) {
            flush(&mut out, &mut para);
            out.push(Block::Rule);
        } else if let Some(item) = item(trimmed) {
            flush(&mut out, &mut para);
            out.push(Block::Item(item.trim_end().to_owned()));
        } else {
            let hard = line.ends_with("  ") || line.ends_with('\\');
            let text = trimmed.trim_end().trim_end_matches('\\');
            let joined = para.get_or_insert_with(String::new);
            if !joined.is_empty() && !joined.ends_with('\n') {
                joined.push(' ');
            }
            joined.push_str(text);
            if hard {
                joined.push('\n');
            }
        }
    }
    flush(&mut out, &mut para);
    for block in &mut out {
        if let Block::Para(text) = block {
            *text = text.trim_end_matches('\n').to_owned();
        }
    }
    while matches!(out.last(), Some(Block::Blank)) {
        out.pop();
    }
    out
}

fn heading(line: &str) -> Option<&str> {
    let hashes = line.len() - line.trim_start_matches('#').len();
    let rest = &line[hashes..];
    ((1..=6).contains(&hashes) && (rest.is_empty() || rest.starts_with(' '))).then(|| rest.trim())
}

fn is_rule(line: &str) -> bool {
    let line = line.trim_end();
    ["-", "*", "_"].into_iter().any(|c| {
        line.len() >= 3 && line.split(c).all(|part| part.trim().is_empty()) && line.matches(c).count() >= 3
    })
}

fn item(line: &str) -> Option<&str> {
    if let Some(rest) = ["- ", "* ", "+ "].into_iter().find_map(|m| line.strip_prefix(m)) {
        return Some(rest);
    }
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    if rest.len() == line.len() {
        return None;
    }
    rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))
}
