// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Render injected inline Markdown. The layer's ranges exclude block prefixes
//! such as quote markers and list indentation on continuation lines.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use ned_base::FaceId;
use ned_lang::Parsed;
use ned_text::DecorKind;
use tree_sitter::Node;

use super::link;
use super::render::{Look, Mark, first};

/// Above heading sizes and below search highlights.
const PRIORITY: i32 = 20;

/// A badge like `[![build](badge.svg)](ci.html)` must open the outer link.
const LINK_PRIORITY: i32 = 30;

/// Show deeper markup verbatim to limit stack use.
pub const MAX_DEPTH: usize = 64;

#[derive(Debug, Default)]
pub struct Refs(HashMap<String, String>);

impl Refs {
    /// The first definition of a label wins.
    pub(super) fn define(&mut self, label: &str, destination: &str) {
        self.0
            .entry(normalized(label))
            .or_insert_with(|| destination_text(destination));
    }

    fn get(&self, label: &str) -> Option<&str> {
        self.0.get(&normalized(label)).map(String::as_str)
    }
}

fn normalized(label: &str) -> String {
    let inner = label.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn destination_text(written: &str) -> String {
    let inner = written.trim();
    let inner = inner
        .strip_prefix('<')
        .and_then(|d| d.strip_suffix('>'))
        .unwrap_or(inner);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some(&next) if c == '\\' && next.is_ascii_punctuation() => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// Before wrapping, only hard breaks appear as newlines. Mark offsets refer to this text.
#[derive(Debug, Default)]
pub struct Inline {
    pub text: String,
    pub marks: Vec<Mark>,
    /// Byte offset of each image placeholder and its file name.
    pub pictures: Vec<(usize, String)>,
}

impl Inline {
    fn face(&mut self, range: Range<usize>, face: Option<FaceId>, priority: i32) {
        if let Some(face) = face.filter(|_| !range.is_empty()) {
            self.marks.push(Mark {
                range,
                kind: DecorKind::Highlight { face },
                priority,
            });
        }
    }

    fn button(&mut self, range: Range<usize>, url: &str, priority: i32) {
        if range.is_empty() || url.is_empty() {
            return;
        }
        self.marks.push(Mark {
            range,
            kind: DecorKind::Button {
                command: Arc::from(link::COMMAND),
                args: Some(link::args(url)),
            },
            priority,
        });
    }

    pub(super) fn slice(&self, range: Range<usize>) -> Inline {
        Inline {
            text: self.text[range.clone()].to_owned(),
            marks: self
                .marks
                .iter()
                .filter_map(|m| {
                    let (from, to) = (m.range.start.max(range.start), m.range.end.min(range.end));
                    (from < to).then(|| Mark {
                        range: from - range.start..to - range.start,
                        ..m.clone()
                    })
                })
                .collect(),
            pictures: self
                .pictures
                .iter()
                .filter(|(at, _)| range.contains(at))
                .map(|(at, url)| (at - range.start, url.clone()))
                .collect(),
        }
    }

    pub(super) fn trimmed(mut self) -> Inline {
        let end = self.text.trim_end().len();
        self.text.truncate(end);
        let start = self.text.len() - self.text.trim_start().len();
        if start > 0 {
            self.text.drain(..start);
        }
        for mark in &mut self.marks {
            mark.range = mark.range.start.saturating_sub(start).min(self.text.len())
                ..mark.range.end.saturating_sub(start).min(self.text.len());
        }
        self.marks.retain(|m| !m.range.is_empty());
        for (at, _) in &mut self.pictures {
            *at = at.saturating_sub(start).min(self.text.len());
        }
        self
    }
}

pub(super) struct Drawer<'a> {
    pub src: &'a str,
    pub look: &'a Look,
    pub refs: &'a Refs,
}

impl Drawer<'_> {
    /// Fall back to plain text if the inline grammar is still loading or the parse hit its limit.
    pub(super) fn draw(&self, parsed: &Parsed, node: Node<'_>, end: usize) -> Inline {
        let span = node.byte_range();
        let layer = parsed
            .injections
            .overlapping(span.clone())
            .find(|layer| layer.span().start == span.start && layer.tree().root().kind() == "inline");
        let mut walk = Walk {
            drawer: self,
            ranges: Vec::new(),
            end,
            out: Inline::default(),
            skip_blanks: false,
            depth: 0,
        };
        match layer {
            Some(layer) => {
                walk.ranges = layer.ranges().collect();
                walk.children(layer.tree().root());
            }
            None => {
                walk.ranges = outside_continuations(node);
                walk.text(span.start, span.end);
            }
        }
        walk.out
    }
}

fn outside_continuations(node: Node<'_>) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut at = node.start_byte();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "block_continuation" {
            ranges.push(at..child.start_byte());
            at = child.end_byte();
        }
    }
    ranges.push(at..node.end_byte());
    ranges.retain(|r| !r.is_empty());
    ranges
}

struct Walk<'d, 'a> {
    drawer: &'d Drawer<'a>,
    ranges: Vec<Range<usize>>,
    end: usize,
    out: Inline,
    skip_blanks: bool,
    depth: usize,
}

impl Walk<'_, '_> {
    fn text(&mut self, from: usize, to: usize) {
        let src = self.drawer.src;
        let to = to.min(self.end);
        let first = self.ranges.partition_point(|r| r.end <= from);
        for i in first..self.ranges.len() {
            let (start, end) = (self.ranges[i].start.max(from), self.ranges[i].end.min(to));
            if self.ranges[i].start >= to {
                break;
            }
            if start < end {
                self.push(&src[start..end]);
            }
        }
    }

    fn push(&mut self, text: &str) {
        for c in text.chars() {
            match c {
                '\n' | '\r' => {
                    if !self.out.text.ends_with([' ', '\n']) {
                        self.out.text.push(' ');
                    }
                    self.skip_blanks = true;
                }
                ' ' | '\t' if self.skip_blanks => {}
                c => {
                    self.out.text.push(c);
                    self.skip_blanks = false;
                }
            }
        }
    }

    fn children(&mut self, node: Node<'_>) {
        let mut at = node.start_byte();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.text(at, child.start_byte());
            self.node(child);
            at = child.end_byte();
        }
        self.text(at, node.end_byte());
    }

    fn node(&mut self, node: Node<'_>) {
        if self.depth >= MAX_DEPTH {
            self.text(node.start_byte(), node.end_byte());
            return;
        }
        self.depth += 1;
        self.markup(node);
        self.depth -= 1;
    }

    fn markup(&mut self, node: Node<'_>) {
        let look = self.drawer.look;
        match node.kind() {
            "emphasis_delimiter" | "code_span_delimiter" | "link_destination" | "link_title" => {}
            "emphasis" => self.styled(node, look.italic),
            "strong_emphasis" => self.styled(node, look.bold),
            // `~~a~~` parses as a strike-through inside another: one face for both.
            "strikethrough" if node.parent().is_some_and(|p| p.kind() == "strikethrough") => {
                self.children(node)
            }
            "strikethrough" => self.styled(node, look.strike),
            "code_span" => self.code_span(node),
            "inline_link" => {
                let url = first(node, "link_destination")
                    .map(|d| destination_text(&self.drawer.src[d.byte_range()]))
                    .unwrap_or_default();
                self.link(node, &url);
            }
            "full_reference_link" | "collapsed_reference_link" | "shortcut_link" => self.reference(node),
            "image" => self.image(node),
            "uri_autolink" => self.autolink(node, ""),
            "email_autolink" => self.autolink(node, "mailto:"),
            "backslash_escape" => {
                let escaped = &self.drawer.src[node.byte_range()];
                self.push(escaped.strip_prefix('\\').unwrap_or(escaped));
            }
            "entity_reference" | "numeric_character_reference" => {
                let written = &self.drawer.src[node.byte_range()];
                match character(written) {
                    Some(c) => self.push(c.encode_utf8(&mut [0; 4])),
                    None => self.push(written),
                }
            }
            "hard_line_break" => self.line_break(),
            "html_tag" => {
                let tag = &self.drawer.src[node.byte_range()];
                if is_line_break_tag(tag) {
                    self.line_break();
                } else {
                    let start = self.out.text.len();
                    self.text(node.start_byte(), node.end_byte());
                    self.out.face(start..self.out.text.len(), look.html, PRIORITY);
                }
            }
            "latex_block" => {
                let start = self.out.text.len();
                self.text(node.start_byte(), node.end_byte());
                self.out.face(start..self.out.text.len(), look.code, PRIORITY);
            }
            _ => self.children(node),
        }
    }

    fn line_break(&mut self) {
        let end = self.out.text.trim_end_matches(' ').len();
        self.out.text.truncate(end);
        self.out.text.push('\n');
        self.skip_blanks = true;
    }

    fn styled(&mut self, node: Node<'_>, face: Option<FaceId>) {
        let start = self.out.text.len();
        self.children(node);
        self.out.face(start..self.out.text.len(), face, PRIORITY);
    }

    /// Strip one space from each end only when both have one and the span isn't all whitespace.
    fn code_span(&mut self, node: Node<'_>) {
        let mut cursor = node.walk();
        let delimiters: Vec<Node<'_>> = node
            .children(&mut cursor)
            .filter(|c| c.kind() == "code_span_delimiter")
            .collect();
        let (from, to) = match (delimiters.first(), delimiters.last()) {
            (Some(open), Some(close)) if open.id() != close.id() => (open.end_byte(), close.start_byte()),
            _ => (node.start_byte(), node.end_byte()),
        };
        let start = self.out.text.len();
        self.text(from, to);
        let written = &self.out.text[start..];
        if written.len() > 2
            && written.starts_with(' ')
            && written.ends_with(' ')
            && !written.trim().is_empty()
        {
            self.out.text.pop();
            self.out.text.remove(start);
        }
        self.out
            .face(start..self.out.text.len(), self.drawer.look.code, PRIORITY);
    }

    fn link(&mut self, node: Node<'_>, url: &str) {
        let start = self.out.text.len();
        match first(node, "link_text") {
            Some(text) => self.children(text),
            None => self.text(node.start_byte(), node.end_byte()),
        }
        let range = start..self.out.text.len();
        self.out.face(range.clone(), self.drawer.look.link, LINK_PRIORITY);
        self.out.button(range, url, LINK_PRIORITY);
    }

    fn reference(&mut self, node: Node<'_>) {
        let src = self.drawer.src;
        let label = first(node, "link_label")
            .or_else(|| first(node, "link_text"))
            .map(|label| &src[label.byte_range()]);
        match label.and_then(|label| self.drawer.refs.get(label)) {
            Some(url) => {
                let url = url.to_owned();
                self.link(node, &url);
            }
            None => self.children(node),
        }
    }

    /// Keep alt text plain so nested pictures aren't drawn.
    fn image(&mut self, node: Node<'_>) {
        let src = self.drawer.src;
        let alt = first(node, "image_description")
            .map(|d| self.plain(d))
            .unwrap_or_default();
        let url = first(node, "link_destination")
            .map(|d| destination_text(&src[d.byte_range()]))
            .or_else(|| {
                let label = first(node, "link_label")
                    .filter(|n| !normalized(&src[n.byte_range()]).is_empty())
                    .or_else(|| first(node, "image_description"))?;
                self.drawer.refs.get(&src[label.byte_range()]).map(str::to_owned)
            })
            .unwrap_or_default();
        let start = self.out.text.len();
        if alt.is_empty() {
            self.push("[image]");
        } else {
            self.push("[image: ");
            self.push(&alt);
            self.push("]");
        }
        let range = start..self.out.text.len();
        self.out.face(range.clone(), self.drawer.look.image, PRIORITY);
        // Keep remote URLs as buttons so rendering never fetches them.
        if let Some(file) = link::picture(&url) {
            self.out
                .pictures
                .push((start, file.to_string_lossy().into_owned()));
        }
        self.out.button(range, &url, PRIORITY);
    }

    fn autolink(&mut self, node: Node<'_>, scheme: &str) {
        let written = &self.drawer.src[node.byte_range()];
        let inner = written
            .strip_prefix('<')
            .and_then(|w| w.strip_suffix('>'))
            .unwrap_or(written);
        let start = self.out.text.len();
        self.push(inner);
        let range = start..self.out.text.len();
        self.out.face(range.clone(), self.drawer.look.link, LINK_PRIORITY);
        self.out.button(range, &format!("{scheme}{inner}"), LINK_PRIORITY);
    }

    fn plain(&mut self, node: Node<'_>) -> String {
        let outer = std::mem::take(&mut self.out);
        let skip_blanks = std::mem::replace(&mut self.skip_blanks, true);
        self.children(node);
        let drawn = std::mem::replace(&mut self.out, outer);
        self.skip_blanks = skip_blanks;
        drawn.text.replace('\n', " ").trim().to_owned()
    }
}

fn is_line_break_tag(tag: &str) -> bool {
    let inner = tag
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim_end_matches('/');
    inner.trim().eq_ignore_ascii_case("br")
}

const ENTITIES: [(&str, char); 24] = [
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
    ("nbsp", '\u{a0}'),
    ("copy", '©'),
    ("reg", '®'),
    ("trade", '™'),
    ("hellip", '…'),
    ("mdash", '—'),
    ("ndash", '–'),
    ("laquo", '«'),
    ("raquo", '»'),
    ("lsquo", '‘'),
    ("rsquo", '’'),
    ("ldquo", '“'),
    ("rdquo", '”'),
    ("larr", '←'),
    ("rarr", '→'),
    ("uarr", '↑'),
    ("darr", '↓'),
    ("times", '×'),
    ("middot", '·'),
];

fn character(written: &str) -> Option<char> {
    let name = written.strip_prefix('&')?.strip_suffix(';')?;
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return Some(
            char::from_u32(code)
                .filter(|&c| !ned_core::link::hidden_control(c))
                .unwrap_or('\u{fffd}'),
        );
    }
    ENTITIES.iter().find(|(n, _)| *n == name).map(|&(_, c)| c)
}
