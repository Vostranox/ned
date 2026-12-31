// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Display-only layout of git log lines. Git's ASCII graph stays in the buffer for copying.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, Pos, ViewId};
use ned_core::buffer::Buffer;
use ned_core::decor::lines::{LineLook, LineLookSlot, LineSight};
use ned_core::face::{ColorRef, FaceSpec, Weight, register_pill};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{CmdError, Cx};
use ned_git::parse::log::{GraphRow, LogEntry};
use ned_text::{CursorRel, DecorKind, DecorScope, Decoration, Gravity, Side, StyledText, Text};
use parking_lot::Mutex;

use crate::log::{self, Commits, LogSpec, LogState, MarginFaces};
use crate::status::{self, RefKind};
use crate::{graph, revision_look};

#[derive(Clone, Copy, Debug)]
pub(crate) struct LookFaces {
    local: FaceId,
    remote: FaceId,
    tag: FaceId,
    head: FaceId,
    author: FaceId,
    pub(crate) age: FaceId,
}

impl LookFaces {
    fn register(reg: &mut Registrar<'_>) -> LookFaces {
        let palette = |name: &str| Some(ColorRef::Palette(Arc::from(name)));
        let local = register_pill(reg, "git-ref-pill-local", "niagara2", "tint-niagara2-25", false);
        let remote = register_pill(reg, "git-ref-pill-remote", "green", "tint-green-25", false);
        let tag = register_pill(reg, "git-ref-pill-tag", "wisteria", "tint-wisteria-25", false);
        let head = register_pill(reg, "git-ref-pill-head", "niagara2", "tint-niagara2-38", true);
        // As in Zed's Git graph, show authors in muted text at regular weight.
        let author = reg.face(
            "git-log-author-muted",
            FaceSpec {
                fg: palette("fg-muted"),
                weight: Some(Weight(400)),
                ..FaceSpec::default()
            },
        );
        let age = reg.face(
            "git-log-age",
            FaceSpec {
                fg: palette("quartz0"),
                ..FaceSpec::default()
            },
        );
        LookFaces {
            local,
            remote,
            tag,
            head,
            author,
            age,
        }
    }

    pub(crate) fn pill(&self, kind: RefKind) -> FaceId {
        match kind {
            RefKind::Head => self.head,
            RefKind::Local => self.local,
            RefKind::Remote => self.remote,
            RefKind::Tag => self.tag,
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let faces = LookFaces::register(reg);
    reg.extension(faces);
    revision_look::install(reg)
}

struct LogLook {
    graph_cap: usize,
    // A streaming batch may arrive between two rows of the same frame.
    columns: Mutex<(u64, graph::Widths)>,
    state: Arc<LogState>,
    faces: LookFaces,
    margin: MarginFaces,
}

impl std::fmt::Debug for LogLook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogLook").finish_non_exhaustive()
    }
}

pub(crate) fn attach(cx: &mut Cx<'_>, b: BufferId, state: &Arc<LogState>) {
    let ed = cx.editor();
    let (Some(&faces), Some(&margin)) = (ed.ext.get::<LookFaces>(), ed.ext.get::<MarginFaces>()) else {
        return;
    };
    let graph_cap = opt(ed, log::LOG_GRAPH_MAX_WIDTH, b, ViewId::default()) as usize;
    if let Some(buffer) = ed.buffers.get_mut(b) {
        let look = LogLook {
            graph_cap,
            columns: Mutex::default(),
            state: Arc::clone(state),
            faces,
            margin,
        };
        buffer.ext.insert(LineLookSlot(Arc::new(look)));
    }
}

pub(crate) fn width_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let logs: Vec<_> = ed
        .buffers
        .iter()
        .filter_map(|(b, _)| Some((b, log::state_of(ed, b)?)))
        .collect();
    for (b, state) in logs {
        attach(cx, b, &state);
    }
    Ok(Value::Nil)
}

pub(crate) fn decoration(range: Range<Pos>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: 10,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    }
}

pub(crate) fn more_button(range: Range<Pos>) -> Decoration {
    let kind = DecorKind::Button {
        command: Arc::from(log::DOUBLE_LIMIT),
        args: None,
    };
    Decoration {
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: true,
        ..decoration(range, kind)
    }
}

pub(crate) fn pill_over(range: Range<Pos>, pill: FaceId, f: &mut dyn FnMut(Decoration)) {
    let space = |anchor: Pos| {
        decoration(
            anchor..anchor,
            DecorKind::Inline {
                text: StyledText::plain(" ", Some(pill)),
                side: Side::Before,
                cursor: CursorRel::AfterText,
            },
        )
    };
    f(space(range.start));
    f(space(range.end));
    f(decoration(range, DecorKind::Highlight { face: pill }));
}

pub(crate) fn pill_text(text: &str, pill: FaceId) -> StyledText {
    StyledText::plain(&format!(" {text} "), Some(pill))
}

/// The part of the buffer's subject field that must change to fit the displayed graph and ref pills.
fn fit(text: &str, pad: usize, subject: &str, used: usize, width: usize) -> Option<(Range<usize>, String)> {
    let (shown, shown_pad) = log::subject_and_pad(subject, used, width);
    if text == shown && pad == shown_pad {
        return None;
    }
    let kept = text
        .char_indices()
        .zip(shown.chars())
        .find(|&((_, a), b)| a != b)
        .map_or(text.len().min(shown.len()), |((at, _), _)| at);
    let rest = format!("{}{}", &shown[kept..], " ".repeat(shown_pad));
    Some((kept..text.len() + pad, rest))
}

/// Keep the full subject in the buffer. Use the installed spans so a pending change
/// of date style cannot move the columns of rows still on screen.
pub(crate) fn fit_list_margin(
    buffer: &Buffer,
    line: u32,
    faces: &MarginFaces,
    cols: usize,
    decos: &mut Vec<Decoration>,
) {
    let text = buffer.text();
    let range = text.line_range(line);
    let mut author = None;
    for (span, props) in buffer.spans().runs(range.clone()) {
        if props.face == Some(faces.author) {
            author = Some(span.start);
        }
        if props.face != Some(faces.date) {
            continue;
        }
        // Dates and ages are ASCII. Share the room after the hash or stash
        // selector between the subject and the author, up to the normal name width.
        let before_date = cols.saturating_sub(range.end - span.start);
        let start = author.unwrap_or(span.start);
        let name_cols = if author.is_some() {
            (before_date.saturating_sub(status::LABEL_WIDTH) / 2).min(log::AUTHOR_WIDTH + 1)
        } else {
            0
        };
        fit_column(text, range.start..start, before_date - name_cols, None, decos);
        if author.is_some() {
            fit_column(text, start..span.start, name_cols, Some(faces.author), decos);
        }
        break;
    }
}

/// Each field includes its trailing space. Conceal only the changed tail.
fn fit_column(
    text: &Text,
    range: Range<Pos>,
    cols: usize,
    face: Option<FaceId>,
    decos: &mut Vec<Decoration>,
) {
    let field = text.slice(range.clone()).to_cow();
    let cells = log::cells(&field);
    if cells <= cols && !field.contains('\t') {
        return;
    }
    let value = field.trim_end_matches(' ');
    let pad = field.len() - value.len();
    if cols == 0 {
        decos.push(decoration(range, DecorKind::Conceal { replacement: None }));
    } else if let Some((cut, shown)) = fit(value, pad, value, 0, cols.min(cells).saturating_sub(1)) {
        decos.push(crate::status_look::conceal(
            range.start + cut.start..range.end,
            StyledText::plain(&shown, face),
        ));
    }
}

/// A clipped subject may have no bytes in the buffer.
fn replacement(range: Range<Pos>, text: &str) -> Decoration {
    let text = StyledText::plain(text, None);
    let kind = if range.is_empty() {
        DecorKind::Inline {
            text,
            side: Side::Before,
            cursor: CursorRel::AfterText,
        }
    } else {
        DecorKind::Conceal {
            replacement: Some(text),
        }
    };
    decoration(range, kind)
}

struct Row<'a> {
    start: Pos,
    row: &'a GraphRow,
    hash_len: usize,
    goes_on: bool,
}

/// 64 hex digits for a SHA-256 object name, plus a space.
const HASH_LEAD: usize = 65;

/// Read the text directly. Section items can arrive after the text.
fn commit_of(text: &Text, line: u32) -> Option<String> {
    let range = text.line_range(line);
    // With a short hash the byte limit can fall inside a UTF-8 character in the subject.
    let end = text.floor_char_boundary(range.end.min(range.start + HASH_LEAD));
    let lead = text.slice(range.start..end).to_cow();
    let (hash, _) = lead.split_once(' ')?;
    (hash.len() >= 4 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hash.to_owned())
}

impl LogLook {
    fn widths(&self, text: &Text, loaded: graph::Widths) -> graph::Widths {
        let mut columns = self.columns.lock();
        if columns.0 != text.stamp() {
            *columns = (
                text.stamp(),
                graph::Widths {
                    graph: loaded.graph.clamp(1, self.graph_cap),
                    ..loaded
                },
            );
        }
        columns.1
    }

    /// Indented graph rows belong to the preceding commit.
    fn row<'a>(text: &Text, line: u32, commits: &'a Commits) -> Option<Row<'a>> {
        if line >= text.line_count() {
            return None;
        }
        let start = text.line_range(line).start;
        let indented = |l| {
            let at = text.line_range(l).start;
            text.get_slice(at..at + 1)
                .is_some_and(|lead| lead.to_cow() == " ")
        };
        let limit = u32::try_from(commits.max_graph_after).unwrap_or(u32::MAX);
        let commit = (line.saturating_sub(limit)..=line)
            .rev()
            .find(|&l| !indented(l))?;
        let entry = commits.get(&commit_of(text, commit)?)?;
        let row = if commit == line {
            &entry.graph
        } else {
            entry.graph_after.get((line - commit - 1) as usize)?
        };
        Some(Row {
            start: start + entry.short.len() + 1,
            row,
            hash_len: entry.short.len(),
            goes_on: commit != line || !entry.parents.is_empty(),
        })
    }

    fn graph(
        &self,
        text: &Text,
        line: u32,
        commits: &Commits,
        widths: graph::Widths,
        ref_pill: bool,
        f: &mut dyn FnMut(Decoration),
    ) {
        let Some(here) = Self::row(text, line, commits) else {
            return;
        };
        let above = line.checked_sub(1).and_then(|l| Self::row(text, l, commits));
        let below = Self::row(text, line + 1, commits);
        let (keep, tail) = graph::fit(here.row, widths.graph, ref_pill);
        let cells = graph::cells(above.map(|r| r.row), here.row, below.map(|r| r.row), here.goes_on);
        let hash_pad = widths.hash.saturating_sub(here.hash_len);
        if hash_pad > 0 {
            let at = here.start - 1;
            f(replacement(at..at, &" ".repeat(hash_pad)));
        }
        if here.row.text[keep..] != tail {
            f(replacement(
                here.start + keep..here.start + here.row.text.len(),
                &tail,
            ));
        }
        let mut text = String::with_capacity(keep * 4);
        let mut faces = Vec::new();
        for cell in cells.take(keep) {
            let Some((cell, color)) = cell else {
                text.push(' ');
                continue;
            };
            let start = u32::try_from(text.len()).unwrap_or(u32::MAX);
            text.push(cell.to_char());
            let end = u32::try_from(text.len()).unwrap_or(u32::MAX);
            let face = if color == 0 {
                self.margin.lanes[0]
            } else {
                self.margin.lane(color)
            };
            faces.push((start..end, face));
        }
        let end = here.start + keep;
        f(decoration(
            here.start..end,
            DecorKind::Overlay {
                text: StyledText {
                    text: Arc::from(text),
                    faces: Arc::from(faces),
                },
            },
        ));
    }

    fn commit(
        &self,
        range: Range<Pos>,
        entry: &LogEntry,
        spec: &LogSpec,
        widths: graph::Widths,
        labels: &[(&str, RefKind)],
        f: &mut dyn FnMut(Decoration),
    ) {
        let raw_graph = if spec.graph() { entry.graph.text.len() } else { 0 };
        let mut at = range.start + entry.short.len() + 1 + raw_graph;
        for &(name, kind) in labels {
            pill_over(at..at + name.len(), self.faces.pill(kind), f);
            at += name.len() + 1;
        }
        let ref_cells = log::refs_width(labels.iter().map(|&(name, _)| name));
        let margin = self.state.margin();
        if !margin.shown {
            return;
        }
        let raw_used = raw_graph + ref_cells;
        let (subject, pad) = log::subject_and_pad(&entry.subject, raw_used, log::SUBJECT_WIDTH);
        let graph = if spec.graph() {
            widths.graph + usize::from(labels.is_empty())
        } else {
            0
        };
        let shown_used = graph + ref_cells + 2 * labels.len();
        let widest_graph = if spec.graph() { widths.graph } else { 0 };
        let width =
            log::SUBJECT_WIDTH.max(widest_graph + if spec.decorate() { widths.refs.max(1) } else { 1 });
        if (raw_used != shown_used || width != log::SUBJECT_WIDTH)
            && let Some((range, shown)) = fit(&subject, pad, &entry.subject, shown_used, width)
        {
            f(replacement(at + range.start..at + range.end, &shown));
        }
        let mut date = at + subject.len() + pad;
        let end = range.end;
        if margin.details {
            let column = (date + log::author_column(&entry.author).len()).min(end);
            f(decoration(
                date..column,
                DecorKind::Highlight {
                    face: self.faces.author,
                },
            ));
            date = (column + 1).min(end);
        }
        if date < end {
            f(decoration(
                date..end,
                DecorKind::Highlight { face: self.faces.age },
            ));
        }
    }
}

impl LineLook for LogLook {
    fn epoch(&self) -> u64 {
        // A new batch can change which commits the look finds.
        self.state.epoch(self.graph_cap)
    }

    fn line(&self, sight: &LineSight<'_>, line: u32, f: &mut dyn FnMut(Decoration)) {
        self.state.with_commits(|commits, spec| {
            let widths = self.widths(sight.text, commits.widths);
            let entry = commit_of(sight.text, line).and_then(|short| commits.get(&short));
            let labels = entry
                .filter(|_| spec.decorate())
                .map(status::ref_labels)
                .unwrap_or_default();
            if spec.graph() {
                self.graph(sight.text, line, commits, widths, !labels.is_empty(), f);
            }
            if let Some(entry) = entry {
                self.commit(sight.text.line_range(line), entry, spec, widths, &labels, f);
            }
        });
    }
}
