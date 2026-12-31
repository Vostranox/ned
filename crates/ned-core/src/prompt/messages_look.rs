// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `Messages` folds repeats for display only. Search, copy and save see every line.

use std::collections::VecDeque;
use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

use ned_base::{BufferId, FaceId};
use ned_text::{
    DecorKind, DecorScope, Decoration, EolStyle, FoldPlaceholder, FringeItem, FringeSide, Gravity, Reveal,
    StyledText, Text,
};

use super::messages::{Logged, Shown};
use crate::diagnostics::store::Severity;
use crate::editor::Editor;
use crate::face::fringe::SEVERITY_MARKS;
use crate::face::{FaceSpec, Weight};
use crate::registry::{RegisterError, Registrar};

pub const TIME_FACE: &str = "messages-time";
pub const COUNT_FACE: &str = "messages-count";
const MARK_FACES: [&str; 3] = ["list-error-mark", "list-warning-mark", "list-info-mark"];

const NAMESPACE: &str = "messages.look";

#[derive(Clone, Copy, Debug)]
struct Faces {
    marks: [Option<FaceId>; 3],
    time: Option<FaceId>,
    count: Option<FaceId>,
}

impl Faces {
    fn of(ed: &Editor) -> Faces {
        Faces {
            marks: MARK_FACES.map(|name| ed.reg.faces.id(name)),
            time: ed.reg.faces.id(TIME_FACE),
            count: ed.reg.faces.id(COUNT_FACE),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LineInfo {
    head: bool,
    severity: Option<Severity>,
    at: Option<SystemTime>,
}

/// Aligns `shown` with the end of the buffer. Each line before the recorded messages counts
/// as a separate message with no known time.
fn line_infos(shown: &VecDeque<Shown>, lines: u32) -> Vec<LineInfo> {
    let lines = lines as usize;
    let known: usize = shown.iter().map(|s| s.lines as usize).sum();
    let mut infos = vec![
        LineInfo {
            head: true,
            ..LineInfo::default()
        };
        lines.saturating_sub(known)
    ];
    let skip = known.saturating_sub(lines);
    let per_line = shown.iter().flat_map(|s| {
        (0..s.lines).map(move |k| LineInfo {
            head: k == 0 && s.head,
            severity: s.severity,
            at: Some(s.at),
        })
    });
    infos.extend(per_line.skip(skip));
    infos
}

/// The prefix length in bytes includes one following space if present.
fn prefix(line: &str) -> Option<(usize, Severity)> {
    let rest = line.strip_prefix("[ned][")?;
    let (word, after) = rest.split_once(']')?;
    if word.is_empty() || !word.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let len = "[ned][".len() + word.len() + 1 + usize::from(after.starts_with(' '));
    let severity = match word {
        "error" => Severity::Error,
        "warning" => Severity::Warning,
        _ => Severity::Info,
    };
    Some((len, severity))
}

/// `at` as a time of day, `HH:MM:SS`, `offset` seconds east of UTC.
fn clock_text(at: SystemTime, offset: i64) -> Option<String> {
    let secs = i64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
    let day = secs.checked_add(offset)?.rem_euclid(86_400);
    Some(format!("{:02}:{:02}:{:02}", day / 3600, day / 60 % 60, day % 60))
}

/// The local zone's offset at `at` (UTC before the zone is read).
fn local_offset(at: SystemTime) -> i64 {
    let secs = at
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0);
    ned_platform::time::local().map_or(0, |zone| i64::from(zone.offset_at(secs)))
}

fn line_text(text: &Text, line: u32) -> std::borrow::Cow<'_, str> {
    text.slice(text.line_range(line)).to_cow()
}

pub(super) fn run_start(text: &Text, shown: &VecDeque<Shown>, line: u32) -> u32 {
    start_of_run(text, &line_infos(shown, text.line_count()), line)
}

fn same_role(infos: &[LineInfo], a: u32, b: u32) -> bool {
    let role = |line: u32| infos.get(line as usize).map(|i| (i.head, i.severity));
    role(a) == role(b)
}

fn start_of_run(text: &Text, infos: &[LineInfo], mut line: u32) -> u32 {
    let shown = line_text(text, line);
    while line > 0 && same_role(infos, line - 1, line) && line_text(text, line - 1) == shown {
        line -= 1;
    }
    line
}

fn decoration(range: Range<usize>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: 5,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn decorations(
    text: &Text,
    infos: &[LineInfo],
    lines: Range<u32>,
    faces: &Faces,
    offset: &dyn Fn(SystemTime) -> i64,
) -> Vec<Decoration> {
    let mut out = Vec::new();
    let mut line = lines.start;
    while line < lines.end {
        let shown = line_text(text, line);
        let mut end = line + 1;
        while end < lines.end && same_role(infos, line, end) && line_text(text, end) == shown {
            end += 1;
        }
        let info = infos.get(line as usize).copied().unwrap_or_default();
        let start = text.line_range(line).start;
        let line_end = start + shown.len();
        if info.head {
            let prefixed = prefix(&shown);
            if let Some((len, _)) = prefixed {
                out.push(decoration(
                    start..start + len,
                    DecorKind::Conceal { replacement: None },
                ));
            }
            let severity = info
                .severity
                .or(prefixed.map(|(_, severity)| severity))
                .unwrap_or(Severity::Info);
            let mark = match severity {
                Severity::Error => 0,
                Severity::Warning => 1,
                _ => 2,
            };
            if let Some(face) = faces.marks[mark] {
                let item = FringeItem {
                    bitmap: SEVERITY_MARKS[mark],
                    face,
                    priority: 5,
                };
                let side = FringeSide::Left;
                out.push(decoration(start..start, DecorKind::Fringe { side, item }));
            }
        }
        let repeats = end - line;
        if repeats > 1 {
            let folded = text.line_range(line + 1).start..text.line_range(end).start;
            let fold = DecorKind::Fold {
                placeholder: FoldPlaceholder::None,
                reveal: Reveal::OnSearch,
            };
            out.push(decoration(folded, fold));
            let count = StyledText::plain(&format!("×{repeats}"), faces.count);
            let style = EolStyle::Trailing { gap: 1 };
            out.push(decoration(
                line_end..line_end,
                DecorKind::Eol { text: count, style },
            ));
        }
        let newest = infos.get(end as usize - 1).copied().unwrap_or_default();
        if let Some(at) = newest.at.filter(|_| newest.head)
            && let Some(time) = clock_text(at, offset(at))
        {
            let time = StyledText::plain(&time, faces.time);
            let style = EolStyle::RightAligned {
                reserved: 1,
                min_room: 10,
            };
            out.push(decoration(
                line_end..line_end,
                DecorKind::Eol { text: time, style },
            ));
        }
        line = end;
    }
    out
}

/// Redraw whole runs, including the first one if trimming cut its decorations.
fn decorate(ed: &mut Editor, buffer: BufferId, from: u32, head: bool) {
    let ns = crate::decor::namespace(ed, NAMESPACE);
    let faces = Faces::of(ed);
    ed.flush(buffer);
    let Some(b) = ed.buffers.get(buffer) else {
        return;
    };
    let text = b.text();
    let lines = text.line_count();
    let infos = line_infos(&ed.messages.shown, lines);
    let from = start_of_run(text, &infos, from.min(lines.saturating_sub(1)));
    let first_end = if head && lines > 0 {
        let first = line_text(text, 0);
        (1..lines)
            .find(|&l| !same_role(&infos, 0, l) || line_text(text, l) != first)
            .unwrap_or(lines)
    } else {
        0
    };
    let mut swaps = Vec::new();
    if first_end >= from {
        swaps.push((
            0..text.len(),
            decorations(text, &infos, 0..lines, &faces, &local_offset),
        ));
    } else {
        let tail = text.line_range(from).start..text.len();
        swaps.push((
            tail,
            decorations(text, &infos, from..lines, &faces, &local_offset),
        ));
        if first_end > 0 {
            let first = 0..text.line_range(first_end).start;
            swaps.push((
                first,
                decorations(text, &infos, 0..first_end, &faces, &local_offset),
            ));
        }
    }
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    for (within, decorations) in swaps {
        b.derived().decor.replace(ns, Some(within), decorations);
    }
}

pub(crate) fn appended(
    ed: &mut Editor,
    buffer: BufferId,
    appended: &[(std::sync::Arc<str>, Logged)],
    dropped: usize,
    at: SystemTime,
) {
    ed.messages.showed(appended, dropped, at);
    ed.flush(buffer);
    let new_lines: u32 = appended
        .iter()
        .map(|(line, _)| u32::try_from(line.split('\n').count()).unwrap_or(u32::MAX))
        .sum();
    let lines = ed.buffers.get(buffer).map_or(0, |b| b.text().line_count());
    decorate(ed, buffer, lines.saturating_sub(new_lines), dropped > 0);
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let shadow = crate::face::ensure_face(reg.editor(), "shadow");
    let time = FaceSpec {
        inherit: smallvec::smallvec![shadow],
        ..FaceSpec::default()
    };
    let count = FaceSpec {
        weight: Some(Weight(700)),
        ..time.clone()
    };
    reg.face(TIME_FACE, time);
    reg.face(COUNT_FACE, count);
    Ok(())
}
