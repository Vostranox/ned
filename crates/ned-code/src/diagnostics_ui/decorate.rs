// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Limit diagnostic underlines to short ranges to avoid marking entire functions.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, NamespaceId, Pos, Prio, Version};
use ned_core::diagnostics::map::current;
use ned_core::diagnostics::{DiagTags, Diagnostic, Severity};
use ned_core::{Cx, Editor, TaskScope, decor};
use ned_text::{Assoc, ChangeSet, DecorKind, DecorScope, Decoration, FringeItem, FringeSide, Gravity, Text};

use super::{Faces, ON_CORE, enabled, faces, ui};
use crate::util::symbol_bounds;

pub const NAMESPACE: &str = "diagnostics";

const MAX_LINES: u32 = 4;

fn priority(severity: Severity) -> i32 {
    match severity {
        Severity::Error => 30,
        Severity::Warning => 20,
        Severity::Info | Severity::Hint => 10,
    }
}

/// Even a synchronous rebuild must invalidate older work still on the CPU pool.
pub(crate) fn redecorate(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let ns = decor::namespace(ed, NAMESPACE);
    let faces = faces(ed);
    let snapshot = current(ed);
    let diags: Arc<[Diagnostic]> = if enabled(ed) {
        Arc::from(snapshot.of(b))
    } else {
        Arc::from([])
    };
    let state = ui(ed);
    state.next_ticket += 1;
    let ticket = state.next_ticket;
    state.decorating.insert(b, ticket);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if diags.len() <= ON_CORE {
        let decorations = decorations(buffer.text(), &diags, &faces);
        buffer.derived().decor.replace(ns, None, decorations);
        return;
    }
    let (text, version) = (buffer.text().clone(), buffer.version());
    let cpu = cx.services().cpu.clone();
    cx.spawn(TaskScope::Detached, "diagnostics.decorate", move |core| {
        Box::pin(async move {
            let made = cpu
                .run(Prio::Interactive, CancelToken::detached(), move |_| {
                    decorations(&text, &diags, &faces)
                })
                .await;
            if let Ok(made) = made {
                let _ = core.update(|cx| swap_in(cx.editor(), b, ns, ticket, version, made));
            }
        })
    });
}

fn swap_in(
    ed: &mut Editor,
    b: BufferId,
    ns: NamespaceId,
    ticket: u64,
    version: Version,
    mut made: Vec<Decoration>,
) {
    if ui(ed).decorating.get(&b) != Some(&ticket) {
        return;
    }
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if buffer.version() != version {
        let Some(changes) = buffer.changes().since(version) else {
            return;
        };
        moved(&mut made, &changes);
    }
    buffer.derived().decor.replace(ns, None, made);
}

/// Match the store's range mapping by excluding text inserted at either edge.
pub(crate) fn moved(decorations: &mut [Decoration], changes: &ChangeSet) {
    for d in decorations {
        let start = changes.map(d.range.start, Assoc::After);
        let end = changes.map(d.range.end, Assoc::Before).max(start);
        d.range = start..end;
    }
}

/// Fringe grouping assumes diagnostics are sorted by position.
fn decorations(text: &Text, diags: &[Diagnostic], faces: &Faces) -> Vec<Decoration> {
    let mut out = Vec::with_capacity(diags.len() * 2);
    let mut marked: Option<(u32, usize)> = None;
    for d in diags {
        let range = shown_range(text, d.range.clone());
        let level = faces.level(d.severity);
        // The shown range starts on the diagnostic's line: an empty range shows within its line.
        let line = text.line_of(range.start);
        let span = text.line_range(line);
        let short = range.end <= span.end || text.line_of(range.end) - line < MAX_LINES;
        if short && !range.is_empty() {
            out.push(Decoration {
                priority: priority(d.severity),
                ..Decoration::highlight(range.clone(), level.underline)
            });
            if d.tags.contains(DiagTags::DEPRECATED) {
                out.push(Decoration {
                    kind: DecorKind::Underlay {
                        face: faces.deprecated,
                    },
                    ..Decoration::highlight(range.clone(), faces.deprecated)
                });
            }
            if d.tags.contains(DiagTags::UNNECESSARY) {
                out.push(Decoration {
                    priority: ned_core::syntax::decorator::PRIORITY + 1,
                    ..Decoration::highlight(range, faces.unnecessary)
                });
            }
        }
        match marked {
            Some((at, index)) if at == line => {
                if let DecorKind::Fringe { item, .. } = &mut out[index].kind
                    && i32::from(item.priority) < priority(d.severity)
                {
                    *item = fringe(level.fringe, d.severity);
                }
            }
            _ => {
                marked = Some((line, out.len()));
                out.push(Decoration {
                    range: span.start..span.start,
                    kind: DecorKind::Fringe {
                        side: FringeSide::Left,
                        item: fringe(level.fringe, d.severity),
                    },
                    priority: 0,
                    scope: DecorScope::Buffer,
                    gravity: (Gravity::Left, Gravity::Left),
                    evaporate: false,
                    data: None,
                });
            }
        }
    }
    out
}

fn fringe(face: ned_base::FaceId, severity: Severity) -> FringeItem {
    let [error, warning, info] = ned_core::face::fringe::SEVERITY_MARKS;
    FringeItem {
        bitmap: match severity {
            Severity::Error => error,
            Severity::Warning => warning,
            Severity::Info | Severity::Hint => info,
        },
        face,
        priority: i16::try_from(priority(severity)).unwrap_or(i16::MAX),
    }
}

/// Empty ranges expand within their line. A position between CR and LF counts as line end.
pub(crate) fn shown_range(text: &Text, range: Range<Pos>) -> Range<Pos> {
    if !range.is_empty() {
        return range;
    }
    if let Some(symbol) = symbol_bounds(text, range.start) {
        return symbol;
    }
    let at = text.floor_char_boundary(range.start.min(text.len()));
    let line = text.line_range(text.line_of(at));
    let at = at.min(line.end);
    if at < line.end {
        at..text.grapheme_next(at)
    } else if at > line.start {
        text.grapheme_prev(at)..at
    } else {
        at..at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_position_between_cr_and_lf_shows_at_its_line_s_end() {
        let text = Text::from("ab\r\ncd\r\n");
        assert_eq!(shown_range(&text, 3..3), 0..2, "the symbol before the line's end");
        let blank = Text::from("a \r\n");
        assert_eq!(shown_range(&blank, 3..3), 1..2, "the character before it");
    }
}
