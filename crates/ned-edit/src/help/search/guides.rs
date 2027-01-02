// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::sync::LazyLock;

use crate::help::examples::{Index, Snippet};
use crate::help::guide::{self, GuidePage};

/// Don't quote index entries as explanations on a name's page.
const LISTS: [&str; 1] = ["index"];

#[derive(Debug)]
pub(crate) struct Paragraph {
    pub(crate) page: &'static GuidePage,
    /// Zero-based line in [`guide::shown_text`] before reflow.
    pub(crate) line: usize,
    pub(crate) text: String,
}

#[derive(Debug)]
pub(crate) struct Library {
    pub(crate) paragraphs: Vec<Paragraph>,
    pub(crate) snippets: Index,
}

pub(crate) fn library() -> &'static Library {
    static LIBRARY: LazyLock<Library> = LazyLock::new(|| {
        let mut paragraphs = Vec::new();
        for page in guide::PAGES.iter().filter(|p| !LISTS.contains(&p.name)) {
            paragraphs.extend(paragraphs_of(page));
        }
        let snippets = Index::of(guide::PAGES.iter().map(|p| (p.name, p.text)));
        Library { paragraphs, snippets }
    });
    &LIBRARY
}

fn paragraphs_of(page: &'static GuidePage) -> Vec<Paragraph> {
    let mut out = Vec::new();
    let mut open: Option<Paragraph> = None;
    let mut code = false;
    for (n, line) in guide::shown_text(page).lines().enumerate() {
        let fence = line.trim_start().starts_with("```");
        let numbered_text = numbered(line);
        let item = line.starts_with("- ") || numbered_text.is_some();
        let ends = fence || code || line.trim().is_empty() || line.starts_with('#') || item;
        if ends && let Some(done) = open.take() {
            out.push(done);
        }
        if fence {
            code = !code;
            continue;
        }
        if code || line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let text = numbered_text.unwrap_or_else(|| line.trim().trim_start_matches("- "));
        match &mut open {
            Some(p) => {
                p.text.push(' ');
                p.text.push_str(text);
            }
            None => {
                open = Some(Paragraph {
                    page,
                    line: n,
                    text: text.to_owned(),
                });
            }
        }
    }
    out.extend(open);
    out
}

fn numbered(line: &str) -> Option<&str> {
    let (number, rest) = line.split_once(". ")?;
    number.parse::<u32>().ok().map(|_| rest.trim())
}

/// A dot can be part of a name or the full stop at the end of a sentence.
pub(crate) fn names(text: &str, name: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | '-');
    text.match_indices(name).any(|(at, _)| {
        let before = text[..at].chars().next_back().is_none_or(|c| !part(c));
        let rest = &text[at + name.len()..];
        let after = rest
            .chars()
            .next()
            .is_none_or(|c| !part(c) || c == '.' && rest[1..].chars().next().is_none_or(char::is_whitespace));
        before && after
    })
}

pub(crate) fn snippet_name(snippet: &Snippet) -> &str {
    let first = snippet
        .code
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    let comment = first
        .trim()
        .strip_prefix("--")
        .or_else(|| first.trim().strip_prefix('#'))
        .map(str::trim);
    comment.unwrap_or_else(|| first.trim())
}

/// Search results identify a bundled example by its title.
pub(crate) fn snippet_named(name: &str) -> Option<&'static Snippet> {
    library().snippets.all().iter().find(|s| snippet_name(s) == name)
}

pub(crate) fn snippet_line(snippet: &Snippet) -> usize {
    guide::page_named(&snippet.page).map_or(0, |page| guide::shown_line(page, snippet.line.saturating_sub(1)))
}

#[test]
fn every_example_title_opens_its_own_snippet() {
    for example in library().snippets.all() {
        let title = snippet_name(example);
        assert!(
            !title.is_empty() && snippet_named(title).is_some_and(|found| std::ptr::eq(found, example)),
            "Give {}:{} a unique example title in its first comment ({title:?})",
            example.page,
            example.line
        );
    }
}
