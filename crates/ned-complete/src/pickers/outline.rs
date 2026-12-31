// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, Prio, Version};
use ned_core::command::{Args, CmdResult, Invocation};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::language_def;
use ned_core::{AsyncCx, CmdError, Editor};
use ned_text::Text;

use super::{command, visit};
use crate::session::{self, Choice, SessionSpec, SortOrder};
use crate::source::fixed::StaticSource;
use crate::source::inproc::InProcSource;
use crate::source::{Candidate, CandidateBatch, Category, Source};

const MARKDOWN: &str = "markdown";

fn headings(buffer: BufferId, text: &Text, markdown: bool) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for line in 0..text.line_count() {
        let range = text.line_range(line);
        let row = text.slice(range.clone()).to_cow();
        let row = row.trim_end_matches(['\n', '\r']);
        let row = if markdown {
            let trimmed = row.trim_start_matches(' ');
            if row.len() - trimmed.len() > 3 {
                continue;
            }
            trimmed
        } else {
            row
        };
        let heading = if markdown {
            match fence {
                Some((marker, length)) => {
                    let tail = row.trim_start_matches(marker);
                    if row.len() - tail.len() >= length && tail.trim().is_empty() {
                        fence = None;
                    }
                    false
                }
                None if row.starts_with("```") || row.starts_with("~~~") => {
                    let marker = char::from(row.as_bytes()[0]);
                    let tail = row.trim_start_matches(marker);
                    if marker != '`' || !tail.contains('`') {
                        fence = Some((marker, row.len() - tail.len()));
                    }
                    false
                }
                None => {
                    let hashes = row.chars().take_while(|c| *c == '#').count();
                    (1..=6).contains(&hashes) && row[hashes..].starts_with([' ', '\t'])
                }
            }
        } else {
            let stars = row.chars().take_while(|c| *c == '*').count();
            row.starts_with('\u{c}') || (stars > 0 && row[stars..].starts_with([' ', '\t']))
        };
        if heading {
            out.push(Candidate::new(row).with_target(Target::Location {
                file: FileRef::Buffer(buffer),
                at: LocPos::Byte(range.start),
                end: None,
            }));
        }
    }
    out
}

fn snapshot(ed: &Editor, buffer: BufferId) -> Option<(Version, Text, bool)> {
    let b = ed.buffers.get(buffer)?;
    let markdown = language_def(ed, buffer).is_some_and(|l| &*l.name == MARKDOWN);
    Some((b.version(), b.text().clone(), markdown))
}

fn outline(version: Version, source: Rc<dyn Source>) -> SessionSpec {
    SessionSpec {
        require_match: true,
        sort: SortOrder::Store,
        position: Some(Rc::new(move |b, at| {
            if b.version() == version {
                Some(at)
            } else {
                b.changes().map_char(version, at)?
            }
        })),
        ..SessionSpec::new("Go to heading: ", source)
    }
}

fn pick(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let buffer = inv.buffer;
        let (version, text, markdown) = core
            .read(|r| snapshot(r.editor(), buffer))?
            .ok_or(CmdError::Cancelled)?;
        let found = core
            .services()
            .cpu
            .clone()
            .run(Prio::Interactive, inv.cancel.clone(), move |_| {
                headings(buffer, &text, markdown)
            })
            .await
            .map_err(|_| CmdError::Cancelled)?;
        if found.is_empty() {
            return Err(CmdError::user("No headings"));
        }
        let source = StaticSource::new("outline", Category::Location, found);
        let mut spec = outline(version, Rc::new(source));
        spec.refresh = Some(Rc::new(move |cx, _| {
            let (version, text, markdown) = snapshot(cx.reader().editor(), buffer).unwrap_or_default();
            let source = InProcSource::new(
                "outline",
                Category::Location,
                Arc::new(move |_, sink| {
                    let _ = sink.push_blocking(CandidateBatch(headings(buffer, &text, markdown)));
                }),
                false,
            );
            Ok(outline(version, Rc::new(source)))
        }));
        match session::pick(&core, Asker::of(&inv), spec).await? {
            Choice::Candidate(Candidate {
                target: Some(target), ..
            }) => visit::jump(&core, &inv, &target).await,
            _ => Ok(()),
        }
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    command(
        reg,
        "outline.pick",
        "Go to one of the headings of the buffer: Markdown's `#` lines, else the lines that start with `*`.",
        pick,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_headings_and_fences_allow_at_most_three_spaces() {
        let text = Text::from(
            "   # One\n  ~~~\n# code\n   ~~~\n    ~~~\n    # code\n\t# code\n```code```\n ## Two\n",
        );
        let found = headings(BufferId::default(), &text, true);
        let labels: Vec<_> = found.iter().map(|c| &*c.text).collect();
        assert_eq!(labels, ["# One", "## Two"]);
    }
}
